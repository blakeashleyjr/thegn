//! Tests for the in-container mount verification. Every function under test is
//! pure — `host_exists` and `have` are injected — so the whole matrix runs from
//! one machine, and the Linux arms are exercised on a Mac and vice versa.

use super::*;
use crate::config::FileAccess;
use crate::placement::Placement;
use crate::sandbox::{Backend, Mount, SandboxSpec};
use std::path::PathBuf;

#[test]
fn local_mount_attestation_fails_closed_when_identity_unavailable() {
    let root = tempfile::tempdir().expect("create fixture directory");
    let missing = root.path().join("missing");
    let missing_text = missing.to_string_lossy().into_owned();
    let mut s = spec(Backend::Docker);
    s.mounts = vec![Mount {
        host: missing_text.clone(),
        dest: "/mnt/source".into(),
        ro: false,
        cache: false,
    }];
    assert_eq!(admitted_identities(&s), Err(missing_text));
}

#[cfg(unix)]
#[test]
fn local_writable_symlink_mount_is_refused_at_admission() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().expect("create fixture directory");
    let target = root.path().join("target");
    let source = root.path().join("source");
    std::fs::create_dir(&target).expect("create target directory");
    symlink(&target, &source).expect("create source symlink");

    let source_text = source.to_string_lossy().into_owned();
    let mut s = spec(Backend::Docker);
    s.mounts = vec![Mount {
        host: source_text.clone(),
        dest: "/mnt/source".into(),
        ro: false,
        cache: false,
    }];

    assert_eq!(admitted_identities(&s), Err(source_text));
}

#[cfg(unix)]
#[test]
fn post_create_mount_attestation_detects_source_swap_after_admission() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().expect("create fixture directory");
    let root = root.path();
    let source = root.join("source");
    let protected = root.join("protected");
    std::fs::create_dir(&source).expect("create admitted directory");
    std::fs::create_dir(&protected).expect("create replacement directory");
    let source_text = source.to_string_lossy().into_owned();
    let admitted = vec![(
        source_text.clone(),
        mount_identity(&source).expect("read admitted identity"),
    )];

    std::fs::remove_dir(&source).expect("remove admitted directory");
    symlink(&protected, &source).expect("replace source with symlink");

    let verdict = post_create_verdict(
        true,
        true,
        identity_drift(&admitted, &|path| {
            mount_identity(std::path::Path::new(path))
        }),
    );
    assert!(matches!(verdict, PostCreate::Drift { .. }));
}

/// A spec with a worktree at `/wt/feat` and its repo's git-common dir bound —
/// the same shape `sandbox_tests::spec` uses, kept local because that fixture is
/// private to its own test module.
fn spec(backend: Backend) -> SandboxSpec {
    SandboxSpec {
        backend,
        image: Some("img:latest".into()),
        worktree: PathBuf::from("/wt/feat"),
        mounts: vec![
            Mount {
                host: "/wt/feat".into(),
                dest: "/wt/feat".into(),
                ro: false,
                cache: false,
            },
            Mount {
                host: "/repo/.git".into(),
                dest: "/repo/.git".into(),
                ro: false,
                cache: false,
            },
        ],
        name: "thegn-repo-feat".into(),
        ..SandboxSpec::default()
    }
}

/// `host_exists` for a fixed set of paths.
fn has(paths: &'static [&'static str]) -> impl Fn(&str) -> bool {
    move |p: &str| paths.contains(&p)
}

#[test]
fn no_worktree_mount_yields_no_sentinel() {
    // `file_access = none` mounts nothing, so asserting anything about the
    // container would be exactly the false positive this must not produce.
    let mut s = spec(Backend::Podman);
    s.file_access = FileAccess::None;
    assert!(mount_sentinels(&s, &has(&["/wt/feat/.git"])).is_empty());
}

#[test]
fn unprovable_host_yields_todays_exact_probe() {
    // The no-regression lock. When the host has none of the sentinels we cannot
    // prove a failure, so the probe body must be the literal `true` it was
    // before this module existed.
    let s = spec(Backend::Podman);
    let sentinels = mount_sentinels(&s, &|_| false);
    assert!(sentinels.is_empty());
    assert_eq!(preflight_probe_body(&sentinels), "true");
}

