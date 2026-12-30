use super::*;

fn encoded_mount(path: &Path) -> String {
    path.to_str()
        .unwrap()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    wt: PathBuf,
}

#[test]
fn local_runtime_admission_pins_workspace_selection() {
    use thegn_core::store::WorkspaceStore;
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let db = thegn_core::db::Db::open_memory().unwrap();
    let root = fixture.root.to_str().unwrap();
    let path = fixture.wt.to_str().unwrap();
    db.put_workspace(root, "private", "git").unwrap();
    db.put_worktree("feature", root, path, "feature", None, None)
        .unwrap();
    let mut cfg = thegn_core::config::Config::default();
    cfg.sandbox.enabled = false;
    let settled = LocalResources::settle(&cfg, &db, &fixture.root, path).unwrap();
    db.set_workspace_env(root, "changed").unwrap();
    assert!(
        settled
            .revalidate(&db, &fixture.root, path)
            .unwrap_err()
            .contains("environment changed")
    );
    db.set_workspace_env(root, "").unwrap();
    db.set_worktree_env(path, "changed-worktree").unwrap();
    assert!(
        settled
            .revalidate(&db, &fixture.root, path)
            .unwrap_err()
            .contains("environment changed")
    );
    db.set_worktree_env(path, "").unwrap();
    assert!(fixture.wt.exists());
}

#[test]
fn local_runtime_admission_refuses_auto_and_unknown_environment() {
    use thegn_core::store::WorkspaceStore;
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let db = thegn_core::db::Db::open_memory().unwrap();
    let root = fixture.root.to_str().unwrap();
    let path = fixture.wt.to_str().unwrap();
    let mut cfg = thegn_core::config::Config::default();
    cfg.sandbox.enabled = true;
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
    assert!(LocalResources::settle(&cfg, &db, &fixture.root, path).is_err());
    cfg.sandbox.enabled = false;
    db.put_workspace(root, "private", "git").unwrap();
    db.set_workspace_env(root, "undefined").unwrap();
    assert!(LocalResources::settle(&cfg, &db, &fixture.root, path).is_err());
    assert!(fixture.wt.exists());
}

#[test]
fn oci_discovery_is_bounded_conservative_and_never_executes_candidates() {
    let dir = tempfile::tempdir().unwrap();
    assert!(oci_resources_absent(Some(dir.path().as_os_str()), dir.path()).is_ok());
    assert!(oci_resources_absent(None, dir.path()).is_err());
    assert!(oci_resources_absent(Some(std::ffi::OsStr::new("relative")), dir.path()).is_err());
    std::fs::write(
        dir.path().join("docker"),
        "not an executable; must still refuse",
    )
    .unwrap();
    assert!(
        oci_resources_absent(Some(dir.path().as_os_str()), dir.path())
            .unwrap_err()
            .contains("docker")
    );
}

#[test]
fn oci_output_parsers_reject_truncation_and_garbage() {
    assert_eq!(
        parse_container_ids(b"0123456789abcdef\n").unwrap(),
        vec!["0123456789abcdef"]
    );
    assert!(parse_container_ids(b"garbage\n").is_err());
    assert!(parse_container_ids(b"0123").is_err());
    assert_eq!(
        parse_mount_sources(b"mount:2f746d702f756e72656c61746564\nend\n", 1).unwrap(),
        vec![PathBuf::from("/tmp/unrelated")]
    );
    assert!(parse_mount_sources(b"garbage\n", 1).is_err());
    assert!(parse_mount_sources(b"mount:2f746d702f756e72656c61746564\n", 1).is_err());
}

#[test]
fn oci_inspect_parser_accepts_one_record_per_batched_container() {
    assert_eq!(
        parse_mount_sources(
            b"mount:2f746d702f6669727374\nend\nmount:2f746d702f7365636f6e64\nend\n",
            2,
        )
        .unwrap(),
        vec![PathBuf::from("/tmp/first"), PathBuf::from("/tmp/second")]
    );
}

/// The two real CLIs disagree about separators, and only one of them was modelled
/// when this parser was written. Captured verbatim from the binaries on a host with
/// two containers: podman's native CLI prints no separator, while docker's
/// docker-compat CLI prints a blank line after every container's `end`. Rejecting
/// that blank refused every worktree on a machine with docker installed — the live
/// symptom this issue exists to remove, which reappeared after the end-marker fix.
/// A blank is accepted ONLY directly after `end`.
#[test]
fn oci_inspect_parser_accepts_the_docker_compat_blank_separator() {
    let podman = b"mount:2f61\nmount:2f62\nend\nmount:2f63\nend\n".as_slice();
    let docker = b"mount:2f61\nmount:2f62\nend\n\nmount:2f63\nend\n\n".as_slice();
    let expected = vec![
        PathBuf::from("/a"),
        PathBuf::from("/b"),
        PathBuf::from("/c"),
    ];
    assert_eq!(parse_mount_sources(podman, 2).unwrap(), expected);
    assert_eq!(parse_mount_sources(docker, 2).unwrap(), expected);
    // A separator is not a licence to skip blanks anywhere else.
    assert!(parse_mount_sources(b"mount:2f61\n\nend\n", 1).is_err());
    assert!(parse_mount_sources(b"\nmount:/a\nend\n", 1).is_err());
}

