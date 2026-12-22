use super::{ProcTable, is_process_gone};
use crate::procs_fs::{FakeProcFs, FakeProcess};
use std::time::Duration;

fn process(pid: u32, starttime: u64, utime: u64) -> FakeProcess {
    let stat =
        format!("{pid} (p{pid}) S 1 1 1 0 0 0 0 0 0 0 {utime} 0 0 0 0 0 1 0 {starttime} 1 1");
    FakeProcess {
        stat: stat.into_bytes(),
        uid: pid + 1000,
        cmdline: format!("p{pid}\0--test\0").into_bytes(),
        cgroup: b"0::/user.slice/test.scope\n".to_vec(),
    }
}

fn table_with(count: u32, kept_max: usize) -> ProcTable<FakeProcFs> {
    let mut fs = FakeProcFs::new();
    for pid in 1..=count {
        fs.insert(pid, process(pid, 10, 3));
    }
    ProcTable::with_kept_max(fs, kept_max)
}

#[test]
fn steady_pass_under_budget_and_does_not_grow_entry_table() {
    let mut table = table_with(722, 4096);
    let visible = (1..=40).collect::<Vec<_>>();
    table.pass(Duration::from_secs(1), &visible).unwrap();
    let len = table.entries().len();
    let capacity = table.entries.capacity();
    table.fs_mut().reset_ops();

    table.pass(Duration::from_secs(2), &visible).unwrap();

    assert_eq!(table.entries().len(), len);
    assert_eq!(table.entries.capacity(), capacity);
    assert!(table.fs().ops().total() <= 1000);
    assert_eq!(table.fs().ops().lists, 1);
    assert_eq!(table.fs().ops().reads, 722);
}

#[test]
fn pid_reuse_changes_identity_without_cpu_delta() {
    let mut table = table_with(1, 8);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    table.fs_mut().insert(1, process(1, 99, 0));
    table.fs_mut().reset_ops();
    table
        .fs_mut()
        .fail_next_read(1, std::io::ErrorKind::NotFound);

    table.pass(Duration::from_secs(2), &[1]).unwrap();

    assert_eq!(table.entries()[0].id.start_ticks, 99);
    assert!(table.entries()[0].cpu_delta.is_none());
    assert!(!table.entries()[0].ghost);
    assert!(table.entries()[0].has_kept_fd());
    assert_eq!(table.fs().ops().opens, 1);
    assert_eq!(table.fs().ops().closes, 1);
}

#[test]
fn same_identity_cpu_counters_use_saturating_deltas_over_elapsed_time() {
    let mut table = table_with(1, 8);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    table.fs_mut().insert(1, process(1, 10, 8));
    table.pass(Duration::from_secs(3), &[1]).unwrap();
    assert_eq!(table.entries()[0].cpu_delta.unwrap().ticks, 5);

    table.fs_mut().insert(1, process(1, 10, 2));
    table.pass(Duration::from_secs(4), &[1]).unwrap();

    let delta = table.entries()[0].cpu_delta.unwrap();
    assert_eq!(delta.ticks, 0);
    assert_eq!(delta.elapsed, Duration::from_secs(1));
}

#[test]
fn exited_stat_read_is_pruned_and_closes_handle() {
    let mut table = table_with(1, 8);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    table.fs_mut().exit_on_next_read(1);

    table.pass(Duration::from_secs(2), &[1]).unwrap();

    assert!(table.entries().is_empty());
    assert_eq!(table.fs().ops().closes, 1);
}

#[test]
fn gone_read_error_prunes_and_later_pids_still_refresh() {
    let mut table = table_with(2, 8);
    table.pass(Duration::from_secs(1), &[]).unwrap();
    table.fs_mut().reset_ops();
    table.fs_mut().gone_on_next_read(1);

    table.pass(Duration::from_secs(2), &[]).unwrap();

    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].id.pid, 2);
    // The fd budget (8) easily covers the surviving pid, so it keeps its handle; only the gone pid closed.
    assert!(table.entries()[0].has_kept_fd());
    assert_eq!(table.entries()[0].last_seen, Duration::from_secs(2));
    assert_eq!(table.fs().ops().closes, 1);
}

#[test]
fn removed_process_is_pruned_on_the_next_pass() {
    let mut table = table_with(2, 8);
    table.pass(Duration::from_secs(1), &[]).unwrap();
    assert_eq!(table.entries().len(), 2);

    table.fs_mut().remove(1);
    table.pass(Duration::from_secs(2), &[]).unwrap();

    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].id.pid, 2);
    assert_eq!(table.kept_count(), 1);
}

#[test]
fn linux_esrch_is_classified_as_a_gone_process() {
    let error = std::io::Error::from_raw_os_error(libc::ESRCH);

    assert!(is_process_gone(&error));
}

