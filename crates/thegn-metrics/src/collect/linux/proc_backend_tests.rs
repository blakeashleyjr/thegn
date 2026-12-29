use std::time::{Duration, Instant};

use crate::collect::ProcSampleRequest;
use crate::procs_fs::{FakeProcFs, FakeProcess};
use crate::procs_linux::ProcTable;

use super::{NativeBackend, owner_of_table, reset_with, sample_with};

fn process(pid: u32, ppid: u32, utime: u64, starttime: u64) -> FakeProcess {
    let stat = format!(
        "{pid} (worker {pid}) S {ppid} 1 1 0 0 0 0 0 0 0 {utime} 0 0 0 0 0 1 0 {starttime} 1 1"
    );
    FakeProcess {
        stat: stat.into_bytes(),
        uid: 1000,
        cmdline: vec![b'w'; 4096],
        cgroup: Vec::new(),
    }
}

struct SummaryRow {
    pid: u32,
    ppid: u32,
    state: char,
    threads: u64,
    flags: u64,
    rss_pages: u64,
}

fn summary_process(row: SummaryRow, utime: u64, starttime: u64) -> FakeProcess {
    let stat = format!(
        "{pid} (worker {pid}) {state} {ppid} 1 1 0 0 {flags} 0 0 0 0 {utime} 0 0 0 0 0 {threads} 0 {starttime} 1 {rss_pages}",
        pid = row.pid,
        state = row.state,
        ppid = row.ppid,
        flags = row.flags,
        threads = row.threads,
        rss_pages = row.rss_pages,
    );
    FakeProcess {
        stat: stat.into_bytes(),
        uid: 1000,
        cmdline: Vec::new(),
        cgroup: Vec::new(),
    }
}

fn request(pane_pids: &[(u32, u32)], rows: usize) -> ProcSampleRequest<'_> {
    ProcSampleRequest {
        rows,
        self_pid: 99,
        daemon_pid: None,
        pane_pids,
        primed: false,
    }
}

#[test]
fn sampler_backend_samples_and_reset_clear_native_baseline_and_kept_handles() {
    let mut fs = FakeProcFs::new();
    for pid in 1..=3 {
        fs.insert(pid, process(pid, 1, 10, 250));
    }
    let mut native = NativeBackend::with(fs, 8, Some(1_700_000_000), Some(100), Some(4096));
    let panes = [(1, 4)];
    let mut primed = false;

    let (first, successful) = sample_with(
        &mut native,
        request(&panes, 20),
        Instant::now(),
        20,
        &mut primed,
    );
    assert!(successful);
    assert!(!first.primed);
    primed = successful;
    assert_eq!(first.procs.len(), 3);
    assert!(first.procs.iter().all(|row| row.start_ticks == Some(250)));
    assert!(native.last_sample.is_some());
    assert_eq!(native.pass_time, Duration::ZERO);

    native.table.fs_mut().reset_ops();
    let (second, successful) = sample_with(
        &mut native,
        request(&panes, 20),
        Instant::now() + Duration::from_secs(2),
        22,
        &mut primed,
    );
    assert!(successful);
    assert!(second.primed);
    assert_eq!(
        native.table.fs().ops().reads,
        3,
        "one stat read per listed pid"
    );
    primed = successful;
    assert!(primed);
    // Both instants come from separate Instant::now() calls, so allow scheduling jitter.
    assert!(
        native.pass_time >= Duration::from_secs(2) && native.pass_time < Duration::from_secs(3)
    );
    assert!(!native.previous_pids.is_empty());

    let held_before_reset = native.table.kept_count();
    native.table.fs_mut().reset_ops();
    reset_with(&mut native, &mut primed);
    assert_eq!(native.table.entries().len(), 0);
    assert_eq!(native.table.kept_count(), 0);
    assert_eq!(native.table.fs().ops().closes, held_before_reset);
    assert!(
        native
            .table
            .entries()
            .iter()
            .all(|entry| !entry.has_kept_fd())
    );
    assert!(native.previous_pids.is_empty());
    assert_eq!(native.pass_time, Duration::ZERO);
    assert!(native.last_sample.is_none());
    assert!(!primed);

    let (after_reset, successful) = sample_with(
        &mut native,
        request(&panes, 20),
        Instant::now() + Duration::from_secs(10),
        30,
        &mut primed,
    );
    assert!(successful);
    assert!(!after_reset.primed);
}