#[test]
fn oci_inspect_parser_rejects_container_count_mismatches() {
    // One requested container is missing its inspect record in the first case;
    // the second case has a surplus record. Neither batch is complete evidence.
    assert!(parse_mount_sources(b"end\n", 2).is_err());
    assert!(parse_mount_sources(b"end\nend\n", 1).is_err());
}

#[test]
fn oci_parsers_reject_blank_records_as_malformed() {
    assert!(parse_container_ids(b"\n").is_err());
    assert!(parse_container_ids(b"0123456789abcdef\n\n").is_err());
    assert!(parse_mount_sources(b"\nend\n", 1).is_err());
    assert!(parse_mount_sources(b"mount:2f746d702f736f75726365\n\nend\n", 1).is_err());
}

#[cfg(unix)]
#[test]
fn oci_inspect_parser_preserves_carriage_return_in_mount_source() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("worktree")).unwrap();
    let target = root.path().join("worktree\r");
    std::fs::create_dir(&target).unwrap();
    let output = format!("mount:{}\nend\n", encoded_mount(&target));

    let sources = parse_mount_sources(output.as_bytes(), 1).unwrap();
    assert_eq!(sources, vec![target.clone()]);
    assert!(mount_source_may_own(&sources[0], &target));
}

#[test]
fn mount_source_matching_is_canonical_and_path_component_bounded() {
    let dir = tempfile::tempdir().unwrap();
    // The caller passes a canonical target; a macOS temp root is not one.
    let base = dir.path().canonicalize().unwrap();
    let target = base.join("worktree");
    let nested = target.join("nested");
    let sibling = base.join("worktree-copy");
    std::fs::create_dir(&target).unwrap();
    std::fs::create_dir(&nested).unwrap();
    std::fs::create_dir(&sibling).unwrap();
    assert!(mount_source_may_own(&target, &target));
    assert!(mount_source_may_own(&nested, &target));
    assert!(!mount_source_may_own(&sibling, &target));
    assert!(mount_source_may_own(
        &target.join("does-not-exist"),
        &target
    ));
    assert!(mount_source_may_own(
        Path::new("thegn-the690-missing-relative-source"),
        &target
    ));
    #[cfg(unix)]
    {
        let link = base.join("nested-link");
        std::os::unix::fs::symlink(&nested, &link).unwrap();
        assert!(mount_source_may_own(&link, &target));
    }
}

#[cfg(unix)]
#[test]
fn oci_probe_queries_docker_and_podman_once_and_fails_closed() {
    use std::os::unix::fs::PermissionsExt;

    fn runtime(dir: &Path, name: &str, inspect: &str) {
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in\n  ps) printf '%s\\n' 0123456789abcdef ;;\n  inspect) printf '%s' '{}' ;;\n  *) exit 64 ;;\nesac\n",
            inspect
        );
        let path = dir.join(name);
        std::fs::write(&path, script).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    let target_root = tempfile::tempdir().unwrap();
    let target = target_root.path().join("worktree");
    std::fs::create_dir(&target).unwrap();
    let unrelated = target_root.path().join("unrelated");
    std::fs::create_dir(&unrelated).unwrap();

    let unrelated_bin = tempfile::tempdir().unwrap();
    runtime(
        unrelated_bin.path(),
        "docker",
        &format!("mount:{}\nend\n", encoded_mount(&unrelated)),
    );
    assert!(oci_resources_absent(Some(unrelated_bin.path().as_os_str()), &target).is_ok());

    let owned_bin = tempfile::tempdir().unwrap();
    std::fs::create_dir(target.join("nested")).unwrap();
    runtime(
        owned_bin.path(),
        "docker",
        &format!("mount:{}\nend\n", encoded_mount(&target.join("nested"))),
    );
    assert!(
        oci_resources_absent(Some(owned_bin.path().as_os_str()), &target)
            .unwrap_err()
            .contains("may own the worktree")
    );

    let malformed_bin = tempfile::tempdir().unwrap();
    runtime(malformed_bin.path(), "docker", "garbage\n");
    assert!(
        oci_resources_absent(Some(malformed_bin.path().as_os_str()), &target)
            .unwrap_err()
            .contains("could not be queried")
    );

    let unknown_bin = tempfile::tempdir().unwrap();
    runtime(unknown_bin.path(), "container", "end\n");
    assert!(
        oci_resources_absent(Some(unknown_bin.path().as_os_str()), &target)
            .unwrap_err()
            .contains("container")
    );

    let podman_bin = tempfile::tempdir().unwrap();
    let calls = podman_bin.path().join("calls");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\ncase \"$1\" in\n  ps) printf '%s\\n' 0123456789abcdef ;;\n  inspect) printf 'end\\n' ;;\n  *) exit 64 ;;\nesac\n",
        calls.display()
    );
    let podman = podman_bin.path().join("podman");
    std::fs::write(&podman, script).unwrap();
    let mut permissions = std::fs::metadata(&podman).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&podman, permissions).unwrap();
    assert!(oci_resources_absent(Some(podman_bin.path().as_os_str()), &target).is_ok());
    assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 2);
}

