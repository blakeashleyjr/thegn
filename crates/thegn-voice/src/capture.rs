//! Device owner runs separately from inference, so stop closes the microphone
//! even when inference is slow. The parent process enforces the hard deadline.
use crate::{Normalizer, SAMPLE_RATE, STOP_TAIL, tail_done};
use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Audio {
    samples: Vec<f32>,
    error: Option<String>,
    closed: bool,
}
pub struct Capture {
    audio: Arc<Mutex<Audio>>,
    stop: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("running", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

impl Capture {
    /// Called only in the disposable worker, after model and config validation.
    pub fn start(max_seconds: u64, stop: Arc<AtomicBool>, on_thread_start: fn()) -> Result<Self> {
        let audio = Arc::new(Mutex::new(Audio::default()));
        let shared = audio.clone();
        let stopped = stop.clone();
        let abort = Arc::new(AtomicBool::new(false));
        let aborted = abort.clone();
        let worker = std::thread::Builder::new()
            .name("thegn-mic".into())
            .spawn(move || {
                on_thread_start(); // Host supplies its platform scheduling class.
                let result = run(
                    shared.clone(),
                    max_seconds.clamp(1, 300),
                    &stopped,
                    &aborted,
                );
                finish_capture(&shared, result);
            })?;
        Ok(Self {
            audio,
            stop,
            abort,
            worker: Some(worker),
        })
    }
    pub fn progress(&self) -> Result<(usize, bool)> {
        let a = lock_audio(&self.audio)?;
        if let Some(e) = &a.error {
            bail!("{e}");
        }
        Ok((a.samples.len(), a.closed))
    }
    pub fn snapshot(&self, last: Option<usize>) -> Result<(usize, Vec<f32>, bool)> {
        let a = lock_audio(&self.audio)?;
        if let Some(e) = &a.error {
            bail!("{e}");
        }
        let end = a.samples.len();
        let start = last.map_or(0, |n| end.saturating_sub(n));
        Ok((start, a.samples[start..].to_vec(), a.closed))
    }
    /// Stop and wait for the post-stop tail (at most `STOP_TAIL`) to be kept.
    pub fn close(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        self.join()
    }
    /// Cancel path: stop immediately, skipping the tail.
    pub fn close_now(&mut self) -> Result<()> {
        self.abort.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        self.join()
    }
    fn join(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("microphone worker crashed"))?;
        }
        Ok(())
    }
}

fn finish_capture(audio: &Mutex<Audio>, result: Result<()>) {
    let result_error = result.err().map(|error| format!("microphone: {error:#}"));
    let (mut audio, poisoned) = match audio.lock() {
        Ok(audio) => (audio, false),
        Err(poisoned) => (poisoned.into_inner(), true),
    };
    if audio.error.is_none() {
        audio.error = result_error;
    }
    if poisoned && audio.error.is_none() {
        audio.error = Some("microphone buffer mutex poisoned".into());
    }
    audio.closed = true;
}

fn record_error(audio: &Mutex<Audio>, error: String) {
    let mut audio = match audio.lock() {
        Ok(audio) => audio,
        Err(poisoned) => poisoned.into_inner(),
    };
    if audio.error.is_none() {
        audio.error = Some(error);
    }
}

fn lock_audio(audio: &Mutex<Audio>) -> Result<MutexGuard<'_, Audio>> {
    match audio.lock() {
        Ok(audio) => Ok(audio),
        Err(poisoned) => {
            let audio = poisoned.into_inner();
            if let Some(error) = &audio.error {
                bail!("{error}");
            }
            bail!("microphone buffer mutex poisoned");
        }
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.abort.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
    }
}

/// First-run guidance. macOS attributes microphone access to the terminal app
/// hosting thegn, and a denial often surfaces as a missing or unopenable device.
#[cfg(target_os = "macos")]
const NO_DEVICE_HINT: &str = "no default input device; connect a microphone and allow Microphone for your terminal app in System Settings > Privacy & Security";
#[cfg(not(target_os = "macos"))]
const NO_DEVICE_HINT: &str = "no default input device; connect a microphone and check the default source in PipeWire/PulseAudio/ALSA (`pactl list sources short`)";
#[cfg(target_os = "macos")]
const OPEN_HINT: &str = "could not open the microphone; allow Microphone for your terminal app in System Settings > Privacy & Security, then restart it";
#[cfg(not(target_os = "macos"))]
const OPEN_HINT: &str =
    "could not open the microphone; another app may hold it or the default source is misconfigured";

fn convert_samples<'a, T: Copy>(
    scratch: &'a mut Vec<f32>,
    samples: &[T],
    convert: impl Fn(T) -> f32,
) -> &'a [f32] {
    scratch.clear();
    scratch.extend(samples.iter().map(|&sample| convert(sample)));
    scratch.as_slice()
}