#[test]
fn overflowing_rss_is_zero_in_the_displayed_native_row() {
    let mut fs = FakeProcFs::new();
    fs.insert(
        1,
        summary_process(
            SummaryRow {
                pid: 1,
                ppid: 0,
                state: 'S',
                threads: 1,
                flags: 0,
                rss_pages: 1 << 52,
            },
            10,
            250,
        ),
    );
    let mut native = NativeBackend::with(fs, 8, None, Some(100), Some(4096));
    let mut primed = false;

    let (snapshot, successful) = sample_with(
        &mut native,
        request(&[], 1),
        Instant::now(),
        20,
        &mut primed,
    );

    assert!(successful);
    assert_eq!(snapshot.procs.len(), 1);
    assert_eq!(snapshot.procs[0].rss_bytes, 0);
}

#[test]
fn native_projection_uses_pass_stat_and_keeps_the_722_pid_pass_bounded() {
    let mut fs = FakeProcFs::new();
    for pid in 1..=722_u32 {
        let parent = if pid == 1 { 1 } else { 1000 };
        fs.insert(pid, process(pid, parent, 10, 250));
    }
    let mut native = NativeBackend::with(fs, 4096, Some(1_700_000_000), Some(100), Some(4096));
    let visible = (1..=40).map(|pid| (pid, 7)).collect::<Vec<_>>();
    let mut primed = false;

    let (first, successful) = sample_with(
        &mut native,
        request(&visible, 40),
        Instant::now(),
        20,
        &mut primed,
    );
    assert!(successful);
    assert!(!first.primed);
    native.table.fs_mut().reset_ops();

    let (snapshot, successful) = sample_with(
        &mut native,
        request(&visible, 40),
        Instant::now() + Duration::from_secs(2),
        20,
        &mut primed,
    );

    assert!(successful);
    assert!(native.table.fs().ops().total() <= 1000);
    assert_eq!(
        native.table.fs().ops().reads,
        722,
        "one stat read per listed PID"
    );
    assert_eq!(snapshot.total, 722);
    assert_eq!(snapshot.procs.len(), 40);
    let first = snapshot.procs.iter().find(|row| row.pid == 1).unwrap();
    assert_eq!(first.ppid, Some(1));
    assert_eq!(first.name, "worker 1");
    assert_eq!(first.start_ticks, Some(250));
    assert_eq!(first.start_time, 1_700_000_002);
    assert_eq!(first.rss_bytes, 4096);
    assert_eq!(first.owner, crate::procs::ProcOwner::Pane(7));

    native.boot_time = None;
    let (without_btime, successful) = sample_with(
        &mut native,
        request(&visible, 40),
        Instant::now() + Duration::from_secs(4),
        20,
        &mut primed,
    );
    assert!(successful);
    let first_without_btime = without_btime.procs.iter().find(|row| row.pid == 1).unwrap();
    assert_eq!(first_without_btime.start_time, 0);
    assert_eq!(first_without_btime.start_ticks, Some(250));
}

#[test]
fn native_owner_walk_matches_self_daemon_and_pane_rules() {
    let mut fs = FakeProcFs::new();
    for (pid, parent) in [(10, 20), (20, 30), (30, 40), (40, 40)] {
        fs.insert(pid, process(pid, parent, 10, 250));
    }
    let mut table = ProcTable::with_kept_max(fs, 0);
    table.pass(Duration::from_secs(1), &[]).unwrap();
    let panes = [(30, 8)];

    assert_eq!(
        owner_of_table(&table, 10, 40, None, &[]),
        crate::procs::ProcOwner::ThegnSelf
    );
    assert_eq!(
        owner_of_table(&table, 10, 99, Some(40), &[]),
        crate::procs::ProcOwner::ThegnDaemon
    );
    assert_eq!(
        owner_of_table(&table, 10, 99, None, &panes),
        crate::procs::ProcOwner::Pane(8)
    );
    assert_eq!(
        owner_of_table(&table, 10, 99, None, &[]),
        crate::procs::ProcOwner::Other
    );
}