#[test]
fn dot_git_is_the_sentinel_for_both_worktree_shapes() {
    // A linked worktree's `.git` is a FILE (holding the absolute `gitdir:`
    // pointer); the main checkout's is a DIRECTORY. `-e` covers both, which is
    // why it is the sentinel — it is the one thing every worktree has.
    let s = spec(Backend::Podman);
    let got = mount_sentinels(&s, &has(&["/wt/feat/.git"]));
    assert_eq!(got, vec!["/wt/feat/.git".to_string()]);
}

#[test]
fn git_common_head_is_added_when_the_host_has_it() {
    // The git-common dir is a separate bind and can live on a different volume,
    // so it can fail independently of the worktree.
    let s = spec(Backend::Podman);
    let got = mount_sentinels(&s, &has(&["/wt/feat/.git", "/repo/.git/HEAD"]));
    assert_eq!(got, vec!["/wt/feat/.git", "/repo/.git/HEAD"]);
}

#[test]
fn toolchain_and_cache_mounts_are_never_sentinels() {
    // $HOME and /nix have no HEAD, so `host_exists` filters them out for free —
    // which matters because podman machine does NOT share /nix, and asserting it
    // would fail the backend for every Nix-on-Mac user.
    let mut s = spec(Backend::Podman);
    s.mounts.push(Mount {
        host: "/nix".into(),
        dest: "/nix".into(),
        ro: true,
        cache: false,
    });
    s.mounts.push(Mount {
        host: "/home/me".into(),
        dest: "/home/me".into(),
        ro: true,
        cache: false,
    });
    let got = mount_sentinels(&s, &has(&["/wt/feat/.git"]));
    assert_eq!(got, vec!["/wt/feat/.git".to_string()]);
}

#[test]
fn sentinel_uses_the_container_dest_not_the_host_path() {
    // A user `[sandbox] mounts` entry can remap the two; the probe runs INSIDE
    // the container, so it must assert the destination.
    let mut s = spec(Backend::Podman);
    s.mounts[1] = Mount {
        host: "/host/repo/.git".into(),
        dest: "/guest/repo/.git".into(),
        ro: false,
        cache: false,
    };
    let got = mount_sentinels(&s, &has(&["/wt/feat/.git", "/host/repo/.git/HEAD"]));
    assert_eq!(got, vec!["/wt/feat/.git", "/guest/repo/.git/HEAD"]);
}

#[test]
fn a_non_local_placement_asserts_nothing() {
    // The files live on a machine whose filesystem we never inspected. Do not
    // invent facts about it.
    let mut s = spec(Backend::Podman);
    s.placement = Placement::Ssh(crate::placement::SshPlacement::plain(
        "box".into(),
        22,
        false,
        crate::placement::TransportKind::Ssh,
    ));
    assert!(mount_sentinels(&s, &|_| true).is_empty());
}

#[test]
fn a_compose_service_keeps_mount_sentinels() {
    let mut s = spec(Backend::Docker);
    s.compose = Some(
        crate::sandbox_compose::ComposeSpec {
            files: vec!["docker-compose.yml".into()],
            service: Some("dev".into()),
            run_services: Vec::new(),
        }
        .encode(),
    );
    assert_eq!(
        mount_sentinels(&s, &has(&["/wt/feat/.git"])),
        vec!["/wt/feat/.git".to_string()]
    );

    // A compose spec with no service DOES enter the probed container, so it is
    // checked like any other — the gate is the service, not compose itself.
    s.compose = Some("docker-compose.yml".to_string());
    assert_eq!(
        mount_sentinels(&s, &has(&["/wt/feat/.git"])),
        vec!["/wt/feat/.git".to_string()]
    );
}

#[test]
fn probe_body_quotes_paths_and_marks_the_missing_one() {
    let body = preflight_probe_body(&["/a b/.git".to_string()]);
    // A path with a space must survive as one word.
    assert!(body.contains("'/a b/.git'"), "{body}");
    assert!(body.contains(MOUNT_MISSING_MARKER), "{body}");
    // Non-zero exit drives the existing `success() == false` control flow.
    assert!(body.contains("exit 97"), "{body}");
}

#[test]
fn parse_missing_sentinel_survives_login_shell_noise() {
    let noisy = format!(
        "/etc/profile: line 3: warning\nsome other chatter\n{MOUNT_MISSING_MARKER}/wt/feat/.git\n"
    );
    assert_eq!(parse_missing_sentinel(&noisy), Some("/wt/feat/.git"));
    // Unrelated stderr must not be read as a mount failure — that would turn a
    // genuine runtime error into a misleading "widen your VM share".
    assert_eq!(parse_missing_sentinel(""), None);
    assert_eq!(parse_missing_sentinel("crun: exec failed: ENOENT"), None);
    assert_eq!(
        parse_missing_sentinel(&format!("{MOUNT_MISSING_MARKER}   ")),
        None
    );
}