#[test]
fn identity_open_rejects_wrong_types_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "private").unwrap();
    assert!(identity(&file, IdentityKind::Directory).is_err());
    assert!(identity(dir.path(), IdentityKind::File).is_err());
    if crate::platform::test_symlink_supported() {
        let link = dir.path().join("link");
        crate::platform::symlink_file_for_test(&file, &link).unwrap();
        assert!(identity(&link, IdentityKind::File).is_err());
    }
}

#[test]
fn named_pipe_identity_open_is_nonblocking_and_refused() {
    let Some(mkfifo) = util::which_path("mkfifo") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("private-fifo");
    let mut command = std::process::Command::new(mkfifo);
    command.arg(&fifo);
    crate::bounded_git_probe::capture(command, None, "private FIFO creation").unwrap();
    let started = std::time::Instant::now();
    assert!(identity(&fifo, IdentityKind::File).is_err());
    assert!(identity(&fifo, IdentityKind::Directory).is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

#[expect(clippy::disallowed_methods)]
fn setup_git(root: &Path, args: &[&str]) {
    let mut command = util::git_cmd(root);
    TEST_GIT_CONFIG.with(|slot| {
        command
            .env(
                "GIT_CONFIG_GLOBAL",
                slot.borrow().as_ref().expect("private config"),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_TEMPLATE_DIR");
    });
    let out = command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("repo");
        let wt = base.join("feature");
        std::fs::create_dir(&root).unwrap();
        setup_git(&root, &["init", "-q", "-b", "main"]);
        setup_git(&root, &["config", "user.name", "private cleanup fixture"]);
        setup_git(&root, &["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(root.join("tracked"), "base\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored\n").unwrap();
        setup_git(&root, &["add", "--", "tracked", ".gitignore"]);
        setup_git(&root, &["commit", "-q", "-m", "base"]);
        setup_git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt.to_str().unwrap(),
                "main",
            ],
        );
        Self {
            _dir: dir,
            root,
            wt,
        }
    }

    fn probe(&self) -> Result<Verified, Refusal> {
        Verified::probe(
            &self.root,
            self.wt.to_str().unwrap(),
            "feature",
            "main",
            None,
        )
    }

    fn seed_unignored(&self, cfg: &thegn_core::config::Config) {
        crate::skill_seed::seed(cfg, &self.wt, thegn_core::skills::SeedPhase::Create).unwrap();
        let exclude = thegn_core::util::git_common_dir(&self.wt)
            .join("info")
            .join("exclude");
        let contents = std::fs::read_to_string(&exclude).unwrap_or_default();
        let visible = contents
            .lines()
            .filter(|line| !line.contains(".claude/"))
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        std::fs::write(exclude, visible).unwrap();
    }

    fn seeded_probe(&self, cfg: &thegn_core::config::Config) -> Result<Verified, Refusal> {
        self.seed_unignored(cfg);
        Verified::probe_with_config(
            &self.root,
            self.wt.to_str().unwrap(),
            "feature",
            "main",
            None,
            cfg,
        )
    }
}

#[test]
fn landed_cleanup_keeps_another_instances_worktree() {
    use thegn_core::worktree_owner::{InstanceOwner, claim};
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    let other = InstanceOwner {
        label: "dev".into(),
        state_dir: "/elsewhere".into(),
    };
    claim(&fixture.root, &fixture.wt, &other, false).unwrap();
    // Refused both up front and when ownership changed after the probe.
    for refusal in [fixture.probe().err(), verified.remove().err()] {
        let refusal = format!("{:?}", refusal.expect("must be refused"));
        assert!(refusal.contains("owned by dev"), "{refusal}");
    }
    assert!(fixture.wt.exists());
}

#[test]
fn rejects_foreign_main_target_mismatched_and_unregistered_paths() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let foreign = Fixture::new();
    let probe = |path: &Path, branch| {
        Verified::probe(&fixture.root, path.to_str().unwrap(), branch, "main", None)
    };
    assert!(fixture.probe().is_ok());
    assert!(probe(&fixture.root, "feature").is_err());
    assert!(probe(&fixture.wt, "main").is_err());
    assert!(probe(&fixture.wt, "wrong").is_err());
    assert!(probe(&foreign.wt, "feature").is_err());
    let unknown = fixture._dir.path().join("unknown");
    std::fs::create_dir(&unknown).unwrap();
    std::fs::write(unknown.join("keep"), "owned by user").unwrap();
    assert!(probe(&unknown, "feature").is_err());
    assert_eq!(
        std::fs::read_to_string(unknown.join("keep")).unwrap(),
        "owned by user"
    );
    assert!(fixture.root.exists() && fixture.wt.exists() && foreign.wt.exists());
}

#[test]
fn tracked_and_untracked_status_never_mean_clean_but_ignored_only_is_admissible() {
    let _isolation = TestIsolation::new();
    for path in ["tracked", "untracked"] {
        let fixture = Fixture::new();
        std::fs::write(fixture.wt.join(path), "new user work\n").unwrap();
        assert!(matches!(fixture.probe(), Err(Refusal::Dirty)), "{path}");
        assert_eq!(
            std::fs::read_to_string(fixture.wt.join(path)).unwrap(),
            "new user work\n"
        );
    }
    let fixture = Fixture::new();
    std::fs::write(fixture.wt.join("ignored"), "build output\n").unwrap();
    let verified = fixture
        .probe()
        .expect("ignored-only build state is safely removable");
    assert!(verified.discarded_build_state());
    assert!(fixture.wt.join("ignored").exists());
    let fixture = Fixture::new();
    let index = PathBuf::from(text(&fixture.wt, &["rev-parse", "--git-path", "index"]).unwrap());
    std::fs::write(&index, "corrupt fixture index").unwrap();
    assert!(fixture.probe().is_err());
    assert!(fixture.wt.exists());
    assert!(clean(&fixture._dir.path().join("absent")).is_err());
}

#[test]
fn status_observation_accepts_only_well_formed_ignored_records() {
    let empty = observe_status(Vec::new()).unwrap();
    assert!(!empty.ignored_only);
    assert_eq!(empty.bytes, Vec::<u8>::new());

    let ignored = observe_status(b"!! target/\0!! cache/\0".to_vec()).unwrap();
    assert!(ignored.ignored_only);
    assert_eq!(ignored.bytes, b"!! target/\0!! cache/\0");

    // Well-formed records that are not ignored state are real work.
    for status in [
        b" M tracked\0".as_slice(),
        b"?? untracked\0",
        b"R  new\0",
        b"!x unknown\0",
    ] {
        assert!(
            matches!(observe_status(status.to_vec()), Err(Refusal::Dirty)),
            "{:?}",
            String::from_utf8_lossy(status)
        );
    }
    // A record that does not parse is refused as unsafe, never reported to the
    // operator as an edit they made.
    for malformed in [b"!!".as_slice(), b"!! \0", b"!!x\0"] {
        assert!(
            matches!(observe_status(malformed.to_vec()), Err(Refusal::Unsafe(_))),
            "{:?}",
            String::from_utf8_lossy(malformed)
        );
    }
}

#[test]
fn exact_unignored_seeded_state_is_admitted_and_reported_separately() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let mut cfg = thegn_core::config::Config::default();
    cfg.sandbox.enabled = false;
    let verified = fixture
        .seeded_probe(&cfg)
        .expect("exact Rust-seeded files are removable in a non-ignoring repo");
    assert!(verified.discarded_tool_state());
    assert!(!verified.discarded_build_state());
    verified.remove().unwrap();
    assert!(!fixture.wt.exists());
}

