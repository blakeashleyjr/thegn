//! Resident model for one utterance, reused for rolling windows and final pass.
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

pub struct Engine {
    context: WhisperContext,
    threads: WorkerThreads,
}

struct WorkerThreads {
    threads: i32,
}

impl WorkerThreads {
    fn load() -> Self {
        Self::from_provider(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .ok()
        })
    }

    fn from_provider(available: impl FnOnce() -> Option<usize>) -> Self {
        Self {
            threads: available().map_or(2, |n| n.min(8)) as i32,
        }
    }

    #[cfg(test)]
    fn threads(&self) -> i32 {
        self.threads
    }

    fn params<'a>(
        &self,
        samples_len: usize,
        language: &'a str,
        pass: Pass,
        prompt: Option<&str>,
    ) -> FullParams<'a, 'a> {
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(self.threads);
        params.set_language(if language == "auto" || language.is_empty() {
            None
        } else {
            Some(language)
        });
        if let Some(prompt) = prompt {
            params.set_initial_prompt(prompt);
        }
        params.set_translate(false);
        params.set_no_context(true);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_special(false);
        params.set_print_timestamps(false);
        params.set_suppress_nst(true);
        params.set_suppress_blank(true);
        if pass == Pass::Preview {
            params.set_temperature_inc(0.0);
            params.set_single_segment(true);
            params.set_no_timestamps(true);
            params.set_audio_ctx(audio_ctx_for(samples_len));
        }
        params
    }
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pass {
    Preview,
    Final,
}

/// Return a Whisper encoder context sized to an audio window, plus a small margin.
pub fn audio_ctx_for(n: usize) -> i32 {
    (n.saturating_add(319) / 320).saturating_add(64).min(1500) as i32
}

fn analysis_span(samples: &[f32], pass: Pass) -> Option<std::ops::Range<usize>> {
    if pass == Pass::Final {
        crate::level::speech_span(samples)
    } else if crate::level::has_speech(samples) {
        Some(0..samples.len())
    } else {
        None
    }
}

struct Abort {
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
}

unsafe extern "C" fn should_abort(data: *mut std::ffi::c_void) -> bool {
    if data.is_null() {
        return true;
    }
    // SAFETY: transcribe supplies an immutable Abort that outlives the entire
    // synchronous full() call. Its fields are safe to read from native threads.
    let abort = unsafe { &*data.cast::<Abort>() };
    abort.cancelled.load(Ordering::Acquire) || Instant::now() >= abort.deadline
}
impl Engine {
    pub fn validate_language(language: &str) -> Result<()> {
        if language.contains('\0')
            || (language != "auto"
                && !language.is_empty()
                && whisper_rs::get_lang_id(language).is_none())
        {
            bail!("unsupported Whisper language code");
        }
        Ok(())
    }
    pub fn load(path: &Path) -> Result<Self> {
        let mut params = WhisperContextParameters::default();
        params.use_gpu(cfg!(target_os = "macos"));
        let context = WhisperContext::new_with_params(path, params)
            .and_then(|context| {
                if cfg!(target_os = "macos") {
                    // The no-state loader can succeed before Metal compute
                    // buffers are allocated. Preflight that allocation too so
                    // startup can fall back to CPU before opening the mic.
                    context.create_state()?;
                }
                Ok(context)
            })
            .or_else(|error| {
                if cfg!(target_os = "macos") {
                    let mut cpu = WhisperContextParameters::default();
                    cpu.use_gpu(false);
                    WhisperContext::new_with_params(path, cpu)
                } else {
                    Err(error)
                }
            })
            .context("load Whisper model (Metal with CPU fallback on macOS; CPU on Linux)")?;
        Ok(Self {
            context,
            threads: WorkerThreads::load(),
        })
    }
    /// `prompt` is the Whisper initial prompt (final pass only); the caller
    /// drops a transcript that merely echoes it.
    pub fn transcribe(
        &self,
        samples: &[f32],
        language: &str,
        pass: Pass,
        cancelled: Arc<AtomicBool>,
        timeout: Duration,
        prompt: Option<&str>,
    ) -> Result<String> {
        if cancelled.load(Ordering::Acquire) {
            bail!("Whisper transcription cancelled");
        }
        if samples.is_empty() {
            return Ok(String::new());
        }
        Self::validate_language(language)?;
        let Some(span) = analysis_span(samples, pass) else {
            return Ok(String::new());
        };
        // Declare the callback context before `state`: ggml stores this
        // pointer in the state backend, so the context must outlive the state.
        let abort = Abort {
            cancelled: cancelled.clone(),
            deadline: Instant::now() + timeout,
        };
        let mut state = self.context.create_state()?;
        let mut params = self.threads.params(samples.len(), language, pass, prompt);
        // whisper-rs 0.16.0's safe helper double-boxes a trait object, then
        // casts that allocation to the original closure type in its trampoline.
        // Use a concrete, owned callback context instead (and avoid its leak).
        // SAFETY: ggml retains the callback pointer in this state's backend
        // until the state is dropped. `abort` was declared before `state`, so
        // it outlives that pointer; it is immutable during inference and the
        // callback never accesses Whisper state, mutates data or panics.
        unsafe {
            params.set_abort_callback(Some(should_abort));
            params.set_abort_callback_user_data(std::ptr::from_ref(&abort).cast_mut().cast());
        }
        let result = state.full(params, &samples[span]);
        if cancelled.load(Ordering::Acquire) || Instant::now() >= abort.deadline {
            bail!("Whisper transcription cancelled or timed out");
        }
        result?;
        Ok(state
            .as_iter()
            .map(|s| s.to_str_lossy().map(|text| text.into_owned()))
            .collect::<std::result::Result<Vec<_>, _>>()?
            .join(""))
    }
}