#[test]
fn share_root_takes_the_first_component() {
    assert_eq!(share_root("/Volumes/ext/code/x"), Some("/Volumes"));
    assert_eq!(share_root("/Users/me/code"), Some("/Users"));
    assert_eq!(share_root("/opt"), Some("/opt"));
    assert_eq!(share_root("/"), None);
    assert_eq!(share_root("relative/path"), None);
}

fn probe<'a>(os: HostOs, backend: Backend, worktree: &'a str, missing: &'a str) -> MountProbe<'a> {
    MountProbe {
        backend,
        os,
        file_access: FileAccess::WorktreePlusCaches,
        worktree,
        missing,
    }
}

fn reattest_source() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    (root, source)
}

fn reattest_mount_spec(source: PathBuf) -> SandboxSpec {
    let mut s = spec(Backend::Podman);
    let source = source.to_string_lossy().into_owned();
    s.mounts = vec![Mount {
        host: source.clone(),
        dest: source,
        ro: false,
        cache: false,
    }];
    s
}

#[test]
#[cfg(unix)]
fn reattest_identity_unchanged_is_ready() {
    let (_root, source) = reattest_source();
    let s = reattest_mount_spec(source);
    let admitted = admitted_identities(&s).expect("Unix source identity is available");
    assert_eq!(admitted.len(), 1);
    assert_eq!(
        identity_drift(&admitted, &|p| mount_identity(std::path::Path::new(p))),
        None
    );
    assert_eq!(post_create_verdict(true, true, None), PostCreate::Ready);
}

#[cfg(unix)]
#[test]
fn reattest_dir_swapped_for_symlink_is_drift() {
    let (root, source) = reattest_source();
    let (_target_root, target) = reattest_source();
    let s = reattest_mount_spec(source.clone());
    let admitted = admitted_identities(&s).expect("Unix source identity is available");
    let held = root.path().join("source-held");
    std::fs::rename(&source, &held).unwrap();
    std::os::unix::fs::symlink(&target, &source).unwrap();

    let drift = identity_drift(&admitted, &|p| mount_identity(std::path::Path::new(p)));
    let source_path = source.to_string_lossy().into_owned();
    assert!(
        drift
            .as_ref()
            .is_some_and(|(path, why)| path == &source_path && why.contains(&source_path))
    );
    assert!(matches!(
        post_create_verdict(true, true, drift),
        PostCreate::Drift { .. }
    ));
}

#[test]
#[cfg(unix)]
fn reattest_does_not_detect_source_replaced_and_restored_between_observations() {
    let (root, source) = reattest_source();
    let (_target_root, target) = reattest_source();
    let s = reattest_mount_spec(source.clone());
    let admitted = admitted_identities(&s).expect("Unix source identity is available");
    let held = root.path().join("source-held");

    // Model a backend pathname lookup while the source names a replacement.
    // This unit test does not launch a backend or verify its effective mount.
    std::fs::rename(&source, &held).unwrap();
    std::os::unix::fs::symlink(&target, &source).unwrap();
    let replacement_observed = mount_identity(&source).expect("replacement has an identity");
    assert_eq!(replacement_observed.kind, MountKind::Symlink);
    assert_ne!(replacement_observed, admitted[0].1);

    // Restore the admitted directory before the post-create pathname check.
    std::fs::remove_file(&source).unwrap();
    std::fs::rename(&held, &source).unwrap();

    assert_eq!(
        identity_drift(&admitted, &|p| mount_identity(std::path::Path::new(p))),
        None,
        "pathname re-attestation cannot prove which inode the backend consumed"
    );
    assert_eq!(post_create_verdict(true, true, None), PostCreate::Ready);
}

#[cfg(unix)]
#[test]
fn reattest_replaced_dir_is_drift() {
    let (root, source) = reattest_source();
    let s = reattest_mount_spec(source.clone());
    let admitted = admitted_identities(&s).expect("Unix source identity is available");
    let held = root.path().join("source-held");
    std::fs::rename(&source, &held).unwrap();
    std::fs::create_dir(&source).unwrap();

    assert!(identity_drift(&admitted, &|p| mount_identity(std::path::Path::new(p))).is_some());
}

