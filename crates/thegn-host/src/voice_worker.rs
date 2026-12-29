//! Private, version-local worker protocol. Credentials travel over a pipe,
//! never argv, environment overrides, logs, or a recording on disk.
#[cfg(voice_native)]
use anyhow::Context;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::io::BufRead;
#[cfg(voice_native)]
use std::io::Write;
use thegn_core::config::VoiceConfig;

#[derive(Serialize, Deserialize)]
pub(crate) struct Request {
    pub cfg: VoiceConfig,
    pub token: Option<String>,
}
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Event {
    /// Native capture for a legacy command; the parent owns the command child
    /// lifecycle so killing the native worker cannot orphan a transcriber.
    Captured(String),
    Timing {
        final_pass: bool,
        decode_ms: u64,
        audio_end_ms: u64,
    },
    Partial(String),
    Stopped,
    Final(String),
    Failed(String),
}
pub(crate) const MAX_EVENT: u64 = 16 * 1024 * 1024;

pub(crate) fn read_line(reader: &mut impl BufRead) -> Result<Option<String>> {
    let mut line = String::new();
    let n = std::io::Read::take(&mut *reader, MAX_EVENT + 1).read_line(&mut line)?;
    if n as u64 > MAX_EVENT {
        bail!("voice worker message exceeds protocol limit");
    }
    if n == 0 {
        return Ok(None);
    }
    if !line.ends_with('\n') {
        bail!("voice worker message interrupted");
    }
    Ok(Some(line))
}

#[cfg(voice_native)]
fn startup_request(
    input: &mut impl BufRead,
    mut emit_failure: impl FnMut(Event) -> Result<()>,
) -> Result<Option<Request>> {
    let line = match read_line(input) {
        Ok(Some(line)) => Ok(line),
        Ok(None) => {
            emit_failure(Event::Failed("missing voice worker request".into()))?;
            return Ok(None);
        }
        Err(error) => Err(error),
    };
    let request =
        match line.and_then(|line| serde_json::from_str::<Request>(&line).map_err(Into::into)) {
            Ok(request) => request,
            Err(_error) => {
                // Serde diagnostics can include the offending request value, which
                // carries the HTTP credential. Keep startup failures bounded and redacted.
                emit_failure(Event::Failed("malformed voice worker request".into()))?;
                return Ok(None);
            }
        };
    if !request.cfg.enabled {
        emit_failure(Event::Failed("voice is disabled".into()))?;
        return Ok(None);
    }
    Ok(Some(request))
}

pub(crate) fn run() -> Result<()> {
    #[cfg(voice_native)]
    {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        let mut input = std::io::BufReader::new(std::io::stdin());
        let Some(request) = startup_request(&mut input, emit)? else {
            return Ok(());
        };
        let result = session(request, input);
        if let Err(e) = result {
            emit(Event::Failed(format!("{e:#}")))?;
        }
        Ok(())
    }
    #[cfg(not(voice_native))]
    bail!("native voice is not built into this binary (musl/Windows builds omit it)")
}