#[test]
fn modified_or_unknown_seeded_path_is_protected_with_an_actionable_reason() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let mut cfg = thegn_core::config::Config::default();
    cfg.sandbox.enabled = false;
    fixture.seed_unignored(&cfg);
    std::fs::write(
        fixture.wt.join(".claude/skills/mq/SKILL.md"),
        "user-edited skill\n",
    )
    .unwrap();
    assert!(matches!(
        Verified::probe_with_config(
            &fixture.root,
            fixture.wt.to_str().unwrap(),
            "feature",
            "main",
            None,
            &cfg,
        ),
        Err(Refusal::ManagedChanged(path)) if path == ".claude/skills/mq/SKILL.md"
    ));

    let fixture = Fixture::new();
    fixture.seed_unignored(&cfg);
    let unknown = fixture.wt.join(".claude/skills/mq/notes.md");
    std::fs::write(&unknown, "user-owned\n").unwrap();
    assert!(matches!(
        Verified::probe_with_config(
            &fixture.root,
            fixture.wt.to_str().unwrap(),
            "feature",
            "main",
            None,
            &cfg,
        ),
        Err(Refusal::UnrecognizedToolState(path)) if path == ".claude/skills/mq/notes.md"
    ));
    assert!(unknown.exists());
}

/// Authority is deliberately independent of today's `skills.exclude` and
/// `[merge_queue] enabled`.
///
/// A file seeded before the exclusion was configured is still thegn's own
/// output, and narrowing authority by the live config is what makes the sweep
/// permanently refuse a worktree over state the tool itself wrote — the exact
/// defect THE-693 exists to remove. Byte identity, not configuration, is the
/// safety property: to be admitted here the content must match what this
/// writer produces, and that is checked again immediately before the unlink.
///
/// The accepted cost is narrow: someone who excludes `mq` *and* keeps an
/// untracked byte-identical copy of thegn's own command loses a file that is
/// regenerable from the binary. The companion test below pins the property
/// that actually protects real work — one edited byte and it is refused.
#[test]
fn excluded_raw_legacy_command_is_still_recognized_as_seeded_tool_state() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let mut cfg = thegn_core::config::Config::default();
    cfg.sandbox.enabled = false;
    cfg.skills.exclude = vec!["mq".into()];

    let command = fixture.wt.join(".claude/commands/mq-add.md");
    std::fs::create_dir_all(command.parent().unwrap()).unwrap();
    std::fs::write(
        &command,
        include_str!("../../../extensions/commands/mq-add.md"),
    )
    .unwrap();
    let authority = crate::skill_seed::managed_seed_files(&cfg).unwrap();

    // Exclusion does not revoke recognition: the worktree is ADMITTED rather than
    // refused as unrecognized user work. Admission is the whole property here —
    // the removal itself is `Verified::remove`, covered by
    // `exact_unignored_seeded_state_is_admitted_and_reported_separately`.
    let result = clean_with_authority(&fixture.wt, Some(&authority));
    assert!(
        result.is_ok(),
        "an exact copy of thegn's own command is tool state, not user work: {:?}",
        result.err()
    );
}

