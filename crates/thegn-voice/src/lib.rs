//! Native audio/inference leaf. No core, host, terminal, or database dependency.
//! Native handles belong exclusively to the disposable voice worker process.
// Every public type implements Debug (Rust API Guidelines C-DEBUG).
#![warn(missing_debug_implementations)]
#[cfg(all(test, unix))]
#[path = "build_support.rs"]
mod build_support;
#[cfg(all(
    feature = "native",
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
))]
pub mod capture;
pub mod level;
#[cfg(all(
    feature = "native",
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
))]
pub mod whisper;

/// Whether this build links native capture and Whisper (feature `native` on a
/// supported target: Linux glibc or macOS). False on musl/Windows builds.
pub const NATIVE_COMPILED: bool = cfg!(all(
    feature = "native",
    any(
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    )
));

pub const SAMPLE_RATE: usize = 16_000;
pub const WINDOW_SAMPLES: usize = 8 * SAMPLE_RATE;
pub const PREVIEW_STEP: usize = SAMPLE_RATE;
/// How long capture keeps recording after stop, so the last syllable is kept.
pub const STOP_TAIL: std::time::Duration = std::time::Duration::from_millis(250);

/// True once the post-stop tail has elapsed. `None` means stop was not seen.
pub fn tail_done(
    stop_seen: Option<std::time::Instant>,
    now: std::time::Instant,
    tail: std::time::Duration,
) -> bool {
    stop_seen.is_some_and(|seen| now.saturating_duration_since(seen) >= tail)
}