fn run(
    audio: Arc<Mutex<Audio>>,
    max_seconds: u64,
    stop: &AtomicBool,
    abort: &AtomicBool,
) -> Result<()> {
    let host = cpal::default_host();
    let device = host.default_input_device().context(NO_DEVICE_HINT)?;
    let supported = device.default_input_config().context(OPEN_HINT)?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let limit = max_seconds as usize * SAMPLE_RATE;
    let mut normalizer = Normalizer::new(config.sample_rate, config.channels as usize);
    let on_error = audio.clone();
    let input = audio.clone();
    let mut converted: Vec<f32> = Vec::new();
    // Use CPAL's raw callback to handle all common hardware sample formats.
    let stream = device
        .build_input_stream_raw(
            config,
            format,
            move |data, _| {
                let samples: &[f32] = match format {
                    cpal::SampleFormat::F32 => data.as_slice::<f32>().unwrap_or_default(),
                    cpal::SampleFormat::F64 => convert_samples(
                        &mut converted,
                        data.as_slice::<f64>().unwrap_or_default(),
                        |v| v as f32,
                    ),
                    cpal::SampleFormat::I16 => convert_samples(
                        &mut converted,
                        data.as_slice::<i16>().unwrap_or_default(),
                        |v| v as f32 / 32768.0,
                    ),
                    cpal::SampleFormat::U16 => convert_samples(
                        &mut converted,
                        data.as_slice::<u16>().unwrap_or_default(),
                        |v| (v as f32 - 32768.0) / 32768.0,
                    ),
                    cpal::SampleFormat::I32 => convert_samples(
                        &mut converted,
                        data.as_slice::<i32>().unwrap_or_default(),
                        |v| v as f32 / 2147483648.0,
                    ),
                    _ => {
                        record_error(&input, "unsupported microphone sample format".into());
                        return;
                    }
                };
                if let Ok(mut a) = input.lock() {
                    normalizer.push(samples, &mut a.samples, limit);
                }
            },
            move |e| {
                record_error(&on_error, e.to_string());
            },
            Some(Duration::from_secs(5)),
        )
        .context(OPEN_HINT)?;
    stream.play().context(OPEN_HINT)?;
    let deadline = Instant::now() + Duration::from_secs(max_seconds);
    let mut stop_seen: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if now >= deadline || abort.load(Ordering::Acquire) {
            break;
        }
        if stop_seen.is_none() && stop.load(Ordering::Acquire) {
            stop_seen = Some(now);
        }
        if tail_done(stop_seen, now, STOP_TAIL) {
            break;
        }
        if lock_audio(&audio)?.error.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // The duration cap aborts an in-flight preview just like an explicit stop,
    // leaving the independent final-pass deadline available for the recording.
    stop.store(true, Ordering::Release);
    drop(stream); // Close device before any final inference.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn capture(audio: Arc<Mutex<Audio>>) -> Capture {
        Capture {
            audio,
            stop: Arc::new(AtomicBool::new(false)),
            abort: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }

    #[test]
    fn healthy_capture_finalizes_samples_without_inventing_an_error() {
        let audio = Arc::new(Mutex::new(Audio {
            samples: vec![0.25, -0.5],
            ..Audio::default()
        }));
        finish_capture(&audio, Ok(()));

        let capture = capture(audio);
        assert_eq!(capture.progress().expect("healthy progress"), (2, true));
        assert_eq!(
            capture.snapshot(None).expect("healthy snapshot"),
            (0, vec![0.25, -0.5], true)
        );
    }

    #[test]
    fn poisoned_capture_preserves_the_callback_error_through_finalization() {
        let audio = Arc::new(Mutex::new(Audio::default()));
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = audio.lock().expect("mutex starts unpoisoned");
                panic!("poison capture mutex");
            }))
            .is_err()
        );

        record_error(&audio, "device disappeared".into());
        finish_capture(
            &audio,
            Err(anyhow::anyhow!("microphone buffer mutex poisoned")),
        );

        let error = match capture(audio).progress() {
            Ok(_) => panic!("poisoned capture returns its callback error"),
            Err(error) => error,
        };
        assert_eq!(error.to_string(), "device disappeared");
    }

    #[test]
    fn sample_conversion_reuses_its_scratch_buffer() {
        let mut scratch = Vec::new();
        let first = convert_samples(&mut scratch, &[1_i16, -2], |v| v as f32 / 32768.0);
        assert_eq!(first, &[1.0_f32 / 32768.0, -2.0_f32 / 32768.0][..]);
        let capacity = scratch.capacity();
        let pointer = scratch.as_ptr();
        let second = convert_samples(&mut scratch, &[3_i16], |v| v as f32 / 32768.0);
        assert_eq!(second, &[3.0_f32 / 32768.0][..]);
        assert_eq!(scratch.capacity(), capacity);
        assert_eq!(scratch.as_ptr(), pointer);
    }

    #[test]
    fn device_failures_tell_the_user_where_to_look() {
        assert!(NO_DEVICE_HINT.starts_with("no default input device"));
        assert!(OPEN_HINT.starts_with("could not open the microphone"));
        let permission_site = if cfg!(target_os = "macos") {
            "Privacy & Security"
        } else {
            "PipeWire"
        };
        assert!(NO_DEVICE_HINT.contains(permission_site) || OPEN_HINT.contains(permission_site));
    }
}