/// The guard that matters: one edited byte makes the same path user work, under
/// the same configuration as the test above.
#[test]
fn edited_legacy_command_is_refused_even_though_the_path_is_seedable() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let mut cfg = thegn_core::config::Config::default();
    cfg.sandbox.enabled = false;
    cfg.skills.exclude = vec!["mq".into()];

    let command = fixture.wt.join(".claude/commands/mq-add.md");
    std::fs::create_dir_all(command.parent().unwrap()).unwrap();
    let mut edited = include_str!("../../../extensions/commands/mq-add.md").to_string();
    edited.push_str("\nmy own note\n");
    std::fs::write(&command, &edited).unwrap();
    let authority = crate::skill_seed::managed_seed_files(&cfg).unwrap();

    // `ManagedChanged`, not `UnrecognizedToolState`: authority recognizes the
    // path and the bytes do not match, which is the more specific of the two
    // observations and the one an operator can act on.
    let result = clean_with_authority(&fixture.wt, Some(&authority));
    assert!(
        matches!(
            &result,
            Err(Refusal::ManagedChanged(path)) if path == ".claude/commands/mq-add.md"
        ),
        "an edited command must be refused, got {result:?}"
    );
    assert!(command.exists());
}

#[test]
fn seeded_file_replacement_between_validation_and_unlink_is_refused() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let mut cfg = thegn_core::config::Config::default();
    cfg.sandbox.enabled = false;
    fixture.seed_unignored(&cfg);

    let relative = PathBuf::from(".claude/skills/supervise/SKILL.md");
    let path = fixture.wt.join(&relative);
    let original = std::fs::read(&path).unwrap();
    let authority = crate::skill_seed::managed_seed_files(&cfg).unwrap();
    assert!(authority.expected(&relative).is_some());
    let replacement = b"user replacement at the validation boundary\n";
    let result = remove_seeded_files_with_hook(
        &fixture.wt,
        std::slice::from_ref(&relative),
        Some(&authority),
        &|| {
            std::fs::rename(&path, path.with_extension("old")).unwrap();
            std::fs::write(&path, replacement).unwrap();
        },
    );

    assert!(matches!(
        result,
        Err(Refusal::ManagedChanged(ref path))
            if path == ".claude/skills/supervise/SKILL.md"
    ));
    assert_eq!(std::fs::read(&path).unwrap(), replacement);
    assert_eq!(std::fs::read(path.with_extension("old")).unwrap(), original);
}

#[test]
fn seeded_state_does_not_hide_a_real_user_record() {
    let _isolation = TestIsolation::new();
    for tracked in [false, true] {
        let fixture = Fixture::new();
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.enabled = false;
        fixture.seed_unignored(&cfg);
        if tracked {
            std::fs::write(fixture.wt.join("tracked"), "user edit\n").unwrap();
        } else {
            std::fs::write(fixture.wt.join("user-file"), "user work\n").unwrap();
        }
        assert!(
            matches!(
                Verified::probe_with_config(
                    &fixture.root,
                    fixture.wt.to_str().unwrap(),
                    "feature",
                    "main",
                    None,
                    &cfg,
                ),
                Err(Refusal::Dirty)
            ),
            "tracked={tracked}"
        );
        assert!(fixture.wt.exists());
    }
}

#[test]
fn hidden_index_modifications_and_filters_refuse_without_running_driver() {
    let _isolation = TestIsolation::new();
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let fixture = Fixture::new();
        setup_git(&fixture.wt, &["update-index", flag, "tracked"]);
        std::fs::write(fixture.wt.join("tracked"), "hidden user work").unwrap();
        assert!(fixture.probe().is_err());
    }
    let fixture = Fixture::new();
    let canary = fixture._dir.path().join("filter-ran");
    let command = format!(
        "printf unsafe > {}; cat",
        util::sh_quote(canary.to_str().unwrap())
    );
    setup_git(&fixture.wt, &["config", "filter.private.clean", &command]);
    std::fs::write(
        fixture.wt.join(".gitattributes"),
        "tracked filter=private\n",
    )
    .unwrap();
    std::fs::write(fixture.wt.join("tracked"), "would invoke clean\n").unwrap();
    assert!(
        matches!(fixture.probe(), Err(Refusal::Unsafe(reason)) if reason.contains("private")),
        "a driver a tracked path actually selects must still refuse, and name itself"
    );
    assert!(
        !canary.exists(),
        "a cleanup cleanliness probe must not execute filter code"
    );
}