/// Keep the newest words visible during long utterances. The host applies its
/// cell-width/control filtering after this UTF-8-safe byte bound.
pub fn preview_snippet(text: &str) -> &str {
    let mut start = text.len().saturating_sub(160);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Streaming area resampler. Carries fractional frames across callbacks;
/// averages channels and integrates each input frame over 16 kHz output bins.
/// Memory and output rate are independent of the hardware sample rate.
#[derive(Debug)]
pub struct Normalizer {
    rate: u32,
    channels: usize,
    filled: u32,
    sum: f64,
    partial_frame: Vec<f32>,
}
impl Normalizer {
    pub fn new(rate: u32, channels: usize) -> Self {
        assert!(rate > 0 && channels > 0);
        Self {
            rate,
            channels,
            filled: 0,
            sum: 0.0,
            partial_frame: Vec::with_capacity(channels),
        }
    }
    pub fn push(&mut self, input: &[f32], output: &mut Vec<f32>, limit: usize) {
        let mut offset = 0;
        if !self.partial_frame.is_empty() {
            let needed = self.channels - self.partial_frame.len();
            let take = needed.min(input.len());
            self.partial_frame.extend_from_slice(&input[..take]);
            offset = take;
            if self.partial_frame.len() == self.channels {
                let partial_frame = std::mem::take(&mut self.partial_frame);
                self.push_frame(&partial_frame, output, limit);
                self.partial_frame = partial_frame;
                self.partial_frame.clear();
            } else {
                return;
            }
        }
        let complete_len = (input.len() - offset) / self.channels * self.channels;
        for frame in input[offset..offset + complete_len].chunks_exact(self.channels) {
            self.push_frame(frame, output, limit);
        }
        self.partial_frame
            .extend_from_slice(&input[offset + complete_len..]);
    }

    fn push_frame(&mut self, frame: &[f32], output: &mut Vec<f32>, limit: usize) {
        let value = frame
            .iter()
            .map(|x| {
                if x.is_finite() {
                    x.clamp(-1.0, 1.0) as f64
                } else {
                    0.0
                }
            })
            .sum::<f64>()
            / self.channels as f64;
        let mut remaining = SAMPLE_RATE as u32;
        while remaining > 0 {
            let n = remaining.min(self.rate - self.filled);
            self.sum += value * n as f64;
            self.filled += n;
            remaining -= n;
            if self.filled == self.rate {
                if output.len() < limit {
                    output.push((self.sum / self.rate as f64) as f32);
                }
                self.filled = 0;
                self.sum = 0.0;
            }
        }
    }
}

/// PCM16 mono WAV, generated in memory; never writes a recording to disk.
pub fn wav(samples: &[f32]) -> Vec<u8> {
    let size = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(size as usize + 44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(size + 36).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&32_000u32.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&size.to_le_bytes());
    for x in samples {
        out.extend_from_slice(&((x.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).to_le_bytes());
    }
    out
}

/// Revisions to the same window replace its tail. When a window advances,
/// merge the longest word overlap, preserving the committed prefix.
#[derive(Debug, Default)]
pub struct RollingTranscript {
    prefix: String,
    tail: String,
    start: usize,
}
impl RollingTranscript {
    pub fn update(&mut self, start: usize, text: &str) -> String {
        let text = preview_tail(text).trim();
        let words: Vec<_> = text.split_whitespace().collect();
        if start != self.start {
            let old: Vec<_> = self.tail.split_whitespace().collect();
            let overlap = (1..=old.len().min(words.len()).min(256))
                .rev()
                .find(|&n| {
                    old[old.len() - n..]
                        .iter()
                        .zip(&words[..n])
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
                })
                .unwrap_or(0);
            // Languages without word separators need character overlap. Keep
            // the search finite even when a remote provider returns huge text.
            if overlap == 0 && old.len() == 1 && words.len() == 1 && !self.tail.is_ascii() {
                let keep = self
                    .tail
                    .char_indices()
                    .rev()
                    .take(512)
                    .filter(|(i, _)| text.starts_with(&self.tail[*i..]))
                    .map(|(i, _)| i)
                    .last();
                if let Some(keep) = keep {
                    self.prefix.push_str(&self.tail[..keep]);
                    self.prefix = preview_tail(&self.prefix).into();
                    self.tail = text.into();
                    self.start = start;
                    return format!("{}{}", self.prefix, self.tail);
                }
            }
            let stable = old[..old.len() - overlap].join(" ");
            if !stable.is_empty() {
                if !self.prefix.is_empty() && !self.prefix.ends_with(' ') {
                    self.prefix.push(' ');
                }
                self.prefix.push_str(&stable);
                self.prefix.push(' ');
            }
            self.prefix = preview_tail(&self.prefix).into();
            self.start = start;
        }
        self.tail = words.join(" ");
        format!("{}{}", self.prefix, self.tail).trim().into()
    }
}

fn preview_tail(text: &str) -> &str {
    let mut start = text.len().saturating_sub(32 * 1024);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tail_done_waits_for_the_tail_after_stop() {
        let t0 = std::time::Instant::now();
        let tail = STOP_TAIL;
        assert!(!tail_done(None, t0 + tail * 2, tail));
        assert!(!tail_done(Some(t0), t0, tail));
        assert!(!tail_done(Some(t0), t0 + tail / 2, tail));
        assert!(tail_done(Some(t0), t0 + tail, tail));
        assert!(tail_done(Some(t0), t0 + tail * 2, tail));
    }
    #[test]
    fn long_previews_keep_new_speech_visible_without_splitting_unicode() {
        let text = format!("{} latest spoken words", "界".repeat(200));
        let snippet = preview_snippet(&text);
        assert!(snippet.len() <= 160);
        assert!(snippet.ends_with("latest spoken words"));
        assert!(!snippet.starts_with('\u{fffd}'));
    }
    #[test]
    fn resampling_is_bounded_and_callback_independent() {
        for rate in [8000, 16000, 44100, 48000, 96000] {
            let input = vec![0.25; rate * 2];
            let mut a = Vec::new();
            let mut b = Vec::new();
            Normalizer::new(rate as u32, 2).push(&input, &mut a, SAMPLE_RATE);
            let mut n = Normalizer::new(rate as u32, 2);
            for chunk in input.chunks(14) {
                n.push(chunk, &mut b, SAMPLE_RATE);
            }
            assert_eq!(a, b);
            assert_eq!(a.len(), SAMPLE_RATE);
            assert!(a.iter().all(|x| (*x - 0.25).abs() < 0.0001));
        }
    }
    #[test]
    fn resampling_carries_partial_channel_frames_across_callbacks() {
        let mut normalizer = Normalizer::new(16_000, 2);
        let mut output = Vec::new();

        normalizer.push(&[0.2], &mut output, 10);
        assert!(output.is_empty());
        normalizer.push(&[0.4, 0.6, 0.8, 1.0], &mut output, 10);

        let mut unsplit = Vec::new();
        Normalizer::new(16_000, 2).push(&[0.2, 0.4, 0.6, 0.8, 1.0], &mut unsplit, 10);
        assert_eq!(output, unsplit);
    }
    #[test]
    fn wav_has_exact_pcm_header() {
        let w = wav(&[0.0, 1.0, -1.0]);
        assert_eq!(w.len(), 50);
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(&w[40..44], &6u32.to_le_bytes());
    }
    #[test]
    fn overlapping_windows_and_revisions_do_not_duplicate_words() {
        let mut r = RollingTranscript::default();
        assert_eq!(r.update(0, "one too"), "one too");
        assert_eq!(r.update(0, "one two three"), "one two three");
        assert_eq!(r.update(1, "two three four"), "one two three four");
        assert_eq!(r.update(1, "two three five"), "one two three five");
    }
    #[test]
    fn preview_handles_non_segmented_languages_and_bounds_provider_text() {
        let mut r = RollingTranscript::default();
        assert_eq!(r.update(0, "你好世界"), "你好世界");
        assert_eq!(r.update(1, "世界再见"), "你好世界再见");
        assert_eq!(r.update(1, "世界另见"), "你好世界另见");
        let huge = "界".repeat(100_000);
        assert!(r.update(2, &huge).len() <= 64 * 1024 + 1);
    }

    #[test]
    fn rolling_transcript_normalizes_whitespace_without_resplitting() {
        let mut r = RollingTranscript::default();
        assert_eq!(r.update(0, "  one   two\nthree  "), "one two three");
        assert_eq!(r.update(0, "one\t two   four"), "one two four");
        assert_eq!(r.update(1, "two   four   five"), "one two four five");
    }

    #[test]
    fn rolling_transcript_trims_window_edges_for_character_overlap() {
        let mut r = RollingTranscript::default();
        assert_eq!(r.update(0, "你好世界"), "你好世界");
        assert_eq!(r.update(1, "世界再见 "), "你好世界再见");
        assert_eq!(r.update(2, "再见朋友"), "你好世界再见朋友");
    }
}
