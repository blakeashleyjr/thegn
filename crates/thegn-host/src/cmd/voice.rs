//! Explicit dictation setup and artifact management; never opens a microphone.
use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use thegn_core::config::{Config, VoiceConfig, VoiceKind};
use thegn_core::secretref::{BareAs, SecretRef};
use thegn_core::{msg, outln};
use thegn_svc::voice_models as models;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Inspect effective provider, model, native build, and channel readiness.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Select language/provider/model, confirm downloads, and save configuration.
    Setup {
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value="embedded", value_parser=["embedded","http","command","hex"])]
        kind: String,
        #[arg(long)]
        endpoint: Option<String>,
        /// Secret reference, e.g. env:STT_TOKEN (never a token value).
        #[arg(long)]
        credential: Option<String>,
        #[arg(long)]
        model_path: Option<PathBuf>,
        /// Disable rolling requests and repeated HTTP audio billing.
        #[arg(long)]
        final_only: bool,
        /// Accept the displayed model download size without an interactive prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Manage pinned Whisper GGML artifacts in the user data directory.
    Model {
        #[command(subcommand)]
        action: ModelAction,
    },
}
#[derive(clap::Subcommand, Clone)]
pub enum ModelAction {
    List {
        #[arg(long)]
        json: bool,
    },
    Pull {
        name: String,
        #[arg(long)]
        yes: bool,
    },
    Rm {
        name: String,
    },
}

/// Inputs to `readiness`, separated from the process so every branch is testable.
struct Facts<'a> {
    channel_allowed: bool,
    native_compiled: bool,
    model_present: bool,
    model_error: Option<&'a str>,
    hex_found: bool,
}

/// One-line verdict: `None` when dictation can start, else the next step a user
/// should take. Never opens the microphone, so it cannot prove device access.
fn readiness(cfg: &VoiceConfig, facts: &Facts) -> Option<String> {
    if !facts.channel_allowed {
        // Voice is stable today, so this only fires if a future channel gates it.
        return Some("voice is not available on the current release channel".into());
    }
    if !cfg.enabled {
        return Some("voice is disabled; run `thegn voice setup`".into());
    }
    let native_capture = cfg.capture_command.is_empty() || cfg.kind == VoiceKind::Embedded;
    if native_capture && !facts.native_compiled {
        return Some(
            "native voice is not built into this binary (musl/Windows builds omit it); set [voice] capture_command or use a glibc Linux or macOS build"
                .into(),
        );
    }
    match cfg.kind {
        VoiceKind::Embedded => {
            if let Some(error) = facts.model_error {
                return Some(format!(
                    "model unresolved ({error}); run `thegn voice setup`"
                ));
            }
            if !facts.model_present {
                if cfg.model_path.is_some() {
                    return Some(
                        "local model file is missing; run `thegn voice setup --model-path PATH`"
                            .into(),
                    );
                }
                return Some(format!(
                    "model `{}` is not installed; run `thegn voice model pull {}`",
                    cfg.model, cfg.model
                ));
            }
        }
        VoiceKind::Http => {
            if cfg.endpoint.is_empty() {
                return Some(
                    "no endpoint; run `thegn voice setup --kind http --endpoint URL`".into(),
                );
            }
            if let Err(error) = thegn_svc::voice_http::validate_endpoint(&cfg.endpoint) {
                return Some(format!(
                    "invalid endpoint ({error}); run `thegn voice setup --kind http --endpoint URL`"
                ));
            }
            // Readiness follows the broker's parsing: bare names are environment
            // references here, while setup requires an explicit reference kind.
            if invalid_credential_reference(cfg.credential.as_deref()) {
                return Some(
                    "credential reference is empty; run `thegn voice setup --kind http --endpoint URL --credential env:NAME`"
                        .into(),
                );
            }
            if let Err(error) = cfg.validate_credential_transport() {
                return Some(format!(
                    "credential transport rejected ({error}); run `thegn voice setup --kind http --endpoint URL`"
                ));
            }
            if cfg.model.trim().is_empty() {
                return Some(
                    "no model; run `thegn voice setup --kind http --model MODEL --endpoint URL`"
                        .into(),
                );
            }
        }
        VoiceKind::Command if cfg.command.is_empty() => {
            return Some("no [voice] command configured for kind = \"command\"".into());
        }
        VoiceKind::Hex if !facts.hex_found => {
            return Some(
                "Hex CLI not found on PATH; install `hex`, then run `thegn voice setup --kind hex`"
                    .into(),
            );
        }
        _ => {}
    }
    None
}