/// A cleanliness observation runs several times per automatic cleanup (the
/// probe, every revalidation's re-probe, and the final pre-removal status).
/// The skip-worktree/assume-unchanged check and the gitlink check used to each
/// spawn their own `git ls-files`, reading the whole index twice per
/// observation. One `ls-files -v --stage` carries both answers.
#[test]
fn cleanliness_observation_reads_the_index_once() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    TEST_GIT_CALLS.with(|calls| calls.borrow_mut().clear());
    clean(&fixture.wt).unwrap();
    let index_reads = TEST_GIT_CALLS.with(|calls| {
        calls
            .borrow()
            .iter()
            .filter(|args| args.first().map(String::as_str) == Some("ls-files"))
            .cloned()
            .collect::<Vec<_>>()
    });
    assert_eq!(
        index_reads,
        vec![vec![
            "ls-files".to_string(),
            "-v".into(),
            "--stage".into(),
            "-z".into()
        ]],
        "with no filter driver configured, one observation reads the index once"
    );
}

/// The `-v` tag adds two bytes per record. A clean index whose plain `--stage`
/// output fits the 2 MiB capture bound but whose tagged output does not must
/// still be admissible, via the two original probes.
#[test]
fn clean_index_between_the_stage_and_tagged_output_limits_stays_admissible() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let empty = fixture._dir.path().join("empty-blob-source");
    std::fs::write(&empty, b"").unwrap();
    let blob = text(&fixture.wt, &["hash-object", "-w", empty.to_str().unwrap()]).unwrap();
    let mut index_info = String::new();
    for n in 0..33_000 {
        let name = format!("f{n:08}.rs");
        std::fs::write(fixture.wt.join(&name), b"").unwrap();
        index_info.push_str(&format!("100644 {blob} 0\t{name}\n"));
    }
    git_input(
        &fixture.wt,
        &["update-index", "--add", "--index-info"],
        Some(index_info),
    )
    .unwrap();
    // Staged but uncommitted files are not clean.
    setup_git(&fixture.wt, &["commit", "-q", "-m", "many files"]);
    TEST_GIT_CALLS.with(|calls| calls.borrow_mut().clear());
    clean(&fixture.wt).unwrap();
    let index_reads = TEST_GIT_CALLS.with(|calls| {
        calls
            .borrow()
            .iter()
            .filter(|args| args.first().map(String::as_str) == Some("ls-files"))
            .cloned()
            .collect::<Vec<_>>()
    });
    assert_eq!(
        index_reads,
        vec![
            vec!["ls-files", "-v", "--stage", "-z"],
            vec!["ls-files", "-v", "-z"],
            vec!["ls-files", "--stage", "-z"],
        ],
        "an over-limit combined read falls back to the two original probes"
    );
}

/// The merged index read must still see gitlinks: a submodule entry in the
/// index keeps the worktree out of automatic cleanup.
#[test]
fn submodule_gitlink_in_the_index_refuses_cleanup() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let head = text(&fixture.wt, &["rev-parse", "HEAD"]).unwrap();
    let gitlink = format!("160000,{head},vendored");
    setup_git(
        &fixture.wt,
        &["update-index", "--add", "--cacheinfo", &gitlink],
    );
    assert!(
        matches!(&fixture.probe(), Err(Refusal::Unsafe(reason)) if reason.contains("submodule")),
        "a gitlink entry must refuse as a submodule worktree"
    );
    assert!(fixture.wt.exists());
}

/// Filter driver names are Git config subsections, which are case-sensitive.
/// Lowercasing the whole config key turned `filter.MixedCase.clean` into an
/// attribute lookup for `filter=mixedcase`, which matched nothing, so the probe
/// went on to `git status` and executed the driver it exists to refuse.
#[test]
fn a_mixed_case_filter_driver_name_still_refuses_without_running_driver() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let canary = fixture._dir.path().join("mixed-case-filter-ran");
    let command = format!(
        "printf unsafe > {}; cat",
        util::sh_quote(canary.to_str().unwrap())
    );
    setup_git(&fixture.wt, &["config", "filter.MixedCase.clean", &command]);
    std::fs::write(
        fixture.wt.join(".gitattributes"),
        "tracked filter=MixedCase\n",
    )
    .unwrap();
    std::fs::write(fixture.wt.join("tracked"), "would invoke clean\n").unwrap();
    let outcome = fixture.probe();
    assert!(
        !canary.exists(),
        "a cleanup cleanliness probe must not execute filter code"
    );
    assert!(
        matches!(&outcome, Err(Refusal::Unsafe(reason)) if reason.contains("MixedCase")),
        "the selected driver must refuse under its real name: {:?}",
        outcome.err()
    );
}