#[test]
#[cfg(unix)]
fn reattest_missing_source_is_drift() {
    let (_root, source) = reattest_source();
    let s = reattest_mount_spec(source.clone());
    let admitted = admitted_identities(&s).expect("Unix source identity is available");
    std::fs::remove_dir(&source).unwrap();

    assert!(identity_drift(&admitted, &|p| mount_identity(std::path::Path::new(p))).is_some());
}

#[test]
fn reattest_inspect_mismatch_is_drift_and_not_running_falls_through() {
    assert!(matches!(
        post_create_verdict(true, false, None),
        PostCreate::Drift { .. }
    ));
    assert_eq!(
        post_create_verdict(false, false, None),
        PostCreate::NotRunning
    );
    assert_eq!(
        post_create_verdict(false, true, None),
        PostCreate::NotRunning
    );
}

#[test]
#[cfg(unix)]
fn reattest_ro_and_cache_mounts_are_not_tracked() {
    let root = tempfile::tempdir().unwrap();
    let writable = root.path().join("rw");
    let read_only = root.path().join("ro");
    let cache = root.path().join("cache");
    let writable = writable.to_string_lossy().into_owned();
    let read_only = read_only.to_string_lossy().into_owned();
    let cache = cache.to_string_lossy().into_owned();
    #[cfg(unix)]
    let writable_path = writable.clone();
    for path in [&writable, &read_only, &cache] {
        std::fs::create_dir(std::path::Path::new(path)).unwrap();
    }
    let mut s = spec(Backend::Podman);
    s.mounts = vec![
        Mount {
            host: writable.clone(),
            dest: writable,
            ro: false,
            cache: false,
        },
        Mount {
            host: read_only.clone(),
            dest: read_only,
            ro: true,
            cache: false,
        },
        Mount {
            host: cache.clone(),
            dest: cache,
            ro: false,
            cache: true,
        },
    ];
    let admitted = admitted_identities(&s).expect("Unix source identity is available");
    assert_eq!(
        admitted
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        vec![writable_path.as_str()]
    );

    s.placement = Placement::Ssh(crate::placement::SshPlacement::plain(
        "box".into(),
        22,
        false,
        crate::placement::TransportKind::Ssh,
    ));
    assert!(admitted_identities(&s).unwrap().is_empty());
}

#[test]
fn remedy_is_runtime_and_os_specific() {
    let no_colima = |_: &str| false;
    let colima = |b: &str| b == "colima";

    // podman: name the recreate, and that `machine set` cannot do it.
    let m = mount_failure(
        &probe(
            HostOs::MacOs,
            Backend::Podman,
            "/Volumes/ext/repo",
            "/Volumes/ext/repo/.git",
        ),
        &no_colima,
    );
    assert!(
        m.remedy
            .contains("podman machine init -v /Volumes:/Volumes"),
        "{}",
        m.remedy
    );
    assert!(m.remedy.contains("no --volume"), "{}", m.remedy);

    // docker + colima: colima's own flag, not Docker Desktop's settings pane.
    let m = mount_failure(
        &probe(
            HostOs::MacOs,
            Backend::Docker,
            "/Volumes/ext/repo",
            "/Volumes/ext/repo/.git",
        ),
        &colima,
    );
    assert!(
        m.remedy.contains("colima start -V /Volumes:w"),
        "{}",
        m.remedy
    );

    // docker without colima: Docker Desktop.
    let m = mount_failure(
        &probe(
            HostOs::MacOs,
            Backend::Docker,
            "/Volumes/ext/repo",
            "/Volumes/ext/repo/.git",
        ),
        &no_colima,
    );
    assert!(m.remedy.contains("File Sharing"), "{}", m.remedy);

    // Linux: the honest local causes, and NO mention of a VM, machine or colima.
    // This is the Linux-regression guard, mirroring `sandbox_support`'s.
    let m = mount_failure(
        &probe(
            HostOs::Linux,
            Backend::Podman,
            "/srv/repo",
            "/srv/repo/.git",
        ),
        &colima,
    );
    for forbidden in ["machine", "colima", "Docker Desktop", "VM"] {
        assert!(
            !m.remedy.contains(forbidden),
            "Linux remedy must not mention {forbidden}: {}",
            m.remedy
        );
    }
    assert!(m.remedy.contains(":z"), "{}", m.remedy);
}