#[test]
fn failed_list_does_not_mark_a_native_sampler_primed() {
    let mut fs = FakeProcFs::new();
    fs.insert(7, process(7, 1, 10, 250));
    let mut native = NativeBackend::with(fs, 8, None, Some(100), Some(4096));
    native
        .table
        .fs_mut()
        .fail_next_list(std::io::ErrorKind::PermissionDenied);

    let mut primed = false;
    let (failed, successful) = sample_with(
        &mut native,
        request(&[], 20),
        Instant::now(),
        10,
        &mut primed,
    );
    assert!(!successful);
    assert!(!failed.primed);
    assert!(!primed);
    assert!(native.previous_pids.is_empty());

    let (recovered, successful) = sample_with(
        &mut native,
        request(&[], 20),
        Instant::now() + Duration::from_secs(2),
        12,
        &mut primed,
    );
    assert!(successful);
    assert!(!recovered.primed);
}

#[test]
fn native_projection_omits_zero_parent_pid() {
    let mut fs = FakeProcFs::new();
    fs.insert(1, process(1, 0, 10, 250));
    let mut native = NativeBackend::with(fs, 8, None, Some(100), Some(4096));
    let mut primed = false;
    let (snapshot, successful) = sample_with(
        &mut native,
        request(&[], 20),
        Instant::now(),
        10,
        &mut primed,
    );

    assert!(successful);
    assert_eq!(snapshot.procs.len(), 1);
    assert_eq!(snapshot.procs[0].ppid, None);
}

#[test]
fn transient_stat_error_projects_cpu_as_absent_but_measured_zero_stays_numeric() {
    let mut fs = FakeProcFs::new();
    fs.insert(1, process(1, 0, 10, 250));
    fs.insert(2, process(2, 0, 10, 250));
    let mut native = NativeBackend::with(fs, 8, None, Some(100), Some(4096));
    let mut primed = false;

    let (first, successful) = sample_with(
        &mut native,
        request(&[], 20),
        Instant::now(),
        10,
        &mut primed,
    );
    assert!(successful);
    assert_eq!(first.procs.len(), 2);

    native
        .table
        .fs_mut()
        .fail_next_read(1, std::io::ErrorKind::WouldBlock);
    let (second, successful) = sample_with(
        &mut native,
        request(&[], 20),
        Instant::now() + Duration::from_secs(2),
        12,
        &mut primed,
    );

    assert!(successful);
    assert!(second.primed);
    assert_eq!(
        second
            .procs
            .iter()
            .find(|row| row.pid == 1)
            .unwrap()
            .cpu_pct,
        None,
        "the failed stat read must remain absent in the projected row"
    );
    assert_eq!(
        second
            .procs
            .iter()
            .find(|row| row.pid == 2)
            .unwrap()
            .cpu_pct,
        Some(0.0),
        "a successful unchanged stat is a measured zero"
    );
}