#[test]
fn an_empty_filter_driver_name_refuses_without_running_driver() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let canary = fixture._dir.path().join("empty-filter-ran");
    let command = format!(
        "printf unsafe > {}; cat",
        util::sh_quote(canary.to_str().unwrap())
    );
    setup_git(&fixture.wt, &["config", "filter..clean", &command]);
    std::fs::write(fixture.wt.join(".gitattributes"), "tracked filter=\n").unwrap();
    std::fs::write(fixture.wt.join("tracked"), "would invoke clean\n").unwrap();

    let outcome = fixture.probe();
    assert!(
        matches!(&outcome, Err(Refusal::Unsafe(reason)) if reason.contains("filter")),
        "a tracked path selecting the empty-name driver must refuse: {:?}",
        outcome.err()
    );
    assert!(
        !canary.exists(),
        "a cleanup cleanliness probe must not execute filter code"
    );
}

#[test]
fn filter_attribute_lookup_ignores_ambient_literal_pathspecs() {
    let _isolation = TestIsolation::with_literal_pathspecs();
    let fixture = Fixture::new();
    let canary = fixture._dir.path().join("literal-filter-ran");
    let command = format!(
        "printf unsafe > {}; cat",
        util::sh_quote(canary.to_str().unwrap())
    );
    setup_git(&fixture.wt, &["config", "filter.private.clean", &command]);
    std::fs::write(
        fixture.wt.join(".gitattributes"),
        "tracked filter=private\n",
    )
    .unwrap();
    std::fs::write(fixture.wt.join("tracked"), "would invoke clean\n").unwrap();

    let outcome = fixture.probe();
    assert!(
        matches!(&outcome, Err(Refusal::Unsafe(reason)) if reason.contains("private")),
        "literal pathspec mode must not hide a selected filter: {:?}",
        outcome.err()
    );
    assert!(
        !canary.exists(),
        "a cleanup cleanliness probe must not execute filter code"
    );
}

/// THE-685: a filter driver only runs when a `filter=<name>` attribute selects
/// it. Refusing on configuration alone meant one machine-wide `git lfs install`
/// — which writes `filter.lfs.clean`/`.process` into `~/.gitconfig` — disabled
/// merged-worktree cleanup in EVERY repository, including repositories with no
/// LFS content and no `.gitattributes` at all.
#[test]
fn a_configured_but_unused_filter_driver_does_not_block_cleanup() {
    let _isolation = TestIsolation::new();

    // Configured exactly as `git lfs install` leaves it, but nothing selects it.
    let fixture = Fixture::new();
    let canary = fixture._dir.path().join("unused-filter-ran");
    let command = format!(
        "printf unsafe > {}; cat",
        util::sh_quote(canary.to_str().unwrap())
    );
    setup_git(&fixture.wt, &["config", "filter.lfs.clean", &command]);
    setup_git(&fixture.wt, &["config", "filter.lfs.process", &command]);
    assert!(
        fixture.probe().is_ok(),
        "a driver no tracked path selects must not block cleanup"
    );
    assert!(!canary.exists(), "the probe must not execute filter code");

    // Not covered here: an attribute that names an UNCONFIGURED driver. Any
    // `.gitattributes` would have to be committed to avoid tripping the
    // separate cleanliness refusal, and committing on the feature branch makes
    // it unmerged, which `Verified::probe` then refuses for an unrelated
    // reason. The case is safe by construction anyway — the check only ever
    // looks up drivers that are actually configured.
}

#[test]
fn branch_advanced_after_landing_or_during_cleanup_is_preserved() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    std::fs::write(fixture.wt.join("tracked"), "new committed work\n").unwrap();
    setup_git(&fixture.wt, &["add", "tracked"]);
    setup_git(&fixture.wt, &["commit", "-q", "-m", "not landed"]);
    assert!(fixture.probe().is_err());
    assert!(verified.remove().is_err());
    assert!(fixture.wt.exists());
    assert_eq!(
        std::fs::read_to_string(fixture.wt.join("tracked")).unwrap(),
        "new committed work\n"
    );
}

#[test]
fn final_validation_preserves_new_ignored_files_and_replaced_directory() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    std::fs::write(
        fixture.wt.join("ignored"),
        "appeared after first validation",
    )
    .unwrap();
    assert!(matches!(verified.remove(), Err(Refusal::Changed)));
    assert!(fixture.wt.join("ignored").exists());
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    let moved = fixture._dir.path().join("moved");
    std::fs::rename(&fixture.wt, &moved).unwrap();
    std::fs::create_dir(&fixture.wt).unwrap();
    std::fs::write(fixture.wt.join("keep"), "replacement").unwrap();
    assert!(verified.remove().is_err());
    assert!(moved.join("tracked").exists() && fixture.wt.join("keep").exists());
}

#[test]
fn tracked_work_appearing_after_admission_is_dirty_not_merely_changed() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    std::fs::write(fixture.wt.join("tracked"), "appeared after admission").unwrap();

    // `Dirty`, not `Changed`: the operator went back to this worktree and edited
    // it, which is the "edited since landing" fact, not a concurrency signal.
    // The distinction is what the sweep reports, so it must not blur.
    assert!(matches!(verified.remove(), Err(Refusal::Dirty)));
    assert!(fixture.wt.join("tracked").exists());
}