pub fn status(cfg: &VoiceConfig) -> serde_json::Value {
    let (path, model_error) = if cfg.kind == VoiceKind::Embedded {
        match models::resolve(cfg) {
            Ok(path) => (Some(path), None),
            Err(error) => (None, Some(error.to_string())),
        }
    } else {
        (None, None)
    };
    let native_capture = cfg.capture_command.is_empty() || cfg.kind == VoiceKind::Embedded;
    let model_present = path.as_ref().is_some_and(|p| p.is_file());
    let channel_allowed = crate::channel_state::allows(thegn_core::channel::Feature::Voice);
    let hex_found = thegn_core::util::which_path("hex").is_some();
    let next_step = readiness(
        cfg,
        &Facts {
            channel_allowed,
            native_compiled: cfg!(voice_native),
            model_present,
            model_error: model_error.as_deref(),
            hex_found,
        },
    );
    serde_json::json!({
        "channel_allowed": channel_allowed,
        "ready": next_step.is_none(),
        "next_step": next_step,
        "enabled": cfg.enabled, "kind": cfg.kind.as_str(), "language": cfg.language,
        "model": cfg.model, "model_path": path.as_ref().map(|p|p.display().to_string()),
        "model_error": model_error,
        "model_present": model_present, "native_compiled": cfg!(voice_native),
        "metal_compiled": cfg!(voice_metal),
        "live_preview": cfg.live_preview
            && !matches!(cfg.kind, VoiceKind::Command | VoiceKind::Hex)
            && native_capture
            && cfg!(voice_native),
        "hex_found": hex_found,
        "credential_configured": cfg.credential.is_some(), "timeout_seconds": cfg.request_timeout().as_secs(),
        "setup": "thegn voice setup; ready means configuration is complete, not that the microphone works (macOS: allow Microphone for your terminal)"
    })
}

fn validate_language(language: &str) -> Result<()> {
    anyhow::ensure!(
        !language.is_empty()
            && language.len() <= 32
            && language
                .chars()
                .all(|c| c.is_ascii_alphabetic() || c == '-'),
        "use a language code or auto"
    );
    Ok(())
}

fn validate_credential_reference(reference: &str) -> Result<()> {
    let parsed = SecretRef::parse(reference, BareAs::Literal);
    anyhow::ensure!(
        !parsed.is_literal() && parsed.is_configured(),
        "credential must be an env:, file:, or keyring: reference"
    );
    Ok(())
}

/// Whether an inherited credential names nothing once parsed by the broker.
fn invalid_credential_reference(credential: Option<&str>) -> bool {
    credential
        .is_some_and(|reference| !SecretRef::parse(reference, BareAs::EnvName).is_configured())
}

/// Model used when `voice setup` gets no `--model`; `None` means prompt.
/// Non-embedded providers keep the configured server model, since an
/// OpenAI-compatible server may reject a local Whisper name like `base.en`.
fn default_model(kind: &str, yes: bool, current: &str, recommended: &str) -> Option<String> {
    if kind != "embedded" {
        let keep = if current.is_empty() {
            recommended
        } else {
            current
        };
        return Some(keep.into());
    }
    yes.then(|| recommended.into())
}

/// Store `--endpoint` after validating the URL for every provider kind.
fn set_endpoint(voice: &mut VoiceConfig, endpoint: Option<String>) -> Result<()> {
    if let Some(endpoint) = endpoint {
        thegn_svc::voice_http::validate_endpoint(&endpoint)?;
        voice.endpoint = endpoint;
    }
    Ok(())
}

/// English-only (`.en`) catalogue models ignore the language setting, so
/// Whisper would transcribe other languages as English.
fn validate_model_language(model: &str, language: &str) -> Result<()> {
    anyhow::ensure!(
        !model.ends_with(".en") || matches!(language, "en" | "english"),
        "model `{model}` is English-only; use a multilingual model (tiny, base, small) for language `{language}`"
    );
    Ok(())
}

/// The saved `model_path` setting: absolute (the dictation worker does not run
/// in the setup shell's directory) and exactly the path given (never lossy).
fn model_path_setting(
    path: PathBuf,
    current_dir: impl FnOnce() -> Result<PathBuf>,
) -> Result<String> {
    let path = if path.is_relative() && !path.starts_with("~") {
        current_dir()?.join(path)
    } else {
        path
    };
    path.into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("model path must be UTF-8"))
}

fn remove_model(dir: &std::path::Path, name: &str) -> Result<()> {
    // models::remove sweeps stale temps before it validates the name, so
    // reject an unknown name here first and leave the store untouched.
    models::model(name)?;
    models::remove(dir, name)
}

pub fn run(cfg: &Config, action: Action, config_path: PathBuf) -> Result<()> {
    run_with_current_dir(cfg, action, config_path, || {
        std::env::current_dir().context("current directory unavailable")
    })
}

