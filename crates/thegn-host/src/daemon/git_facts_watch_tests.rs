use super::*;
use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

/// A directory laid out like a plain checkout: `.git/{HEAD,index,refs/heads}`.
fn plain_repo(root: &Path, name: &str) -> PathBuf {
    let wt = root.join(name);
    let git = wt.join(".git");
    std::fs::create_dir_all(git.join("refs/heads")).unwrap();
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(git.join("index"), "i0").unwrap();
    wt
}

/// A linked worktree of `main`: `.git` is a file pointing at
/// `<main>/.git/worktrees/<name>`, which holds its own HEAD and index.
fn linked_repo(main: &Path, root: &Path, name: &str) -> PathBuf {
    let wt = root.join(name);
    let gitdir = main.join(".git/worktrees").join(name);
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::create_dir_all(&gitdir).unwrap();
    std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feat\n").unwrap();
    std::fs::write(gitdir.join("index"), "i0").unwrap();
    std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
    wt
}

#[test]
fn git_dirs_resolve_from_files_for_plain_and_linked_checkouts_and_skip_the_rest() {
    let tmp = tempfile::tempdir().unwrap();
    let main = plain_repo(tmp.path(), "main");
    let linked = linked_repo(&main, tmp.path(), "feat");
    let plain = resolve_git_dirs(&main).unwrap();
    assert_eq!(plain.gitdir, main.join(".git"));
    assert_eq!(plain.common, main.join(".git"));
    let dirs = resolve_git_dirs(&linked).unwrap();
    assert_eq!(dirs.gitdir, main.join(".git/worktrees/feat"));
    assert_eq!(
        crate::git_watch::watch_canonical(&dirs.common),
        crate::git_watch::watch_canonical(&main.join(".git"))
    );
    // Not a checkout (a remote or suspended worktree's path does not exist
    // here), and a dangling pointer: skipped, never an error.
    assert_eq!(resolve_git_dirs(&tmp.path().join("nowhere")), None);
    let dangling = tmp.path().join("dangling");
    std::fs::create_dir_all(&dangling).unwrap();
    std::fs::write(dangling.join(".git"), "gitdir: /no/such/dir\n").unwrap();
    assert_eq!(resolve_git_dirs(&dangling), None);
    // A plain worktree watches its git dir and `refs/`; a linked one adds the
    // shared directory.
    assert_eq!(watch_targets(&plain).len(), 2);
    assert_eq!(watch_targets(&dirs).len(), 3);
}

#[test]
fn classification_pokes_on_state_and_index_and_ignores_churn_and_other_worktrees() {
    let tmp = tempfile::tempdir().unwrap();
    let main = plain_repo(tmp.path(), "main");
    let linked = linked_repo(&main, tmp.path(), "feat");
    let main_dirs = resolve_git_dirs(&main).unwrap().canonical();
    let feat_dirs = resolve_git_dirs(&linked).unwrap().canonical();
    let g = main_dirs.gitdir.clone();
    for (path, want) in [
        (g.join("HEAD"), Some(Change::State)),
        (g.join("refs/heads/main"), Some(Change::State)),
        (g.join("packed-refs"), Some(Change::State)),
        (g.join("MERGE_HEAD"), Some(Change::State)),
        (g.join("index"), Some(Change::Index)),
        (g.join("index.lock"), None),
        (g.join("refs/heads/main.lock"), None),
        (g.join("COMMIT_EDITMSG"), None),
        (g.join("objects/ab/cdef"), None),
        (tmp.path().join("elsewhere/HEAD"), None),
    ] {
        assert_eq!(classify(&path, &main_dirs), want, "{}", path.display());
    }
    // The linked worktree sees its OWN HEAD/index and the shared refs, not
    // another worktree's gitdir nor the main checkout's index.
    let own = g.join("worktrees/feat");
    assert_eq!(classify(&own.join("HEAD"), &feat_dirs), Some(Change::State));
    assert_eq!(
        classify(&own.join("index"), &feat_dirs),
        Some(Change::Index)
    );
    assert_eq!(
        classify(&g.join("refs/heads/feat"), &feat_dirs),
        Some(Change::State)
    );
    assert_eq!(classify(&g.join("worktrees/other/HEAD"), &feat_dirs), None);
    assert_eq!(classify(&g.join("index"), &feat_dirs), None);
}

#[test]
fn pending_pokes_settle_after_the_quiet_window_and_have_no_deadline_when_empty() {
    let t0 = Instant::now();
    let mut pending = Pending::default();
    assert!(pending.is_empty());
    assert_eq!(
        pending.next_deadline(),
        None,
        "nothing pending arms no timer"
    );
    pending.note("/a", t0, Some(Change::State));
    assert_eq!(pending.next_deadline(), Some(t0 + FS_DEBOUNCE));
    // More events push the deadline out, but never past the max wait.
    pending.note("/a", t0 + Duration::from_millis(150), Some(Change::State));
    assert_eq!(
        pending.next_deadline(),
        Some(t0 + Duration::from_millis(150) + FS_DEBOUNCE)
    );
    for ms in (300..2_000).step_by(150) {
        pending.note("/a", t0 + Duration::from_millis(ms), Some(Change::State));
    }
    assert_eq!(pending.next_deadline(), Some(t0 + FS_MAX_WAIT));
    assert!(pending.take_due(t0 + Duration::from_millis(100)).is_empty());
    assert_eq!(pending.take_due(t0 + FS_MAX_WAIT), vec!["/a".to_owned()]);
    assert!(pending.is_empty());
}