#[test]
fn an_already_shared_root_gets_a_different_remedy() {
    // Telling someone to add /Users when podman already shares /Users sends them
    // to recreate a machine for nothing, and hides the real cause.
    let m = mount_failure(
        &probe(
            HostOs::MacOs,
            Backend::Podman,
            "/Users/me/code/repo",
            "/Users/me/code/repo/.git",
        ),
        &|_| false,
    );
    assert!(m.remedy.contains("already shared"), "{}", m.remedy);
    assert!(!m.remedy.contains("machine init"), "{}", m.remedy);
    assert!(m.remedy.contains("podman machine ssh"), "{}", m.remedy);
}

#[test]
fn a_path_under_var_folders_is_already_shared_by_podman() {
    // `/var/folders` is one of podman machine's default shares, but it is two
    // components deep: comparing only the first component (`/var`) never
    // matched it, so a failure there told the user to recreate the machine
    // with `-v /var:/var` for a directory the VM already shares.
    let m = mount_failure(
        &probe(
            HostOs::MacOs,
            Backend::Podman,
            "/Users/me/wt",
            "/var/folders/xy/T/git common",
        ),
        &|_| false,
    );
    assert!(m.remedy.contains("already shared"), "{}", m.remedy);
    assert!(m.remedy.contains("/var/folders"), "{}", m.remedy);
    assert!(
        m.remedy
            .contains("podman machine ssh ls '/var/folders/xy/T/git common'"),
        "{}",
        m.remedy
    );
    assert!(!m.remedy.contains("/Users/me/wt"), "{}", m.remedy);
    assert!(!m.remedy.contains("machine init"), "{}", m.remedy);
    // The rest of `/var` is not shared, and `/varx` is not under `/var/folders`.
    for (wt, missing) in [
        ("/var/lib/repo", "/var/lib/repo/.git"),
        ("/var/foldersx/repo", "/var/foldersx/repo/.git"),
    ] {
        let m = mount_failure(&probe(HostOs::MacOs, Backend::Podman, wt, missing), &|_| {
            false
        });
        assert!(!m.remedy.contains("already shared"), "{}", m.remedy);
        assert!(m.remedy.contains("machine init"), "{}", m.remedy);
    }
}

#[test]
fn apple_and_windows_get_their_own_remedy() {
    // Apple's `container` has NO fixed share set — measured on macOS 26, it binds
    // an arbitrary host path and only refuses one that is genuinely absent. So
    // its remedy must NOT send the user to widen or relocate anything. An earlier
    // draft of this test asserted `under /Users`, pinning an assumption that
    // measurement then disproved; the assertions below are the negative ones,
    // because the failure mode here is confidently giving a dead-end instruction.
    let m = mount_failure(
        &probe(
            HostOs::MacOs,
            Backend::Apple,
            "/Volumes/ext/repo",
            "/Volumes/ext/repo/.git",
        ),
        &|_| false,
    );
    assert!(m.remedy.contains("/Volumes/ext/repo/.git"), "{}", m.remedy);
    assert!(m.remedy.contains("exists"), "{}", m.remedy);
    for dead_end in ["under /Users", "colima", "machine init", "File Sharing"] {
        assert!(
            !m.remedy.contains(dead_end),
            "Apple has no share set to widen, so {dead_end:?} is a dead end: {}",
            m.remedy
        );
    }

    // Windows reaches its Linux container through a VM too, so the diagnosis is
    // the same shape as macOS — but never names a macOS-only tool.
    let m = mount_failure(
        &probe(HostOs::Windows, Backend::Docker, "/c/repo", "/c/repo/.git"),
        &|b| b == "colima",
    );
    assert!(m.remedy.contains("/c"), "{}", m.remedy);
    for forbidden in ["colima", "podman machine"] {
        assert!(!m.remedy.contains(forbidden), "{}", m.remedy);
    }
}

#[test]
fn the_remedy_names_the_missing_paths_root_not_the_worktrees() {
    // The cross-volume case, and the reason the root comes from `missing`: a main
    // repo on an external disk with its linked worktree under $HOME. /Users is
    // shared and working; /Volumes is the one that failed. Keying the remedy off
    // the worktree would print "/Users is already shared, so the share is not the
    // problem" — dead wrong, and it hides the only fix.
    let m = mount_failure(
        &probe(
            HostOs::MacOs,
            Backend::Podman,
            "/Users/me/wt/feat",
            "/Volumes/ext/repo/.git/HEAD",
        ),
        &|_| false,
    );
    assert!(
        m.remedy
            .contains("podman machine init -v /Volumes:/Volumes"),
        "{}",
        m.remedy
    );
    assert!(!m.remedy.contains("already shared"), "{}", m.remedy);
}