#[test]
fn small_file_race_skips_pid_and_continues_to_later_pids() {
    let mut table = ProcTable::with_kept_max(FakeProcFs::new(), 8);
    table.fs_mut().insert(1, process(1, 10, 3));
    table.fs_mut().insert(2, process(2, 10, 3));
    table
        .fs_mut()
        .fail_next_small_read(1, "cmdline", std::io::ErrorKind::NotFound);

    table.pass(Duration::from_secs(1), &[]).unwrap();

    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].id.pid, 2);
    assert_eq!(table.entries()[0].last_seen, Duration::from_secs(1));
}

#[test]
fn failed_open_on_first_pass_does_not_advance_past_uninserted_pid() {
    let mut fs = FakeProcFs::new();
    for pid in [1, 2, 3] {
        fs.insert(pid, process(pid, 10, 3));
    }
    fs.fail_next_open(2, std::io::ErrorKind::PermissionDenied);
    let mut table = ProcTable::with_kept_max(fs, 8);

    table.pass(Duration::from_secs(1), &[]).unwrap();

    assert_eq!(
        table
            .entries()
            .iter()
            .map(|entry| entry.id.pid)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
}

#[test]
fn failed_new_pid_does_not_shift_cached_rows_during_merge_join() {
    let mut fs = FakeProcFs::new();
    for pid in [5, 10] {
        fs.insert(pid, process(pid, 10, 3));
    }
    let mut table = ProcTable::with_kept_max(fs, 8);
    table.pass(Duration::from_secs(1), &[]).unwrap();

    table.fs_mut().insert(3, process(3, 10, 3));
    table.fs_mut().set_list_order(vec![3, 5, 10]);
    table
        .fs_mut()
        .fail_next_open(3, std::io::ErrorKind::PermissionDenied);

    table.pass(Duration::from_secs(2), &[]).unwrap();

    assert_eq!(
        table
            .entries()
            .iter()
            .map(|entry| entry.id.pid)
            .collect::<Vec<_>>(),
        vec![5, 10]
    );
    assert!(
        table
            .entries()
            .iter()
            .all(|entry| entry.last_seen == Duration::from_secs(2))
    );
}

#[test]
fn permission_denied_small_files_degrade_metadata_fields() {
    let mut fs = FakeProcFs::new();
    fs.insert(1, process(1, 10, 3));
    fs.fail_next_small_read(1, "cmdline", std::io::ErrorKind::PermissionDenied);
    fs.fail_next_small_read(1, "cgroup", std::io::ErrorKind::PermissionDenied);
    let mut table = ProcTable::with_kept_max(fs, 8);

    table.pass(Duration::from_secs(1), &[]).unwrap();

    assert!(table.entries()[0].cmdline.is_empty());
    assert!(table.entries()[0].cgroup.is_none());
}

#[test]
fn over_budget_falls_back_and_closes_least_recently_visible_entry() {
    let mut table = table_with(8, 8);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    table.fs_mut().insert(9, process(9, 10, 3));
    table.fs_mut().reset_ops();

    table.pass(Duration::from_secs(2), &[9]).unwrap();

    let victim = table
        .entries()
        .iter()
        .find(|entry| entry.id.pid == 2)
        .unwrap();
    let fallback = table
        .entries()
        .iter()
        .find(|entry| entry.id.pid == 9)
        .unwrap();
    assert!(!victim.has_kept_fd());
    assert!(fallback.has_kept_fd());
    assert_eq!(table.fs().ops().opens, 1);
    assert_eq!(table.fs().ops().closes, 1);
}

#[test]
fn over_budget_nonvisible_pid_falls_back_without_eviction() {
    let mut table = table_with(8, 8);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    table.fs_mut().insert(9, process(9, 10, 3));
    table.fs_mut().reset_ops();

    table.pass(Duration::from_secs(2), &[]).unwrap();

    let victim = table
        .entries()
        .iter()
        .find(|entry| entry.id.pid == 2)
        .unwrap();
    let incoming = table
        .entries()
        .iter()
        .find(|entry| entry.id.pid == 9)
        .unwrap();
    assert!(victim.has_kept_fd());
    assert!(!incoming.has_kept_fd());
    assert_eq!(table.fs().ops().closes, 1);
}

#[test]
fn reset_releases_every_kept_descriptor() {
    let mut table = table_with(8, 8);
    table.pass(Duration::from_secs(1), &[]).unwrap();

    table.reset();

    assert!(table.entries().is_empty());
    assert_eq!(table.fs().ops().opens, table.fs().ops().closes);
}

#[test]
fn unsorted_directory_listing_is_sorted_before_merge_join() {
    let mut fs = FakeProcFs::new();
    for pid in [1, 2, 3] {
        fs.insert(pid, process(pid, 10, 3));
    }
    fs.set_list_order(vec![3, 1, 2]);
    let mut table = ProcTable::with_kept_max(fs, 8);

    table.pass(Duration::from_secs(1), &[]).unwrap();

    assert_eq!(
        table
            .entries()
            .iter()
            .map(|entry| entry.id.pid)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
}

#[test]
fn sorted_directory_listing_with_duplicates_is_deduplicated() {
    let mut fs = FakeProcFs::new();
    for pid in [1, 2] {
        fs.insert(pid, process(pid, 10, 3));
    }
    fs.set_list_order(vec![1, 1, 2]);
    let mut table = ProcTable::with_kept_max(fs, 8);

    table.pass(Duration::from_secs(1), &[]).unwrap();

    assert_eq!(table.entries().len(), 2);
    assert_eq!(table.entries()[0].id.pid, 1);
    assert_eq!(table.entries()[1].id.pid, 2);
}

#[test]
fn missing_cgroup_file_keeps_process_with_no_cgroup() {
    // A kernel without CONFIG_CGROUPS has no /proc/<pid>/cgroup: the read is NotFound
    // while stat and cmdline succeed, so the process must still be listed.
    let mut fs = FakeProcFs::new();
    fs.insert(1, process(1, 10, 3));
    fs.insert(2, process(2, 10, 3));
    fs.fail_next_small_read(1, "cgroup", std::io::ErrorKind::NotFound);
    let mut table = ProcTable::with_kept_max(fs, 8);

    table.pass(Duration::from_secs(1), &[]).unwrap();

    assert_eq!(table.entries().len(), 2);
    assert_eq!(table.entries()[0].id.pid, 1);
    assert!(table.entries()[0].cgroup.is_none());
    assert_eq!(table.entries()[0].cmdline, b"p1\0--test\0");
    assert!(table.entries()[1].cgroup.is_some());
}

#[test]
fn missing_cgroup_file_on_identity_change_does_not_ghost_the_row() {
    let mut table = table_with(1, 8);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    table.fs_mut().insert(1, process(1, 99, 0));
    table
        .fs_mut()
        .fail_next_small_read(1, "cgroup", std::io::ErrorKind::NotFound);

    table.pass(Duration::from_secs(2), &[1]).unwrap();

    assert_eq!(table.entries().len(), 1);
    let entry = &table.entries()[0];
    assert_eq!(entry.id.start_ticks, 99);
    assert!(!entry.ghost);
    assert!(entry.cgroup.is_none());
    assert_eq!(entry.last_seen, Duration::from_secs(2));
}

#[test]
fn transient_kept_fd_read_error_clears_previous_cpu_delta() {
    let mut table = table_with(1, 8);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    table.fs_mut().insert(1, process(1, 10, 8));
    table.pass(Duration::from_secs(2), &[1]).unwrap();
    assert!(table.entries()[0].cpu_delta.is_some());
    assert!(table.entries()[0].has_kept_fd());

    table
        .fs_mut()
        .fail_next_read(1, std::io::ErrorKind::Interrupted);
    table.pass(Duration::from_secs(3), &[1]).unwrap();

    assert_eq!(table.entries().len(), 1);
    assert!(table.entries()[0].cpu_delta.is_none());
    // The last successful sample time is kept so the next delta covers the whole gap.
    assert_eq!(table.entries()[0].last_seen, Duration::from_secs(2));
}

#[test]
fn transient_fresh_open_error_clears_previous_cpu_delta() {
    // kept_max = 0: every pass reopens the stat file.
    let mut table = table_with(1, 0);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    table.fs_mut().insert(1, process(1, 10, 8));
    table.pass(Duration::from_secs(2), &[1]).unwrap();
    assert!(table.entries()[0].cpu_delta.is_some());
    assert!(!table.entries()[0].has_kept_fd());

    table
        .fs_mut()
        .fail_next_open(1, std::io::ErrorKind::WouldBlock);
    table.pass(Duration::from_secs(3), &[1]).unwrap();

    assert_eq!(table.entries().len(), 1);
    assert!(table.entries()[0].cpu_delta.is_none());
}

#[test]
fn debug_output_redacts_command_lines() {
    let mut fs = FakeProcFs::new();
    let mut secret = process(1, 10, 3);
    secret.cmdline = b"curl\0-H\0Authorization: Bearer s3cr3t-token\0".to_vec();
    fs.insert(1, secret);
    let mut table = ProcTable::with_kept_max(fs, 8);
    table.pass(Duration::from_secs(1), &[1]).unwrap();
    assert!(!table.entries()[0].cmdline.is_empty());

    let entry = format!("{:?}", table.entries()[0]);
    let rows = format!("{:?}", table.entries());

    for rendered in [&entry, &rows] {
        assert!(!rendered.contains("s3cr3t"), "{rendered}");
        // Byte-array form of the derived `Debug` (`[99, 117, 114, 108, ...]`).
        assert!(!rendered.contains("99, 117, 114, 108"), "{rendered}");
    }
    assert!(entry.contains("cmdline_len: 43"), "{entry}");
}

#[test]
fn real_small_reads_use_the_held_root_not_its_path() {
    use super::RealProcFs;
    use crate::procs_fs::ProcFs;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proc");
    std::fs::create_dir_all(root.join("7")).unwrap();
    std::fs::write(root.join("7/cmdline"), b"original\0").unwrap();
    let mut fs = RealProcFs::at(&root).unwrap();

    // Replace the tree at the same path after it was opened.
    std::fs::rename(&root, dir.path().join("moved")).unwrap();
    std::fs::create_dir_all(root.join("7")).unwrap();
    std::fs::write(root.join("7/cmdline"), b"swapped\0").unwrap();

    let mut buf = [0u8; 64];
    let count = fs.read_small(7, "cmdline", &mut buf).unwrap();
    assert_eq!(&buf[..count], b"original\0");
}

#[test]
fn real_small_reads_do_not_follow_a_symlinked_file() {
    use super::RealProcFs;
    use crate::procs_fs::ProcFs;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proc");
    std::fs::create_dir_all(root.join("7")).unwrap();
    let outside = dir.path().join("outside");
    std::fs::write(&outside, b"outside\0").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("7/cmdline")).unwrap();
    let mut fs = RealProcFs::at(&root).unwrap();

    let mut buf = [0u8; 64];
    let error = fs.read_small(7, "cmdline", &mut buf).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
}

#[test]
fn real_reads_do_not_follow_a_symlinked_pid_directory() {
    use super::RealProcFs;
    use crate::procs_fs::ProcFs;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proc");
    std::fs::create_dir_all(&root).unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("cmdline"), b"outside\0").unwrap();
    std::fs::write(
        outside.join("stat"),
        b"7 (p7) S 1 1 1 0 0 0 0 0 0 0 3 0 0 0 0 0 1 0 10 1 1",
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, root.join("7")).unwrap();
    let mut fs = RealProcFs::at(&root).unwrap();

    let mut buf = [0u8; 64];
    let error = fs.read_small(7, "cmdline", &mut buf).unwrap_err();
    assert!(matches!(
        error.raw_os_error(),
        Some(libc::ELOOP) | Some(libc::ENOTDIR)
    ));
    let error = fs.open_stat(7).unwrap_err();
    assert!(matches!(
        error.raw_os_error(),
        Some(libc::ELOOP) | Some(libc::ENOTDIR)
    ));
}