#[test]
fn output_only_entries_wait_for_the_pane_to_go_quiet_but_a_git_event_does_not() {
    let t0 = Instant::now();
    let mut pending = Pending::default();
    pending.note("/out", t0, None);
    assert_eq!(pending.next_deadline(), Some(t0 + OUTPUT_QUIET));
    // Continuous output is bounded: the poke comes by the max wait.
    for ms in (100..6_000).step_by(100) {
        pending.note("/out", t0 + Duration::from_millis(ms), None);
    }
    assert_eq!(pending.next_deadline(), Some(t0 + OUTPUT_MAX_WAIT));
    // A git-state event seen during the output switches to the short window.
    let mut pending = Pending::default();
    pending.note("/both", t0, None);
    pending.note("/both", t0 + Duration::from_millis(10), Some(Change::State));
    assert_eq!(
        pending.next_deadline(),
        Some(t0 + Duration::from_millis(10) + FS_DEBOUNCE)
    );
}

/// Collects the worktrees the watcher pokes.
fn collector() -> (OnChange, Arc<StdMutex<Vec<String>>>) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let sink = seen.clone();
    (
        Arc::new(move |path: &str| sink.lock().unwrap().push(path.to_owned())),
        seen,
    )
}

fn wait_for(seen: &Arc<StdMutex<Vec<String>>>, count: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = seen.lock().unwrap().clone();
        if now.len() >= count || Instant::now() > deadline {
            return now;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn set(paths: &[&PathBuf]) -> HashSet<String> {
    paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn no_interest_means_no_thread_and_no_watch() {
    let watch = GitFactsWatch::new();
    assert!(!watch.is_running());
    watch.reconcile(HashSet::new(), || unreachable!("no thread, no callback"));
    assert!(!watch.is_running());
}

#[test]
fn a_ref_or_head_change_pokes_exactly_the_affected_worktree_then_teardown_stops_it() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plain_repo(tmp.path(), "a");
    let b = plain_repo(tmp.path(), "b");
    let (on_change, seen) = collector();
    let watch = GitFactsWatch::new();
    watch.reconcile(set(&[&a, &b]), || on_change);
    assert!(watch.is_running());
    watch.wait_for_registration();
    // A quiet repo produces nothing after the watches are in place.
    std::thread::sleep(Duration::from_millis(500));
    assert!(seen.lock().unwrap().is_empty(), "no events, no pokes");

    // A commit in `a`: the branch ref moves and HEAD's reflog target changes.
    std::fs::write(a.join(".git/refs/heads/main"), "abc123\n").unwrap();
    let got = wait_for(&seen, 1);
    assert_eq!(
        got,
        vec![a.to_string_lossy().into_owned()],
        "only a was poked"
    );
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(seen.lock().unwrap().len(), 1, "one burst, one poke");

    // A checkout in `b` rewrites HEAD.
    std::fs::write(b.join(".git/HEAD"), "ref: refs/heads/other\n").unwrap();
    let got = wait_for(&seen, 2);
    assert_eq!(got.last().unwrap(), &b.to_string_lossy().into_owned());
    assert_eq!(got.len(), 2);

    // Dropping interest in `b` unwatches it; the last unsubscribe stops the thread.
    watch.reconcile(set(&[&a]), || unreachable!("already running"));
    watch.wait_for_registration();
    std::fs::write(b.join(".git/HEAD"), "ref: refs/heads/third\n").unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(seen.lock().unwrap().len(), 2, "b is no longer watched");
    watch.reconcile(HashSet::new(), || unreachable!("already running"));
    assert!(!watch.is_running());
    let deadline = Instant::now() + Duration::from_secs(5);
    while watch.thread_alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!watch.thread_alive(), "the watcher thread exited");
    std::fs::write(a.join(".git/refs/heads/main"), "def456\n").unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "no watcher outlives its last subscriber"
    );
}

#[test]
fn an_index_only_event_right_after_a_poke_is_ignored_so_a_read_cannot_feed_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plain_repo(tmp.path(), "a");
    let (on_change, seen) = collector();
    let watch = GitFactsWatch::new();
    watch.reconcile(set(&[&a]), || on_change);
    watch.wait_for_registration();
    // An external `git add`: index only. Not guarded yet, so it pokes.
    std::fs::write(a.join(".git/index"), "i1").unwrap();
    assert_eq!(wait_for(&seen, 1).len(), 1);
    // The poke's own read refreshes the stat cache: the index is rewritten
    // inside the guard window, and must not poke again.
    std::fs::write(a.join(".git/index"), "i2").unwrap();
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(seen.lock().unwrap().len(), 1, "no feedback loop");
    watch.reconcile(HashSet::new(), || unreachable!("already running"));
}

#[test]
fn output_going_quiet_pokes_the_worktree_without_any_file_event() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plain_repo(tmp.path(), "a");
    let key = a.to_string_lossy().into_owned();
    let (on_change, seen) = collector();
    let watch = GitFactsWatch::new();
    watch.reconcile(set(&[&a]), || on_change);
    watch.wait_for_registration();
    // Output from a session in this worktree, through the real gate.
    super::super::views::note_output(Some(&key), None);
    super::super::views::note_output(Some(&key), None);
    assert!(
        seen.lock().unwrap().is_empty(),
        "not before the pane is quiet"
    );
    let got = wait_for(&seen, 1);
    assert_eq!(got, vec![key]);
    watch.reconcile(HashSet::new(), || unreachable!("already running"));
}