#[test]
fn a_root_bind_on_macos_is_diagnosed_as_the_vm_root() {
    // `file_access = all` binds `/:/`. Inside a VM that binds the VM's root, so
    // widening a share would not help — different cause, different remedy.
    let mut p = probe(
        HostOs::MacOs,
        Backend::Podman,
        "/Users/me/repo",
        "/etc/passwd",
    );
    p.file_access = FileAccess::All;
    let m = mount_failure(&p, &|_| false);
    assert!(m.remedy.contains("VM's root"), "{}", m.remedy);
    assert!(m.remedy.contains("file_access"), "{}", m.remedy);
}

#[test]
fn headline_names_the_missing_path_and_comes_first() {
    // The warning lands in a width-fitted status line, so truncation must cost
    // the remedy and never the diagnosis.
    let m = mount_failure(
        &probe(
            HostOs::MacOs,
            Backend::Podman,
            "/Volumes/ext/repo",
            "/Volumes/ext/repo/.git",
        ),
        &|_| false,
    );
    assert!(
        m.headline.contains("/Volumes/ext/repo/.git"),
        "{}",
        m.headline
    );
    assert!(m.headline.contains("podman"), "{}", m.headline);
    assert!(m.one_line().starts_with(&m.headline));
}

#[test]
fn parse_unshared_bind_reads_the_runtimes_own_words() {
    // Verified verbatim against podman 5.8.6 on macOS 26: `run` exits 125 with
    // exactly this line and creates no container.
    assert_eq!(
        parse_unshared_bind("Error: statfs /opt/homebrew/repo/.git: no such file or directory"),
        Some("/opt/homebrew/repo/.git")
    );
    // docker's phrasing for the same condition.
    assert_eq!(
        parse_unshared_bind(
            "docker: Error response from daemon: invalid mount config for type \"bind\": \
             bind source path does not exist: /Volumes/ext/repo"
        ),
        Some("/Volumes/ext/repo")
    );
    // An unrecognized failure must fall through to the generic error rather than
    // being dressed up as a share problem — a wrong remedy is worse than none.
    assert_eq!(parse_unshared_bind(""), None);
    assert_eq!(
        parse_unshared_bind("Error: crun: cannot set memory limit: Operation not permitted"),
        None
    );
    // Apple `container`, verified verbatim on macOS 26: exit 1, no container.
    assert_eq!(
        parse_unshared_bind("Error: path '/opt/homebrew/repo' does not exist"),
        Some("/opt/homebrew/repo")
    );
    // Its quoting must survive a path containing a colon, which the podman
    // `: <errno>` trim would otherwise cut short.
    assert_eq!(
        parse_unshared_bind("Error: path '/Volumes/My Disk/repo' does not exist"),
        Some("/Volumes/My Disk/repo")
    );
    // A path that itself contains `: ` or a quote is reported whole: only the
    // podman form carries a trailing `: <errno>` to cut.
    assert_eq!(
        parse_unshared_bind("Error: path '/Volumes/a: b/repo' does not exist"),
        Some("/Volumes/a: b/repo")
    );
    assert_eq!(
        parse_unshared_bind("Error: path '/Users/me/Bob's repo' does not exist"),
        Some("/Users/me/Bob's repo")
    );
    assert_eq!(
        parse_unshared_bind(
            "docker: Error response from daemon: invalid mount config for type \"bind\": \
             bind source path does not exist: /Volumes/a: b/repo"
        ),
        Some("/Volumes/a: b/repo")
    );
    assert_eq!(
        parse_unshared_bind("Error: statfs /Volumes/a: b/repo: no such file or directory"),
        Some("/Volumes/a: b/repo")
    );
    // Whitespace inside the extracted source belongs to the path. Trim only
    // framing before the runtime's diagnostic, never the extracted value.
    assert_eq!(
        parse_unshared_bind("docker: bind source path does not exist: /Volumes/repo "),
        Some("/Volumes/repo ")
    );
    assert_eq!(
        parse_unshared_bind("Error: statfs /Volumes/repo : no such file or directory"),
        Some("/Volumes/repo ")
    );
    assert_eq!(
        parse_unshared_bind("Error: path '/Volumes/repo ' does not exist"),
        Some("/Volumes/repo ")
    );
    // Relative paths are not bind sources; never build a remedy from one.
    assert_eq!(parse_unshared_bind("Error: statfs foo: no such file"), None);
}