#[test]
fn real_small_reads_reject_parent_traversal() {
    use super::RealProcFs;
    use crate::procs_fs::ProcFs;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proc");
    std::fs::create_dir_all(root.join("7")).unwrap();
    std::fs::create_dir_all(root.join("8")).unwrap();
    std::fs::write(root.join("8/cmdline"), b"outside\0").unwrap();
    let mut fs = RealProcFs::at(&root).unwrap();

    let mut buf = [0u8; 64];
    let error = fs.read_small(7, "../8/cmdline", &mut buf).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn cgroup_file_longer_than_the_read_cap_never_reports_a_truncated_path() {
    // Hybrid hierarchies print the unified `0::` line last. When the file
    // outgrows the small-file cap, that line is cut mid-path; the reader must
    // drop it instead of reporting the prefix as the process's cgroup.
    let deep = format!("/machine.slice/{}", "nested.slice/".repeat(20));
    let deeper = format!("/machine.slice/{}", "nested.slice/".repeat(80));
    let mut cgroup = String::new();
    for id in (2..=12).rev() {
        cgroup.push_str(&format!("{id}:controller{id}:{deep}leaf.scope\n"));
    }
    cgroup.push_str("1:name=systemd:/user.slice/session-1.scope\n");
    cgroup.push_str(&format!("0::{deeper}unified.scope\n"));
    assert!(cgroup.len() > super::SMALL_FILE_CAP);
    let unified_start = cgroup.find("0::").unwrap();
    assert!(unified_start < super::SMALL_FILE_CAP);

    let mut fs = FakeProcFs::new();
    let mut proc1 = process(1, 10, 3);
    proc1.cgroup = cgroup.into_bytes();
    fs.insert(1, proc1);
    let mut table = ProcTable::with_kept_max(fs, 8);

    table.pass(Duration::from_secs(1), &[]).unwrap();

    assert_eq!(
        table.entries()[0].cgroup.as_deref(),
        Some(&b"/user.slice/session-1.scope"[..])
    );
}