#[cfg(voice_native)]
fn emit(event: Event) -> Result<()> {
    let encoded = serde_json::to_vec(&event)?;
    if encoded.len() as u64 >= MAX_EVENT {
        bail!("voice worker transcript exceeds protocol limit");
    }
    let mut out = std::io::stdout().lock();
    out.write_all(&encoded)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

#[cfg(voice_native)]
fn session(request: Request, mut input: impl BufRead + Send + 'static) -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::{Duration, Instant};
    use thegn_core::config::VoiceKind;
    use thegn_voice::{PREVIEW_STEP, RollingTranscript, WINDOW_SAMPLES, level, whisper::Pass};
    let cfg = request.cfg;
    let stop = Arc::new(AtomicBool::new(false));
    let cancel = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let cancelled = cancel.clone();
    let _control = thegn_core::thread_name::try_spawn_named("thegn-voice-ctl", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        match read_line(&mut input) {
            Ok(Some(line)) if line.trim() == "stop" => {}
            _ => {
                cancelled.store(true, Ordering::Release);
            }
        }
        stopped.store(true, Ordering::Release);
    })?;
    // Model *acquisition* is explicitly CLI-only: never download with a mic
    // open. Only the model *load* overlaps capture, so the first words spoken
    // right after the toggle are not lost to a slow load.
    let model_path = preflight(&cfg, &cancel)?;
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    if stop.load(Ordering::Acquire) {
        return emit(Event::Final(String::new()));
    }
    let mut capture =
        thegn_voice::capture::Capture::start(cfg.effective_max_seconds(), stop.clone(), || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Utility)
        })?;
    let engine = match model_path {
        Some(path) => match thegn_voice::whisper::Engine::load(&path) {
            Ok(engine) => Some(engine),
            Err(e) => {
                capture.close_now()?;
                return Err(e);
            }
        },
        None => None,
    };
    if cancel.load(Ordering::Acquire) {
        capture.close_now()?;
        return Ok(());
    }
    let mut rolling = RollingTranscript::default();
    let mut decoded_end = 0;
    // The vocabulary prompt is for the final pass only: previews stay unprompted.
    let prompt = cfg.vocabulary_prompt();
    let transcribe = |samples: &[f32],
                      flag: Arc<AtomicBool>,
                      pass: Pass,
                      prompt: Option<&str>|
     -> Result<String> {
        match cfg.kind {
            VoiceKind::Embedded => {
                let text = engine
                    .as_ref()
                    .context("missing embedded engine")?
                    .transcribe(
                        samples,
                        &cfg.language,
                        pass,
                        flag,
                        cfg.request_timeout(),
                        prompt,
                    )?;
                Ok(match prompt {
                    Some(prompt) => thegn_core::voice::drop_prompt_echo(&text, prompt),
                    None => text,
                })
            }
            VoiceKind::Http => Ok(thegn_svc::voice_http::transcribe_with_prompt(
                &cfg,
                request.token.as_deref(),
                &thegn_voice::wav(samples),
                &flag,
                prompt,
            )?),
            VoiceKind::Command | VoiceKind::Hex => {
                bail!("command transcription belongs to the parent adapter")
            }
        }
    };
    loop {
        if cancel.load(Ordering::Acquire) {
            capture.close_now()?;
            return Ok(());
        }
        let (end, closed) = capture.progress()?;
        if stop.load(Ordering::Acquire) || closed {
            break;
        }
        if cfg.live_preview
            && !matches!(cfg.kind, VoiceKind::Command | VoiceKind::Hex)
            && end >= decoded_end + PREVIEW_STEP
        {
            let (start, samples, _) = capture.snapshot(Some(WINDOW_SAMPLES))?;
            let end = start + samples.len();
            let began = Instant::now();
            // The stop flag aborts a preview to make room for the final pass.
            // No queue: after decoding, snapshot the newest window directly.
            if cfg.kind == VoiceKind::Http && !level::has_speech(&samples) {
                decoded_end = end;
                continue;
            }
            match transcribe(&samples, stop.clone(), Pass::Preview, None) {
                Ok(text) if !stop.load(Ordering::Acquire) => {
                    let text = rolling.update(start, &text);
                    emit(Event::Partial(thegn_voice::preview_snippet(&text).into()))?;
                    emit(Event::Timing {
                        final_pass: false,
                        decode_ms: began.elapsed().as_millis() as u64,
                        audio_end_ms: (end * 1000 / 16000) as u64,
                    })?;
                }
                Err(e) if !stop.load(Ordering::Acquire) => {
                    capture.close_now()?;
                    return Err(e);
                }
                _ => {}
            }
            decoded_end = end;
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // The control thread sets `cancel` just before `stop`, so the loop can
    // break on `stop` with a cancel already pending; cancel never waits for
    // the post-stop tail.
    if cancel.load(Ordering::Acquire) {
        capture.close_now()?;
    } else {
        capture.close()?;
    }
    if matches!(cfg.kind, VoiceKind::Command | VoiceKind::Hex) {
        use base64::Engine;
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        let (_, samples, _) = capture.snapshot(None)?;
        return emit(Event::Captured(
            base64::engine::general_purpose::STANDARD.encode(thegn_voice::wav(&samples)),
        ));
    }
    emit(Event::Stopped)?;
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    let (_, samples, _) = capture.snapshot(None)?;
    let began = Instant::now();
    if cfg.kind == VoiceKind::Http && !level::has_speech(&samples) {
        return emit(Event::Final(String::new()));
    }
    let text = transcribe(&samples, cancel, Pass::Final, prompt.as_deref())?;
    emit(Event::Timing {
        final_pass: true,
        decode_ms: began.elapsed().as_millis() as u64,
        audio_end_ms: (samples.len() * 1000 / 16000) as u64,
    })?;
    emit(Event::Final(text))
}

/// Every check that must pass before the microphone opens. Returns the model
/// path to load for the embedded kind. Never touches capture or the engine.
#[cfg(voice_native)]
fn preflight(
    cfg: &VoiceConfig,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Option<std::path::PathBuf>> {
    use thegn_core::config::VoiceKind;
    let mut model_path = None;
    if cfg.kind == VoiceKind::Embedded {
        thegn_voice::whisper::Engine::validate_language(&cfg.language)?;
        let path = thegn_svc::voice_models::resolve(cfg)?;
        anyhow::ensure!(
            path.is_file(),
            "voice model missing; run thegn voice setup before recording"
        );
        if cfg.model_path.is_none() {
            thegn_svc::voice_models::verify(
                &path,
                thegn_svc::voice_models::model(&cfg.model)?,
                cancel,
            )?;
        }
        model_path = Some(path);
    }
    if cfg.kind == VoiceKind::Http {
        thegn_svc::voice_http::validate_endpoint(&cfg.endpoint)?;
        cfg.validate_credential_transport()
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            !cfg.model.is_empty(),
            "HTTP model is missing; run thegn voice setup --kind http"
        );
    }
    if cfg.kind == VoiceKind::Command && cfg.command.is_empty() {
        bail!("no transcriber command configured");
    }
    Ok(model_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(voice_native)]
    #[test]
    fn voice_worker_startup_failures_emit_failed_events() {
        let mut disabled = serde_json::to_vec(&Request {
            cfg: VoiceConfig::default(),
            token: None,
        })
        .unwrap();
        disabled.push(b'\n');
        let malformed_with_secret =
            b"{\"cfg\":{\"enabled\":\"wrong\"},\"token\":\"secret-canary\"}\n";
        for (input, expected) in [
            (&b""[..], Some("missing voice worker request")),
            (
                malformed_with_secret.as_slice(),
                Some("malformed voice worker request"),
            ),
            (disabled.as_slice(), Some("voice is disabled")),
        ] {
            let mut events = Vec::new();
            let mut input = input;
            let result = startup_request(&mut input, |event| {
                events.push(event);
                Ok(())
            });
            assert!(matches!(result, Ok(None)));
            assert!(matches!(
                events.as_slice(),
                [Event::Failed(reason)]
                    if !reason.is_empty()
                        && expected.is_none_or(|text| reason.contains(text))
                        && !reason.contains("secret-canary")
            ));
        }
    }

    #[cfg(voice_native)]
    #[test]
    fn preflight_fails_on_missing_model_before_capture_or_load() {
        use thegn_core::config::VoiceKind;
        let cfg = VoiceConfig {
            kind: VoiceKind::Embedded,
            model_path: Some("/nonexistent/thegn-voice-l1/model.bin".into()),
            ..VoiceConfig::default()
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let err = preflight(&cfg, &cancel).unwrap_err();
        assert!(err.to_string().contains("voice model missing"));
    }
    #[test]
    fn voice_protocol_rejects_truncated_and_excessive_events() {
        assert_eq!(
            read_line(&mut &b"hello\n"[..]).unwrap().as_deref(),
            Some("hello\n")
        );
        assert!(read_line(&mut &b""[..]).unwrap().is_none());
        assert!(read_line(&mut &b"truncated"[..]).is_err());
        assert!(read_line(&mut &vec![b'x'; MAX_EVENT as usize + 1][..]).is_err());
    }
}
