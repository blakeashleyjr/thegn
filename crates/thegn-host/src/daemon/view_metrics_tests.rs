//! The metrics producer: the fold's transitions, the refresh timer's gate, and
//! the command collector run against real (stand-in) programs.

use super::*;
use std::time::Instant;

fn sample(name: &str, value: f64) -> MetricSampleView {
    MetricSampleView {
        name: name.into(),
        value,
        labels: Default::default(),
    }
}

#[test]
fn a_target_goes_up_then_stale_and_keeps_its_last_samples() {
    let mut memory = TargetMemory::default();
    let up = fold(&mut memory, Ok(vec![sample("x", 1.0)]), "svc", "http://u");
    assert_eq!(up.health, MetricHealthView::Up);
    assert_eq!(up.error, None);
    let stale = fold(&mut memory, Err("timed out".into()), "svc", "http://u");
    assert_eq!(stale.health, MetricHealthView::Stale);
    assert_eq!(stale.samples, vec![sample("x", 1.0)], "last good kept");
    assert_eq!(stale.error.as_deref(), Some("timed out"));
    let again = fold(&mut memory, Ok(vec![sample("x", 2.0)]), "svc", "http://u");
    assert_eq!(again.health, MetricHealthView::Up);
    assert_eq!(again.samples, vec![sample("x", 2.0)]);
}

#[test]
fn a_target_that_never_succeeded_is_an_error_with_no_samples() {
    let mut memory = TargetMemory::default();
    let down = fold(&mut memory, Err("refused".into()), "svc", "http://u");
    assert_eq!(down.health, MetricHealthView::Error);
    assert!(down.samples.is_empty());
}

#[test]
fn the_timer_exists_only_when_a_target_is_configured() {
    let mut cfg = MetricsConfig::default();
    assert_eq!(next_refresh(&cfg), None);
    cfg.targets.push(MetricsTarget {
        name: "svc".into(),
        url: "http://127.0.0.1:1/metrics".into(),
        kind: Default::default(),
        command: Vec::new(),
        metrics: Vec::new(),
        labels: Default::default(),
    });
    assert_eq!(next_refresh(&cfg), Some(Duration::from_secs(5)));
    // A sub-second interval is floored: the timer cannot spin.
    cfg.interval_secs = 0.0;
    assert_eq!(next_refresh(&cfg), Some(Duration::from_secs(1)));
}

#[test]
fn target_display_prefers_argv_for_command_collectors() {
    use thegn_core::config::{MetricsTarget, MetricsTargetKind};
    let scrape = MetricsTarget {
        name: "svc".into(),
        url: "http://127.0.0.1:9091/metrics".into(),
        kind: MetricsTargetKind::Prometheus,
        command: Vec::new(),
        metrics: Vec::new(),
        labels: Default::default(),
    };
    assert_eq!(target_display(&scrape), "http://127.0.0.1:9091/metrics");
    let cmd = MetricsTarget {
        name: "gpu".into(),
        url: String::new(),
        kind: MetricsTargetKind::Command,
        command: vec!["vendor-smi".into(), "--prometheus".into()],
        metrics: Vec::new(),
        labels: Default::default(),
    };
    assert_eq!(target_display(&cmd), "$ vendor-smi --prometheus");
}

// The collector runs a real argv, so these are unix-gated smoke tests using
// `sh -c` purely as a stand-in program that prints to stdout. `collect_command`
// itself never introduces a shell — the argv is whatever the config supplies.
#[cfg(unix)]
#[test]
fn collect_command_captures_stdout_and_parses() {
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "printf 'vendorx_gpu_busy 42\\n'".to_string(),
    ];
    let out = collect_command(&argv, Duration::from_secs(5), 4096).expect("collector runs");
    let samples = parse_metrics(&out);
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].name, "vendorx_gpu_busy");
    assert_eq!(samples[0].value, 42.0);
}

#[cfg(unix)]
#[test]
fn collect_command_times_out_a_wedged_collector() {
    let argv = vec!["sleep".to_string(), "30".to_string()];
    let err = collect_command(&argv, Duration::from_millis(150), 4096).unwrap_err();
    assert!(err.contains("timed out"), "{err}");
}

#[cfg(unix)]
#[test]
fn collect_command_enforces_the_output_cap() {
    // Print 5000 bytes with a 100-byte cap → refused.
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "head -c 5000 /dev/zero | tr '\\0' 'x'".to_string(),
    ];
    let err = collect_command(&argv, Duration::from_secs(5), 100).unwrap_err();
    assert!(err.contains("too large"), "{err}");
}

#[cfg(unix)]
#[test]
fn collect_command_reports_a_missing_program() {
    let argv = vec!["thegn-no-such-collector-xyz".to_string()];
    assert!(collect_command(&argv, Duration::from_secs(1), 4096).is_err());
}

#[cfg(unix)]
#[test]
fn collect_command_times_out_when_stdout_closes_but_process_lives() {
    // Closes stdout immediately, then sleeps: EOF is not exit.
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "exec >&-; sleep 30".to_string(),
    ];
    let t = Instant::now();
    let err = collect_command(&argv, Duration::from_millis(300), 4096).unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[cfg(unix)]
#[test]
fn collect_command_does_not_hang_on_descendant_held_stdout() {
    // A backgrounded descendant inherits stdout and outlives the leader.
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "sleep 30 & sleep 30".to_string(),
    ];
    let t = Instant::now();
    let err = collect_command(&argv, Duration::from_millis(300), 4096).unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[cfg(unix)]
#[test]
fn collect_command_rejects_nonzero_exit() {
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "printf 'x 1\\n'; exit 3".to_string(),
    ];
    let err = collect_command(&argv, Duration::from_secs(5), 4096).unwrap_err();
    assert!(err.contains("exit"), "{err}");
}

#[test]
fn scrape_body_accepts_small_metrics_with_maximum_body_cap() {
    let body = "sample_metric 1\n";
    let read = read_limited_body(body.as_bytes(), usize::MAX).expect("body is within cap");
    assert_eq!(read, body);
}