#[test]
fn native_summary_uses_every_live_entry_and_diffs_pid_start_identities() {
    let mut fs = FakeProcFs::new();
    let rows = [
        (99, 1, 'R', 1, 0, 1),
        (88, 1, 'S', 2, 0, 2),
        (77, 1, 'D', 3, 0, 3),
        (20, 77, 'Z', 4, 0, 4),
        (30, 2, 'T', 5, crate::procs_model::PF_KTHREAD, 5),
        (31, 1, 'I', 6, 0, 6),
        (32, 1, 'S', 7, 0, 7),
    ];
    for (pid, ppid, state, threads, flags, rss) in rows {
        fs.insert(
            pid,
            summary_process(
                SummaryRow {
                    pid,
                    ppid,
                    state,
                    threads,
                    flags,
                    rss_pages: rss,
                },
                10,
                250,
            ),
        );
    }
    let mut native = NativeBackend::with(fs, 16, None, Some(100), Some(4096));
    let mut primed = false;
    let panes = [(77, 5)];
    let (first, successful) = sample_with(
        &mut native,
        ProcSampleRequest {
            rows: 1,
            self_pid: 99,
            daemon_pid: Some(88),
            pane_pids: &panes,
            primed: false,
        },
        Instant::now(),
        20,
        &mut primed,
    );
    assert!(successful);
    let summary = first.summary.as_ref().expect("native summary");
    assert_eq!(first.total, 7);
    assert_eq!(summary.tasks, 7);
    assert_eq!(summary.threads, 28);
    assert_eq!(summary.kernel_threads, 1);
    assert_eq!(
        (summary.running, summary.sleeping, summary.disk_sleep),
        (1, 2, 1)
    );
    assert_eq!((summary.zombies, summary.stopped, summary.idle), (1, 1, 1));
    assert_eq!((summary.new, summary.exited), (None, None));
    assert_eq!(summary.owners.ui.count, 1);
    assert_eq!(summary.owners.daemon.count, 1);
    assert_eq!(summary.owners.panes.count, 2);
    assert_eq!(summary.owners.other.count, 3);
    assert_eq!(summary.owners.panes.rss_bytes, Some(7 * 4096));
    assert_eq!(summary.owners.other.rss_bytes, Some((5 + 6 + 7) * 4096));
    assert_eq!(summary.owners.ui.cpu_pct, None);
    assert_eq!(summary.owners.other.cpu_pct, None);

    for (pid, ppid, state, threads, flags, rss) in rows {
        native.table.fs_mut().insert(
            pid,
            summary_process(
                SummaryRow {
                    pid,
                    ppid,
                    state,
                    threads,
                    flags,
                    rss_pages: rss,
                },
                20,
                250,
            ),
        );
    }
    native.table.fs_mut().remove(32);
    native.table.fs_mut().insert(
        33,
        summary_process(
            SummaryRow {
                pid: 33,
                ppid: 1,
                state: 'S',
                threads: 1,
                flags: 0,
                rss_pages: 8,
            },
            20,
            500,
        ),
    );
    let (second, successful) = sample_with(
        &mut native,
        ProcSampleRequest {
            rows: 1,
            self_pid: 99,
            daemon_pid: Some(88),
            pane_pids: &panes,
            primed: false,
        },
        Instant::now() + Duration::from_secs(2),
        22,
        &mut primed,
    );
    assert!(successful);
    let summary = second.summary.as_ref().expect("native summary");
    assert_eq!((summary.new, summary.exited), (Some(1), Some(1)));
    assert!((summary.owners.ui.cpu_pct.unwrap_or(0.0) - 5.0).abs() < 0.1);
    assert!((summary.owners.panes.cpu_pct.unwrap_or(0.0) - 10.0).abs() < 0.1);
    assert!((summary.owners.other.cpu_pct.unwrap_or(0.0) - 10.0).abs() < 0.1);
}

#[test]
fn native_owner_totals_include_processes_beyond_the_display_cap() {
    let mut fs = FakeProcFs::new();
    for pid in 1..=100 {
        fs.insert(
            pid,
            summary_process(
                SummaryRow {
                    pid,
                    ppid: 1000,
                    state: 'S',
                    threads: 1,
                    flags: 0,
                    rss_pages: u64::from(pid),
                },
                10,
                250,
            ),
        );
    }
    let mut native = NativeBackend::with(fs, 64, None, Some(100), Some(4096));
    let mut primed = false;
    let sample_time = Instant::now();

    let (first, successful) = sample_with(
        &mut native,
        ProcSampleRequest {
            rows: 1,
            self_pid: 9999,
            daemon_pid: None,
            pane_pids: &[],
            primed: false,
        },
        sample_time,
        20,
        &mut primed,
    );
    assert!(successful);
    assert_eq!(
        first.procs.len(),
        64,
        "the visible process list stays capped"
    );
    let summary = first.summary.as_ref().expect("native summary");
    assert_eq!(summary.owners.other.count, 100);
    assert_eq!(summary.owners.other.rss_bytes, Some(5050 * 4096));

    for pid in 1..=100 {
        native.table.fs_mut().insert(
            pid,
            summary_process(
                SummaryRow {
                    pid,
                    ppid: 1000,
                    state: 'S',
                    threads: 1,
                    flags: 0,
                    rss_pages: u64::from(pid),
                },
                20,
                250,
            ),
        );
    }
    let (second, successful) = sample_with(
        &mut native,
        ProcSampleRequest {
            rows: 1,
            self_pid: 9999,
            daemon_pid: None,
            pane_pids: &[],
            primed: false,
        },
        sample_time + Duration::from_secs(2),
        22,
        &mut primed,
    );
    assert!(successful);
    let summary = second.summary.as_ref().expect("native summary");
    assert_eq!(summary.owners.other.count, 100);
    let hz = crate::procs_linux::clock_ticks_per_second().unwrap_or(100);
    let expected_cpu = 50_000.0 / hz as f64;
    assert!((summary.owners.other.cpu_pct.unwrap_or(0.0) - expected_cpu).abs() < 1.0);
}