#[cfg(test)]
mod audio_context_tests {
    use super::audio_ctx_for;

    #[test]
    fn audio_context_scales_to_window_and_clamps() {
        assert_eq!(audio_ctx_for(0), 64);
        assert_eq!(audio_ctx_for(16_000), 114);
        assert_eq!(audio_ctx_for(8 * 16_000), 464);
        assert_eq!(audio_ctx_for(30 * 16_000), 1500);
        assert_eq!(audio_ctx_for(60 * 16_000), 1500);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn load_passes_non_utf8_model_path_to_whisper() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let path = Path::new(OsStr::from_bytes(b"/missing-model-\xff.bin"));
        match Engine::load(path) {
            Err(error) => assert!(format!("{error:#}").contains("load Whisper model")),
            Ok(_) => panic!("a missing model unexpectedly loaded"),
        }
    }

    #[test]
    fn analysis_span_skips_silence_and_keeps_full_preview_offsets() {
        let silence = vec![0.0; 16_000];
        assert_eq!(analysis_span(&silence, Pass::Preview), None);
        assert_eq!(analysis_span(&silence, Pass::Final), None);

        let mut clip = vec![0.0; 16_000];
        clip[8_000..8_200].fill(0.25);
        let preview = analysis_span(&clip, Pass::Preview).expect("loud click is speech");
        assert_eq!(preview, 0..clip.len());
        let final_span = analysis_span(&clip, Pass::Final).expect("loud click is speech");
        assert!(final_span.start <= 8_000 && final_span.end >= 8_200);
    }

    #[test]
    fn worker_threads_is_bounded() {
        assert!((1..=8).contains(&WorkerThreads::load().threads()));
    }

    #[test]
    fn pass_params_reuse_worker_thread_count() {
        use std::cell::Cell;

        let queries = Cell::new(0);
        let worker = WorkerThreads::from_provider(|| {
            queries.set(queries.get() + 1);
            Some(16)
        });
        assert_eq!(queries.get(), 1);
        assert_eq!(worker.threads(), 8);
        let _preview = worker.params(16_000, "en", Pass::Preview, None);
        let _final_pass = worker.params(16_000, "en", Pass::Final, Some("prompt"));
        assert_eq!(queries.get(), 1);
    }

    #[test]
    fn final_pass_analysis_performs_one_level_pass() {
        let mut clip = vec![0.0; 16_000];
        clip[8_000..8_200].fill(0.25);
        let before = crate::level::LEVEL_PASSES.with(|count| count.get());
        let span = analysis_span(&clip, Pass::Final).expect("loud click is speech");
        let after = crate::level::LEVEL_PASSES.with(|count| count.get());
        assert_eq!(after - before, 1);
        assert!(span.start <= 8_000 && span.end >= 8_200);
    }

    #[test]
    fn native_abort_context_observes_flag_and_deadline_without_ownership_transfer() {
        let flag = Arc::new(AtomicBool::new(false));
        let mut abort = Abort {
            cancelled: flag.clone(),
            deadline: Instant::now() + Duration::from_secs(60),
        };
        let data = std::ptr::from_mut(&mut abort).cast();
        // SAFETY: each callback receives a live Abort and returns synchronously.
        unsafe {
            assert!(!should_abort(data));
            flag.store(true, Ordering::Release);
            assert!(should_abort(data));
            flag.store(false, Ordering::Release);
            abort.deadline = Instant::now();
            assert!(should_abort(std::ptr::from_mut(&mut abort).cast()));
        }
        assert_eq!(Arc::strong_count(&flag), 2);
    }
}