fn run_with_current_dir(
    cfg: &Config,
    action: Action,
    config_path: PathBuf,
    current_dir: impl FnOnce() -> Result<PathBuf>,
) -> Result<()> {
    match action {
        Action::Status { json } => {
            let report = status(&cfg.voice);
            if json {
                super::emit_json(&report)?;
            } else {
                outln!(
                    "Voice: {} ({})",
                    if cfg.voice.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    cfg.voice.kind.as_str()
                );
                outln!(
                    "Language: {}; model: {}; native build: {}; live preview: {}",
                    cfg.voice.language,
                    cfg.voice.model,
                    report["native_compiled"],
                    report["live_preview"]
                );
                outln!(
                    "Ready: {}",
                    match report["next_step"].as_str() {
                        None => "yes (press Alt v in a pane)".to_string(),
                        Some(step) => format!("no - {step}"),
                    }
                );
                outln!("{}", report["setup"].as_str().unwrap_or_default());
            }
            Ok(())
        }
        Action::Model { action } => match action {
            ModelAction::List { json } => {
                let rows: Vec<_> = models::MODELS.iter().map(|m| serde_json::json!({ "name": m.name,"bytes":m.bytes,"sha256":m.sha256,"installed":models::path_in(&models::store_dir(),m.name).is_ok_and(|p|p.is_file()) })).collect();
                if json {
                    super::emit_json(&rows)?;
                } else {
                    for row in rows {
                        outln!(
                            "{}\t{} bytes\t{}",
                            row["name"].as_str().unwrap_or_default(),
                            row["bytes"],
                            if row["installed"] == true {
                                "installed"
                            } else {
                                "absent"
                            }
                        );
                    }
                }
                Ok(())
            }
            ModelAction::Pull { name, yes } => {
                pull(&name, yes)?;
                Ok(())
            }
            ModelAction::Rm { name } => remove_model(&models::store_dir(), &name),
        },
        Action::Setup {
            language,
            model,
            kind,
            endpoint,
            credential,
            model_path,
            final_only,
            yes,
        } => {
            let language = match language {
                Some(v) => v,
                None => prompt("Language code (en, fr, …; auto for detection)", "en")?,
            };
            validate_language(&language)?;
            let recommended = if language == "en" { "base.en" } else { "base" };
            let selected = match model {
                Some(v) => v,
                None => match default_model(&kind, yes, &cfg.voice.model, recommended) {
                    Some(v) => v,
                    None => prompt(
                        "Whisper model (tiny/base/small; .en for English)",
                        recommended,
                    )?,
                },
            };
            let provider = match kind.as_str() {
                "embedded" => VoiceKind::Embedded,
                "http" => VoiceKind::Http,
                "command" => VoiceKind::Command,
                "hex" => VoiceKind::Hex,
                _ => unreachable!("clap validates voice provider kind"),
            };
            let mut voice = cfg.voice.clone();
            voice.enabled = true;
            voice.kind = provider;
            voice.language = language;
            voice.model = selected;
            voice.model_path = match model_path {
                Some(path) => Some(model_path_setting(path, current_dir)?),
                None => None,
            };
            voice.live_preview = !final_only;
            set_endpoint(&mut voice, endpoint)?;
            if let Some(reference) = credential {
                voice.credential = Some(reference);
            }
            if let Some(reference) = voice.credential.as_deref() {
                validate_credential_reference(reference)?;
            }
            match provider {
                VoiceKind::Embedded => {
                    anyhow::ensure!(
                        cfg!(voice_native),
                        "native voice is not built into this binary (musl/Windows builds omit it); use a glibc Linux or macOS build"
                    );
                    #[cfg(voice_native)]
                    thegn_voice::whisper::Engine::validate_language(&voice.language)?;
                    if voice.model_path.is_none() {
                        validate_model_language(&voice.model, &voice.language)?;
                    }
                    let path = models::resolve(&voice)?;
                    if voice.model_path.is_some() {
                        anyhow::ensure!(path.is_file(), "local model path does not exist");
                    } else if !path.is_file() {
                        pull(&voice.model, yes)?;
                    } else {
                        models::verify(
                            &path,
                            models::model(&voice.model)?,
                            &AtomicBool::new(false),
                        )?;
                    }
                }
                VoiceKind::Http => {
                    anyhow::ensure!(
                        !voice.model.trim().is_empty(),
                        "model name must not be empty"
                    );
                    if voice.endpoint.is_empty() {
                        voice.endpoint = prompt(
                            "Full HTTP transcription endpoint",
                            "http://127.0.0.1:8000/v1/audio/transcriptions",
                        )?;
                    }
                    thegn_svc::voice_http::validate_endpoint(&voice.endpoint)?;
                    anyhow::ensure!(
                        !invalid_credential_reference(voice.credential.as_deref()),
                        "credential reference is empty; pass --credential env:NAME or remove [voice] credential"
                    );
                    voice
                        .validate_credential_transport()
                        .map_err(anyhow::Error::msg)?;
                    if voice.live_preview {
                        msg::warn(
                            "Live HTTP previews repeatedly send overlapping audio and may incur repeated billing. Use --final-only to send just the final recording.",
                        );
                    }
                    if !cfg!(voice_native) && voice.capture_command.is_empty() {
                        bail!("HTTP needs native capture or [voice] capture_command");
                    }
                }
                VoiceKind::Command => {
                    anyhow::ensure!(
                        !voice.command.is_empty(),
                        "configure [voice] command before setup --kind command"
                    );
                    anyhow::ensure!(
                        cfg!(voice_native) || !voice.capture_command.is_empty(),
                        "command transcription needs native capture or [voice] capture_command"
                    );
                }
                VoiceKind::Hex => {
                    anyhow::ensure!(
                        cfg!(voice_native) || !voice.capture_command.is_empty(),
                        "Hex transcription needs native capture or [voice] capture_command"
                    );
                    anyhow::ensure!(
                        thegn_core::util::which_path("hex").is_some(),
                        "Hex CLI not found on PATH; install with `brew install --cask anomalyco/tap/hex`, `yay -S hex-bin`, `nix profile add github:anomalyco/hex`, or the Linux install script at https://anoma.ly/hex/install-linux.sh"
                    );
                }
            }
            thegn_core::config_write::set_voice(&config_path, &voice)?;
            outln!(
                "Voice configured. Alt v records/stops; Esc cancels. Audio is pasted without submission."
            );
            Ok(())
        }
    }
}
#[expect(
    clippy::disallowed_macros,
    reason = "explicit interactive stderr prompt"
)]
fn prompt(label: &str, default: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        bail!("{label}: pass the explicit option in noninteractive mode");
    }
    eprint!("{label} [{default}]: ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer)? == 0 {
        bail!("voice setup cancelled");
    }
    let answer = answer.trim();
    Ok(if answer.is_empty() {
        default.into()
    } else {
        answer.into()
    })
}
#[expect(
    clippy::disallowed_macros,
    reason = "explicit interactive download progress on stderr"
)]
fn pull(name: &str, yes: bool) -> Result<PathBuf> {
    let artifact = models::model(name)?;
    eprintln!(
        "Whisper {}: {} bytes ({:.1} MiB), pinned SHA-256; verified after download.",
        name,
        artifact.bytes,
        artifact.bytes as f64 / 1048576.0
    );
    if !yes && !prompt("Download? Type yes to continue", "no")?.eq_ignore_ascii_case("yes") {
        bail!("model download cancelled");
    }
    // Ctrl-C stops the download and the SHA-256 pass only while this guard
    // lives; dropping it restores the previous SIGINT disposition, so later
    // prompts (e.g. in `voice setup`) are interruptible again.
    let interrupt = crate::platform::InterruptGuard::install();
    let mut last = std::time::Instant::now();
    let path = models::pull(
        &models::store_dir(),
        artifact,
        interrupt.flag(),
        |done, total| {
            if last.elapsed() >= std::time::Duration::from_millis(250) || done == total {
                eprint!("\rDownloading: {done}/{total} bytes");
                last = std::time::Instant::now();
            }
        },
    )
    .context("model download failed; run voice model pull again to retry")?;
    eprintln!("\nInstalled {}", path.display());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_arguments_validate_language_credential_reference_and_endpoint() {
        assert!(validate_language("auto").is_ok());
        assert!(validate_language("en-US").is_ok());
        assert!(validate_language("bad/locale").is_err());
        assert!(validate_credential_reference("env:STT_TOKEN").is_ok());
        assert!(validate_credential_reference("file:/tmp/token").is_ok());
        assert!(validate_credential_reference(" env:STT_TOKEN ").is_ok());
        assert!(validate_credential_reference("literal-token").is_err());
        assert!(validate_credential_reference("env:").is_err());
        assert!(validate_credential_reference("file:   ").is_err());
        assert!(validate_credential_reference("keyring:").is_err());
        assert!(thegn_svc::voice_http::validate_endpoint("http://127.0.0.1:8000/stt").is_ok());
        assert!(thegn_svc::voice_http::validate_endpoint("file:///tmp/audio").is_err());
    }

    #[test]
    fn inherited_credential_reference_uses_broker_parsing() {
        assert!(!invalid_credential_reference(None));
        assert!(!invalid_credential_reference(Some("env:STT_TOKEN")));
        assert!(!invalid_credential_reference(Some("file:/tmp/token")));
        assert!(!invalid_credential_reference(Some("keyring:voice")));
        // The broker parses bare voice references as env-var names.
        assert!(!invalid_credential_reference(Some("STT_TOKEN")));
        assert!(invalid_credential_reference(Some("env:")));
        assert!(invalid_credential_reference(Some("file:  ")));
        assert!(invalid_credential_reference(Some("keyring:")));
        assert!(invalid_credential_reference(Some("   ")));
    }

    #[test]
    fn setup_rejects_english_only_models_for_other_languages() {
        assert!(validate_model_language("base.en", "en").is_ok());
        assert!(validate_model_language("base.en", "english").is_ok());
        assert!(validate_model_language("base", "fr").is_ok());
        assert!(validate_model_language("small", "auto").is_ok());
        assert!(validate_model_language("base.en", "fr").is_err());
        assert!(validate_model_language("tiny.en", "auto").is_err());
    }

    #[test]
    fn setup_saves_an_absolute_model_path() {
        let cwd = std::env::temp_dir().join("work");
        let expected = cwd.join("models").join("ggml.bin");
        assert_eq!(
            model_path_setting(PathBuf::from("models").join("ggml.bin"), || Ok(cwd.clone()))
                .unwrap(),
            expected.to_str().unwrap()
        );
        assert_eq!(
            model_path_setting(expected.clone(), || {
                Err(anyhow::anyhow!("working directory unavailable"))
            })
            .unwrap(),
            expected.to_str().unwrap()
        );
        assert_eq!(
            model_path_setting(PathBuf::from("~/ggml.bin"), || {
                Err(anyhow::anyhow!("working directory unavailable"))
            })
            .unwrap(),
            "~/ggml.bin"
        );
    }

    #[cfg(voice_native)]
    #[test]
    fn setup_rejects_non_english_catalogue_model_before_acquisition_or_write() {
        let state = thegn_core::testenv::IsolatedState::new();
        let config_path = state.root().join("config.toml");
        let result = run_with_current_dir(
            &Config::default(),
            Action::Setup {
                language: Some("fr".into()),
                model: Some("tiny.en".into()),
                kind: "embedded".into(),
                endpoint: None,
                credential: None,
                model_path: None,
                final_only: false,
                yes: false,
            },
            config_path.clone(),
            || Ok(state.root().to_path_buf()),
        );

        assert!(result.unwrap_err().to_string().contains("English-only"));
        assert!(!config_path.exists());
    }

    #[cfg(voice_native)]
    #[test]
    fn setup_persists_relative_local_model_path_as_absolute() {
        let state = thegn_core::testenv::IsolatedState::new();
        let cwd = state.root().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("model.bin"), b"local model").unwrap();
        let config_path = state.root().join("config.toml");
        let result = run_with_current_dir(
            &Config::default(),
            Action::Setup {
                language: Some("en".into()),
                model: Some("base".into()),
                kind: "embedded".into(),
                endpoint: None,
                credential: None,
                model_path: Some(PathBuf::from("model.bin")),
                final_only: false,
                yes: true,
            },
            config_path.clone(),
            || Ok(cwd.clone()),
        );

        result.unwrap();
        let saved = std::fs::read_to_string(config_path).unwrap();
        assert!(saved.contains(&cwd.join("model.bin").display().to_string()));
    }

    #[cfg(voice_native)]
    #[test]
    fn setup_absolute_and_home_paths_do_not_require_current_directory() {
        let state = thegn_core::testenv::IsolatedState::new();
        let absolute_model = state.root().join("absolute-model.bin");
        let home_model = state.root().join("home-model.bin");
        std::fs::write(&absolute_model, b"local model").unwrap();
        std::fs::write(&home_model, b"local model").unwrap();

        for (path, config_name) in [
            (absolute_model, "absolute-config.toml"),
            (PathBuf::from("~/home-model.bin"), "home-config.toml"),
        ] {
            let result = run_with_current_dir(
                &Config::default(),
                Action::Setup {
                    language: Some("en".into()),
                    model: Some("base".into()),
                    kind: "embedded".into(),
                    endpoint: None,
                    credential: None,
                    model_path: Some(path),
                    final_only: false,
                    yes: true,
                },
                state.root().join(config_name),
                || Err(anyhow::anyhow!("working directory unavailable")),
            );
            result.unwrap();
        }
    }

    #[test]
    fn setup_rejects_non_utf8_model_path() {
        let state = thegn_core::testenv::IsolatedState::new();
        let config_path = state.root().join("config.toml");
        let invalid = crate::platform::config_file_capture::invalid_native_string();
        let result = run_with_current_dir(
            &Config::default(),
            Action::Setup {
                language: Some("en".into()),
                model: Some("base".into()),
                kind: "embedded".into(),
                endpoint: None,
                credential: None,
                model_path: Some(PathBuf::from(invalid)),
                final_only: false,
                yes: true,
            },
            config_path.clone(),
            || Ok(state.root().to_path_buf()),
        );

        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("model path must be UTF-8")
        );
        assert!(!config_path.exists());
    }

    #[test]
    fn setup_rejects_empty_model_without_writing_config() {
        let state = thegn_core::testenv::IsolatedState::new();
        let config_path = state.root().join("config.toml");
        let mut cfg = Config::default();
        cfg.voice.capture_command = vec!["capture-audio".into(), "--wav".into()];
        for model in ["", "  "] {
            let result = run_with_current_dir(
                &cfg,
                Action::Setup {
                    language: Some("en".into()),
                    model: Some(model.into()),
                    kind: "http".into(),
                    endpoint: Some("https://build-host-1/stt".into()),
                    credential: None,
                    model_path: None,
                    final_only: true,
                    yes: true,
                },
                config_path.clone(),
                || Ok(state.root().to_path_buf()),
            );

            assert!(result.unwrap_err().to_string().contains("model"));
            assert!(!config_path.exists());
        }
    }

    #[test]
    fn setup_command_rerun_preserves_whitespace_model() {
        let state = thegn_core::testenv::IsolatedState::new();
        let config_path = state.root().join("config.toml");
        let mut cfg = Config::default();
        cfg.voice.kind = VoiceKind::Command;
        cfg.voice.model = "  ".into();
        cfg.voice.command = vec!["transcribe".into(), "{wav}".into()];
        cfg.voice.capture_command = vec!["capture-audio".into(), "--wav".into()];
        run_with_current_dir(
            &cfg,
            Action::Setup {
                language: Some("en".into()),
                model: None,
                kind: "command".into(),
                endpoint: None,
                credential: None,
                model_path: None,
                final_only: true,
                yes: false,
            },
            config_path.clone(),
            || Ok(state.root().to_path_buf()),
        )
        .unwrap();
        let saved: Config = toml::from_str(&std::fs::read_to_string(config_path).unwrap()).unwrap();
        assert_eq!(saved.voice.model, "  ");
    }

    #[cfg(voice_native)]
    #[test]
    fn setup_embedded_local_model_accepts_empty_catalogue_name() {
        let state = thegn_core::testenv::IsolatedState::new();
        let model_file = state.root().join("local.bin");
        std::fs::write(&model_file, b"local model").unwrap();
        let config_path = state.root().join("config.toml");
        run_with_current_dir(
            &Config::default(),
            Action::Setup {
                language: Some("en".into()),
                model: Some(String::new()),
                kind: "embedded".into(),
                endpoint: None,
                credential: None,
                model_path: Some(model_file.clone()),
                final_only: true,
                yes: true,
            },
            config_path.clone(),
            || Ok(state.root().to_path_buf()),
        )
        .unwrap();
        let saved: Config = toml::from_str(&std::fs::read_to_string(config_path).unwrap()).unwrap();
        assert_eq!(saved.voice.model, "");
        assert_eq!(saved.voice.model_path.as_deref(), model_file.to_str());
    }

    #[test]
    fn setup_rejects_inherited_empty_http_credential_without_writing_config() {
        let state = thegn_core::testenv::IsolatedState::new();
        let config_path = state.root().join("config.toml");
        let mut cfg = Config::default();
        cfg.voice.enabled = true;
        cfg.voice.kind = VoiceKind::Http;
        cfg.voice.model = "server-model".into();
        cfg.voice.endpoint = "https://build-host-1/stt".into();
        cfg.voice.capture_command = vec!["capture-audio".into(), "--wav".into()];
        cfg.voice.credential = Some("env:".into());
        let original = toml::to_string(&cfg).unwrap();
        std::fs::write(&config_path, &original).unwrap();

        let result = run_with_current_dir(
            &cfg,
            Action::Setup {
                language: Some("en".into()),
                model: None,
                kind: "http".into(),
                endpoint: None,
                credential: None,
                model_path: None,
                final_only: true,
                yes: false,
            },
            config_path.clone(),
            || Ok(state.root().to_path_buf()),
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("credential"), "{error}");
        assert_eq!(std::fs::read_to_string(config_path).unwrap(), original);
    }

    #[test]
    fn status_json_has_the_documented_readiness_shape() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let report = status(&VoiceConfig::default());
        for key in [
            "enabled",
            "kind",
            "language",
            "model",
            "model_path",
            "model_error",
            "model_present",
            "native_compiled",
            "metal_compiled",
            "live_preview",
            "hex_found",
            "credential_configured",
            "timeout_seconds",
            "setup",
            "ready",
            "next_step",
            "channel_allowed",
        ] {
            assert!(report.get(key).is_some(), "missing status key {key}");
        }
        assert_eq!(report["enabled"], false);
        assert_eq!(report["kind"], "command");
        assert_eq!(report["ready"], false);
        assert!(report["next_step"].is_string());
    }

    fn facts(channel_allowed: bool, native: bool, model: bool) -> Facts<'static> {
        Facts {
            channel_allowed,
            native_compiled: native,
            model_present: model,
            model_error: None,
            hex_found: true,
        }
    }

    #[test]
    fn setup_rerun_without_model_keeps_the_configured_server_model() {
        // HUNT-host-39: rerunning HTTP setup without --model replaced the
        // server model with the local Whisper recommendation.
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.voice.kind = VoiceKind::Http;
        cfg.voice.model = "Systran/faster-whisper-small".into();
        cfg.voice.endpoint = "https://build-host-1/stt".into();
        cfg.voice.capture_command = vec!["capture-audio".into(), "--wav".into()];
        std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();

        let setup = || Action::Setup {
            language: Some("en".into()),
            model: None,
            kind: "http".into(),
            endpoint: None,
            credential: None,
            model_path: None,
            final_only: true,
            yes: false,
        };
        run(&cfg, setup(), path.clone()).unwrap();
        let saved: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.voice.model, "Systran/faster-whisper-small");

        run(&saved, setup(), path.clone()).unwrap();
        let rerun: Config = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(rerun.voice.model, "Systran/faster-whisper-small");
    }

    #[test]
    fn setup_rejects_invalid_endpoint_for_command_without_writing_config() {
        // HUNT-host-39: `--kind command --endpoint 'not a url'` was saved
        // unvalidated and broke config load after a switch to kind = "http".
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.voice.kind = VoiceKind::Command;
        cfg.voice.model = "custom-command-model".into();
        cfg.voice.command = vec!["transcribe".into(), "{wav}".into()];
        cfg.voice.capture_command = vec!["capture-audio".into(), "--wav".into()];
        cfg.voice.endpoint = "https://build-host-1/stt".into();
        let original = toml::to_string(&cfg).unwrap();
        std::fs::write(&path, &original).unwrap();

        let result = run(
            &cfg,
            Action::Setup {
                language: Some("en".into()),
                model: None,
                kind: "command".into(),
                endpoint: Some("not a url".into()),
                credential: None,
                model_path: None,
                final_only: true,
                yes: false,
            },
            path.clone(),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn readiness_channel_message_is_generic_and_uses_no_invalid_help_command() {
        // HUNT-host-39: Feature::Voice is stable; the gate text said otherwise.
        assert!(
            thegn_core::channel::Feature::Voice.allowed_in(thegn_core::channel::Channel::Stable)
        );
        let cfg = VoiceConfig::default();
        let msg = readiness(&cfg, &facts(false, true, true)).unwrap();
        assert_eq!(msg, "voice is not available on the current release channel");
        assert!(!msg.contains("thegn help"), "{msg}");
    }

    #[test]
    fn readiness_names_the_next_step_in_order() {
        let mut cfg = VoiceConfig {
            kind: VoiceKind::Embedded,
            ..VoiceConfig::default()
        };
        let gated = readiness(&cfg, &facts(false, true, true)).unwrap();
        assert!(gated.contains("release channel"));
        assert!(
            readiness(&cfg, &facts(true, true, true))
                .unwrap()
                .contains("thegn voice setup")
        );
        cfg.enabled = true;
        assert!(
            readiness(&cfg, &facts(true, false, true))
                .unwrap()
                .contains("native voice is not built")
        );
        let pull = readiness(&cfg, &facts(true, true, false)).unwrap();
        assert!(pull.contains(&format!("voice model pull {}", cfg.model)));
        assert_eq!(readiness(&cfg, &facts(true, true, true)), None);
    }

    #[test]
    fn readiness_checks_http_and_command_requirements() {
        let mut cfg = VoiceConfig {
            enabled: true,
            kind: VoiceKind::Http,
            ..VoiceConfig::default()
        };
        cfg.endpoint.clear();
        assert!(
            readiness(&cfg, &facts(true, true, false))
                .unwrap()
                .contains("no endpoint")
        );
        cfg.endpoint = "http://127.0.0.1:8000/v1/audio/transcriptions".into();
        assert_eq!(readiness(&cfg, &facts(true, true, false)), None);
        cfg.endpoint = "not a url".into();
        assert!(
            readiness(&cfg, &facts(true, true, false))
                .unwrap()
                .contains("invalid endpoint")
        );
        cfg.endpoint = "http://build-host-1/stt".into();
        cfg.credential = Some("env:STT_TOKEN".into());
        assert!(
            readiness(&cfg, &facts(true, true, false))
                .unwrap()
                .contains("https")
        );
        cfg.endpoint = "https://build-host-1/stt".into();
        assert_eq!(readiness(&cfg, &facts(true, true, false)), None);
        for invalid in ["env:", "file:   ", "keyring:"] {
            cfg.credential = Some(invalid.into());
            assert!(
                readiness(&cfg, &facts(true, true, false))
                    .unwrap()
                    .contains("credential reference is empty")
            );
        }
        cfg.credential = Some("sk-literal-token".into());
        assert!(validate_credential_reference("sk-literal-token").is_err());
        cfg.credential = Some(" env:STT_TOKEN ".into());
        assert_eq!(readiness(&cfg, &facts(true, true, false)), None);
        cfg.kind = VoiceKind::Command;
        cfg.command.clear();
        cfg.capture_command = vec!["rec".into()];
        assert!(
            readiness(&cfg, &facts(true, false, false))
                .unwrap()
                .contains("no [voice] command")
        );
        cfg.kind = VoiceKind::Hex;
        let missing = Facts {
            hex_found: false,
            ..facts(true, false, false)
        };
        assert!(
            readiness(&cfg, &missing)
                .unwrap()
                .contains("Hex CLI not found")
        );
        assert_eq!(readiness(&cfg, &facts(true, false, false)), None);
    }

    #[test]
    fn setup_rejects_a_literal_credential_inherited_from_config_without_writing() {
        // HUNT2-sec-host-39: setup validated only --credential, so a raw token
        // already in [voice].credential was rewritten to disk unchanged.
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.voice.kind = VoiceKind::Command;
        cfg.voice.command = vec!["transcribe".into(), "{wav}".into()];
        cfg.voice.capture_command = vec!["capture-audio".into(), "--wav".into()];
        cfg.voice.credential = Some("sk-literal-token".into());
        let original = toml::to_string(&cfg).unwrap();
        std::fs::write(&path, &original).unwrap();

        let result = run(
            &cfg,
            Action::Setup {
                language: Some("en".into()),
                model: Some("custom-command-model".into()),
                kind: "command".into(),
                endpoint: None,
                credential: None,
                model_path: None,
                final_only: true,
                yes: false,
            },
            path.clone(),
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("credential must be an env:, file:, or keyring: reference")
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn setup_accepts_an_inherited_padded_credential_reference() {
        // HUNT2-sec-host-39: SecretRef::parse trims the whole reference and its
        // operand, so an inherited padded reference must still be accepted.
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.voice.kind = VoiceKind::Command;
        cfg.voice.command = vec!["transcribe".into(), "{wav}".into()];
        cfg.voice.capture_command = vec!["capture-audio".into(), "--wav".into()];
        cfg.voice.credential = Some(" env:STT_TOKEN ".into());

        run(
            &cfg,
            Action::Setup {
                language: Some("en".into()),
                model: Some("custom-command-model".into()),
                kind: "command".into(),
                endpoint: None,
                credential: None,
                model_path: None,
                final_only: true,
                yes: false,
            },
            path.clone(),
        )
        .unwrap();
        let saved: Config = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved.voice.credential.as_deref(), Some(" env:STT_TOKEN "));
    }

    #[test]
    fn model_remove_rejects_unknown_name_without_touching_the_store() {
        // HUNT2-sec-host-39: models::remove sweeps stale temps before it checks
        // the model name, so an unknown NAME deleted files before erroring.
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("models");
        std::fs::create_dir_all(&dir).unwrap();
        let installed = dir.join("ggml-tiny.bin");
        std::fs::write(&installed, b"model").unwrap();
        let stale = dir.join(".thegn-voice-model-stale");
        std::fs::write(&stale, b"temp").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60 + 1);
        std::fs::File::open(&stale)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();

        assert!(remove_model(&dir, "../ggml-tiny").is_err());
        assert!(remove_model(&dir, "unknown").is_err());
        assert!(installed.exists());
        assert!(
            stale.exists(),
            "an unknown model name must not sweep the store"
        );
    }

    #[test]
    fn readiness_points_at_local_model_path_when_missing() {
        let cfg = VoiceConfig {
            enabled: true,
            kind: VoiceKind::Embedded,
            model: "local-ggml".into(),
            model_path: Some("~/missing-ggml.bin".into()),
            ..VoiceConfig::default()
        };
        let step = readiness(&cfg, &facts(true, true, false)).unwrap();
        assert!(step.contains("model-path"), "{step}");
        assert!(!step.contains("voice model pull"), "{step}");
    }

    #[test]
    fn readiness_checks_http_endpoint_model_and_credential_transport() {
        let mut cfg = VoiceConfig {
            enabled: true,
            kind: VoiceKind::Http,
            endpoint: "not a url".into(),
            model: "server-model".into(),
            ..VoiceConfig::default()
        };
        let step = readiness(&cfg, &facts(true, true, false)).unwrap();
        assert!(step.contains("endpoint"), "{step}");
        cfg.endpoint = "http://build-host-1/stt".into();
        cfg.credential = Some("env:TOKEN".into());
        let step = readiness(&cfg, &facts(true, true, false)).unwrap();
        assert!(step.contains("https"), "{step}");
        cfg.credential = None;
        cfg.model.clear();
        let step = readiness(&cfg, &facts(true, true, false)).unwrap();
        assert!(step.contains("model"), "{step}");
        cfg.model = "server-model".into();
        assert_eq!(readiness(&cfg, &facts(true, true, false)), None);
    }

    #[test]
    fn readiness_rejects_inherited_empty_http_credential() {
        let mut cfg = VoiceConfig {
            enabled: true,
            kind: VoiceKind::Http,
            endpoint: "https://build-host-1/stt".into(),
            model: "server-model".into(),
            ..VoiceConfig::default()
        };
        for credential in [
            "env:STT_TOKEN",
            "file:/tmp/token",
            "keyring:voice",
            "STT_TOKEN",
        ] {
            cfg.credential = Some(credential.into());
            assert_eq!(
                readiness(&cfg, &facts(true, true, false)),
                None,
                "credential {credential}"
            );
        }
        for credential in ["env:", "file:  ", "keyring:", "   "] {
            cfg.credential = Some(credential.into());
            let step = readiness(&cfg, &facts(true, true, false)).unwrap();
            assert!(step.contains("credential"), "{credential}: {step}");
        }
    }

    #[test]
    fn model_remove_is_idempotent() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("models");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ggml-tiny.bin"), b"model").unwrap();
        std::fs::write(dir.join("ggml-tiny.verified.json"), b"marker").unwrap();
        let stale = dir.join(".thegn-voice-model-stale");
        std::fs::write(&stale, b"temp").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60 + 1);
        std::fs::File::open(&stale)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        assert!(remove_model(&dir, "tiny").is_ok());
        assert!(!dir.join("ggml-tiny.bin").exists());
        assert!(!dir.join("ggml-tiny.verified.json").exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert!(remove_model(&dir, "tiny").is_ok());
    }
}