#[test]
fn native_summary_splits_the_pane_bucket_per_pane() {
    // 99 = UI; panes 5 (root 77, child 20) and 6 (root 78); 31 = other.
    let rows = [(99, 1, 1), (77, 1, 3), (20, 77, 4), (78, 1, 5), (31, 1, 6)];
    let mut fs = FakeProcFs::new();
    let insert = |fs: &mut FakeProcFs, utime: u64| {
        for (pid, ppid, rss) in rows {
            fs.insert(
                pid,
                summary_process(
                    SummaryRow {
                        pid,
                        ppid,
                        state: 'S',
                        threads: 1,
                        flags: 0,
                        rss_pages: rss,
                    },
                    utime,
                    250,
                ),
            );
        }
    };
    insert(&mut fs, 10);
    let mut native = NativeBackend::with(fs, 16, None, Some(100), Some(4096));
    let mut primed = false;
    let panes = [(77, 5), (78, 6)];
    let req = || ProcSampleRequest {
        rows: 1,
        self_pid: 99,
        daemon_pid: None,
        pane_pids: &panes,
        primed: false,
    };
    let sample_time = Instant::now();
    let (first, successful) = sample_with(&mut native, req(), sample_time, 20, &mut primed);
    assert!(successful);
    let summary = first.summary.as_ref().expect("native summary");
    let ids = summary
        .pane_totals
        .iter()
        .map(|(pane, _)| *pane)
        .collect::<Vec<_>>();
    assert_eq!(ids, vec![5, 6]);
    assert_eq!(summary.pane_totals[0].1.count, 2);
    assert_eq!(summary.pane_totals[0].1.rss_bytes, Some(7 * 4096));
    assert_eq!(summary.pane_totals[1].1.count, 1);
    assert_eq!(summary.pane_totals[1].1.rss_bytes, Some(5 * 4096));
    // No CPU delta on the first pass: unknown, not zero.
    assert!(summary.pane_totals.iter().all(|(_, t)| t.cpu_pct.is_none()));
    let count_sum = summary
        .pane_totals
        .iter()
        .map(|(_, t)| t.count)
        .sum::<usize>();
    assert_eq!(count_sum, summary.owners.panes.count);
    let rss_sum = summary
        .pane_totals
        .iter()
        .filter_map(|(_, t)| t.rss_bytes)
        .sum::<u64>();
    assert_eq!(Some(rss_sum), summary.owners.panes.rss_bytes);

    insert(native.table.fs_mut(), 20);
    let (second, successful) = sample_with(
        &mut native,
        req(),
        sample_time + Duration::from_secs(2),
        22,
        &mut primed,
    );
    assert!(successful);
    let summary = second.summary.as_ref().expect("native summary");
    assert_eq!(summary.pane_totals.len(), 2);
    let cpu_sum = summary
        .pane_totals
        .iter()
        .filter_map(|(_, t)| t.cpu_pct)
        .sum::<f64>();
    let panes_cpu = summary.owners.panes.cpu_pct.expect("pane cpu");
    assert!((cpu_sum - panes_cpu).abs() < 1e-6);
    assert!((summary.pane_totals[0].1.cpu_pct.unwrap_or(0.0) - 10.0).abs() < 0.1);
    assert!((summary.pane_totals[1].1.cpu_pct.unwrap_or(0.0) - 5.0).abs() < 0.1);
}