#[test]
fn ignored_work_appearing_after_the_last_guard_is_not_removed() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();

    let result = verified.remove_checked(&|| {
        std::fs::write(
            fixture.wt.join("ignored"),
            "appeared after final status check",
        )
        .map_err(|error| error.to_string())
    });

    assert!(matches!(result, Err(Refusal::Changed)), "{result:?}");
    assert!(fixture.wt.join("ignored").exists());
}

/// The status predicate is not the only thing protecting real work: plain
/// `git worktree remove` refuses a worktree with modified or untracked files,
/// and the sweep deliberately does not pass `--force`. That is the backstop for
/// the unavoidable window between the last status read and the removal, so it
/// must keep holding even if the predicate is ever wrong.
#[test]
fn removal_never_forces_so_git_independently_refuses_real_work() {
    let _isolation = TestIsolation::new();
    for (path, expected_kept) in [
        ("tracked", "edited user work"),
        ("untracked", "new user work"),
    ] {
        let fixture = Fixture::new();
        let verified = fixture.probe().unwrap();
        // Write the work only once the guard has run, i.e. past every check the
        // cleanup code performs. Only Git itself can still refuse here.
        let result = verified.remove_checked(&|| {
            std::fs::write(fixture.wt.join(path), expected_kept).map_err(|e| e.to_string())
        });
        assert!(result.is_err(), "{path}: {result:?}");
        assert_eq!(
            std::fs::read_to_string(fixture.wt.join(path)).unwrap(),
            expected_kept,
            "{path} must survive"
        );
        assert!(fixture.wt.exists(), "{path}: worktree must survive");
    }
}

#[test]
fn locked_worktree_busy_repository_and_symlink_alias_are_refused() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    let lock = util::try_lock_git_mutations(&fixture.root).unwrap();
    assert!(
        verified.remove().is_err(),
        "busy lock must refuse, never wait indefinitely"
    );
    drop(lock);
    setup_git(
        &fixture.root,
        &["worktree", "lock", fixture.wt.to_str().unwrap()],
    );
    assert!(fixture.probe().is_err());
    if crate::platform::test_symlink_supported() {
        let alias = fixture._dir.path().join("alias");
        crate::platform::test_symlink(&fixture.wt, &alias).unwrap();
        assert!(
            Verified::probe(
                &fixture.root,
                alias.to_str().unwrap(),
                "feature",
                "main",
                None
            )
            .is_err()
        );
    }
    assert!(fixture.wt.exists());
}

#[test]
fn symlinked_mutation_lock_and_revoked_final_guard_preserve_files() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    let refusal =
        verified.remove_checked(&|| Err("eligibility revoked immediately before removal".into()));
    assert!(
        matches!(refusal, Err(Refusal::Unsafe(reason)) if reason.contains("eligibility revoked"))
    );
    assert!(fixture.wt.join("tracked").exists());
    if crate::platform::test_symlink_supported() {
        let fixture = Fixture::new();
        let verified = fixture.probe().unwrap();
        let outside = fixture._dir.path().join("keep-lock-target");
        std::fs::write(&outside, "unchanged").unwrap();
        crate::platform::test_symlink(&outside, &verified.common.join("thegn-git.lock")).unwrap();
        assert!(verified.remove().is_err());
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "unchanged");
        assert!(fixture.wt.exists());
    }
}

#[test]
fn actual_no_force_removal_preserves_source_and_target_refs() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    verified.remove().unwrap();
    verified.verify_removed().unwrap();
    assert!(!fixture.wt.exists());
    assert!(fixture.root.join("tracked").exists());
    assert_eq!(
        oid(&fixture.root, "refs/heads/feature").unwrap(),
        verified.head
    );
    assert!(oid(&fixture.root, "refs/heads/main").is_ok());
}

#[test]
fn branch_recheckout_after_removal_is_kept() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    verified.remove().unwrap();
    let replacement = fixture._dir.path().join("new-checkout");
    setup_git(
        &fixture.root,
        &[
            "worktree",
            "add",
            "-q",
            replacement.to_str().unwrap(),
            "feature",
        ],
    );
    assert!(replacement.join("tracked").exists());
    assert!(oid(&fixture.root, "refs/heads/feature").is_ok());
}

#[test]
fn private_git_transaction_rejects_a_changed_target_oid() {
    let _isolation = TestIsolation::new();
    let fixture = Fixture::new();
    let verified = fixture.probe().unwrap();
    verified.remove().unwrap();
    let old_target = oid(&fixture.root, "refs/heads/main").unwrap();
    std::fs::write(fixture.root.join("tracked"), "target moved\n").unwrap();
    setup_git(&fixture.root, &["add", "tracked"]);
    setup_git(&fixture.root, &["commit", "-q", "-m", "target move"]);
    let transaction = format!(
        "start\nverify refs/heads/main {old_target}\ndelete refs/heads/feature {}\nprepare\ncommit\n",
        verified.head
    );
    assert!(git_input(&fixture.root, &["update-ref", "--stdin"], Some(transaction)).is_err());
    assert_eq!(
        oid(&fixture.root, "refs/heads/feature").unwrap(),
        verified.head
    );
}

#[path = "merge_cleanup_runtime_tests.rs"]
mod runtime;
