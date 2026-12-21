//! A cheap frame-stats recorder.
//!
//! Disabled, [`FrameRecorder::record`] is one branch. Enabled (the shell turns
//! it on with `THEGN_GUI_STATS=1`), it keeps a fixed ring of the last
//! [`WINDOW`] frames — no allocation after construction — and reports p50/p99
//! CPU time plus totals of the deterministic work-shape counters.

use std::time::Duration;

/// Rolling window length, in frames.
pub const WINDOW: usize = 240;

/// The work one frame did. Everything except `cpu` is deterministic, so tests
/// assert on those, never on wall-clock time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameWork {
    /// CPU time to rebuild lists, upload and encode (not GPU time).
    pub cpu: Duration,
    /// Bytes written to GPU buffers and textures.
    pub upload_bytes: u64,
    /// Draw calls encoded.
    pub draw_calls: u32,
    /// Instances drawn.
    pub instances: u32,
    /// Whether a frame was presented (false = skipped: no damage, hidden, or
    /// no surface texture).
    pub presented: bool,
}

/// Summary over the rolling window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameSummary {
    /// Frames presented in the window.
    pub presented: u32,
    /// Frames skipped in the window.
    pub skipped: u32,
    /// Median CPU time of presented frames.
    pub cpu_p50: Duration,
    /// 99th-percentile CPU time of presented frames.
    pub cpu_p99: Duration,
    /// Total upload bytes in the window.
    pub upload_bytes: u64,
    /// Mean draw calls per presented frame.
    pub draw_calls_mean: f64,
    /// Mean instances per presented frame.
    pub instances_mean: f64,
}

/// Ring-buffer recorder.
#[derive(Clone, Debug)]
pub struct FrameRecorder {
    enabled: bool,
    ring: Box<[FrameWork; WINDOW]>,
    next: usize,
    len: usize,
    scratch: Vec<Duration>,
}

impl FrameRecorder {
    /// A recorder; when `enabled` is false it records nothing.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ring: Box::new([FrameWork::default(); WINDOW]),
            next: 0,
            len: 0,
            scratch: Vec::with_capacity(if enabled { WINDOW } else { 0 }),
        }
    }

    /// Whether recording is on.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Record one frame (presented or skipped).
    pub fn record(&mut self, w: FrameWork) {
        if !self.enabled {
            return;
        }
        self.ring[self.next] = w;
        self.next = (self.next + 1) % WINDOW;
        self.len = (self.len + 1).min(WINDOW);
    }

    /// Frames recorded so far (saturates at [`WINDOW`]).
    pub fn len(&self) -> usize {
        self.len
    }

    /// True when nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Summarise the window. Not on the hot path (sorts a scratch copy).
    pub fn summary(&mut self) -> FrameSummary {
        let frames = &self.ring[..self.len];
        let mut s = FrameSummary::default();
        self.scratch.clear();
        let (mut draws, mut inst) = (0u64, 0u64);
        for f in frames {
            s.upload_bytes += f.upload_bytes;
            if f.presented {
                s.presented += 1;
                self.scratch.push(f.cpu);
                draws += u64::from(f.draw_calls);
                inst += u64::from(f.instances);
            } else {
                s.skipped += 1;
            }
        }
        if !self.scratch.is_empty() {
            self.scratch.sort_unstable();
            let pick =
                |q: f64| self.scratch[((self.scratch.len() - 1) as f64 * q).round() as usize];
            s.cpu_p50 = pick(0.5);
            s.cpu_p99 = pick(0.99);
            s.draw_calls_mean = draws as f64 / f64::from(s.presented);
            s.instances_mean = inst as f64 / f64::from(s.presented);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_records_nothing() {
        let mut r = FrameRecorder::new(false);
        r.record(FrameWork {
            presented: true,
            ..Default::default()
        });
        assert!(r.is_empty());
    }

    #[test]
    fn percentiles_and_counts_over_the_window() {
        let mut r = FrameRecorder::new(true);
        for i in 1..=100u64 {
            r.record(FrameWork {
                cpu: Duration::from_micros(i),
                upload_bytes: 10,
                draw_calls: 4,
                instances: 100,
                presented: true,
            });
        }
        r.record(FrameWork::default());
        let s = r.summary();
        assert_eq!((s.presented, s.skipped), (100, 1));
        assert_eq!(s.cpu_p50, Duration::from_micros(51));
        assert_eq!(s.cpu_p99, Duration::from_micros(99));
        assert_eq!(s.upload_bytes, 1000);
        assert_eq!(s.draw_calls_mean, 4.0);
    }

    #[test]
    fn ring_wraps() {
        let mut r = FrameRecorder::new(true);
        for _ in 0..WINDOW + 7 {
            r.record(FrameWork {
                presented: true,
                ..Default::default()
            });
        }
        assert_eq!(r.len(), WINDOW);
        assert_eq!(r.summary().presented as usize, WINDOW);
    }
}