#[test]
fn native_pane_totals_include_descendants_outside_the_display_union() {
    let mut fs = FakeProcFs::new();
    fs.insert(
        1000,
        summary_process(
            SummaryRow {
                pid: 1000,
                ppid: 1,
                state: 'S',
                threads: 1,
                flags: 0,
                rss_pages: 1,
            },
            10,
            250,
        ),
    );
    fs.insert(
        1001,
        summary_process(
            SummaryRow {
                pid: 1001,
                ppid: 1000,
                state: 'S',
                threads: 1,
                flags: 0,
                rss_pages: 2,
            },
            10,
            250,
        ),
    );
    for pid in 1..=99 {
        fs.insert(
            pid,
            summary_process(
                SummaryRow {
                    pid,
                    ppid: 9999,
                    state: 'S',
                    threads: 1,
                    flags: 0,
                    rss_pages: 100 + u64::from(pid),
                },
                10,
                250,
            ),
        );
    }
    let mut native = NativeBackend::with(fs, 64, None, Some(100), Some(4096));
    let panes = [(1000, 7)];
    let request = || ProcSampleRequest {
        rows: 1,
        self_pid: 9999,
        daemon_pid: None,
        pane_pids: &panes,
        primed: false,
    };
    let mut primed = false;
    let sample_time = Instant::now();
    let (first, successful) = sample_with(&mut native, request(), sample_time, 20, &mut primed);
    assert!(successful);
    assert_eq!(
        first.procs.len(),
        64,
        "the visible process list stays capped"
    );
    assert!(
        first
            .procs
            .iter()
            .all(|process| process.owner != crate::procs::ProcOwner::Pane(7))
    );
    let first_summary = first.summary.as_ref().expect("native summary");
    assert_eq!(first_summary.pane_totals[0].1.count, 2);
    assert_eq!(first_summary.pane_totals[0].1.rss_bytes, Some(3 * 4096));

    for pid in [1000, 1001] {
        native.table.fs_mut().insert(
            pid,
            summary_process(
                SummaryRow {
                    pid,
                    ppid: if pid == 1001 { 1000 } else { 1 },
                    state: 'S',
                    threads: 1,
                    flags: 0,
                    rss_pages: if pid == 1001 { 2 } else { 1 },
                },
                20,
                250,
            ),
        );
    }
    let (second, successful) = sample_with(
        &mut native,
        request(),
        sample_time + Duration::from_secs(2),
        22,
        &mut primed,
    );
    assert!(successful);
    let summary = second.summary.as_ref().expect("native summary");
    let hz = crate::procs_linux::clock_ticks_per_second().unwrap_or(100);
    let expected_cpu = 1_000.0 / hz as f64;
    assert!((summary.pane_totals[0].1.cpu_pct.unwrap_or(0.0) - expected_cpu).abs() < 0.1);
    assert_eq!(summary.pane_totals[0].1.rss_bytes, Some(3 * 4096));
}

#[test]
fn native_summary_carries_slice_scopes_from_the_injected_slice() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let scope = tmp.path().join("thegn.slice/thegn-gate-main-1-0.scope");
    std::fs::create_dir_all(&scope).expect("scope");
    std::fs::write(scope.join("cpu.stat"), "usage_usec 0\n").expect("cpu.stat");
    std::fs::write(scope.join("memory.current"), "4096\n").expect("memory.current");
    let mut fs = FakeProcFs::new();
    fs.insert(1, process(1, 0, 10, 250));
    let mut native = NativeBackend::with(fs, 8, None, Some(100), Some(4096)).with_scopes(
        super::super::slice_scopes::SliceScopes::at(tmp.path().join("thegn.slice")),
    );
    let mut primed = false;
    let (snapshot, _) = sample_with(
        &mut native,
        request(&[], 20),
        Instant::now(),
        10,
        &mut primed,
    );
    let scopes = &snapshot.summary.expect("summary").scopes;
    assert_eq!(scopes.len(), 1);
    assert_eq!(scopes[0].unit, "thegn-gate-main-1-0");
    assert_eq!(scopes[0].rss, Some(4096));

    // The default (fixture) backend never reads the host's cgroups.
    let mut fs = FakeProcFs::new();
    fs.insert(1, process(1, 0, 10, 250));
    let mut plain = NativeBackend::with(fs, 8, None, Some(100), Some(4096));
    let (snapshot, _) = sample_with(
        &mut plain,
        request(&[], 20),
        Instant::now(),
        10,
        &mut primed,
    );
    assert!(snapshot.summary.expect("summary").scopes.is_empty());
}

#[test]
fn corrupt_rss_page_count_never_overflows() {
    let mut fs = FakeProcFs::new();
    fs.insert(
        31,
        summary_process(
            SummaryRow {
                pid: 31,
                ppid: 1,
                state: 'S',
                threads: 1,
                flags: 0,
                rss_pages: i64::MAX as u64,
            },
            10,
            250,
        ),
    );
    let mut native = NativeBackend::with(fs, 8, None, Some(100), Some(4096));
    let mut primed = false;
    let (sample, successful) = sample_with(
        &mut native,
        request(&[], 20),
        Instant::now(),
        20,
        &mut primed,
    );
    assert!(successful);
    let row = sample
        .procs
        .iter()
        .find(|row| row.pid == 31)
        .expect("process row");
    // HUNT-metrics-4: an overflowing RSS is unknown, shown as 0 in the row.
    assert_eq!(row.rss_bytes, 0);
    let summary = sample.summary.as_ref().expect("native summary");
    assert_eq!(summary.owners.other.rss_bytes, None);
}
