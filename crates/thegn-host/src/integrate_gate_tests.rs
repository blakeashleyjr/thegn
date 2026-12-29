use super::*;
use crate::integrate::{gate_tip, run_fold};
use std::cell::RefCell;
use std::time::{Duration, Instant};
use thegn_core::fold::Branch;

#[test]
fn post_leader_cancellation_keeps_the_gate_held_and_classified_as_cancelled() {
    let (verdict, keep) = capture_verdict_inner(
        crate::gate_capture::CaptureResult::CancelledPoisoned {
            reason: "descendant remained active".into(),
            log: String::new(),
        },
        false,
        true,
        false,
    );
    assert!(
        keep,
        "unresolved descendants must keep the workspace quarantined"
    );
    assert!(matches!(
        verdict,
        GateVerdict::Error {
            class: GateErrorClass::Cancelled,
            phase: GatePhase::Gate,
            ..
        }
    ));
}

#[test]
fn sealed_gates_use_the_private_workspace_even_with_default_reuse_settings() {
    let default = MergeQueueConfig::default();
    assert!(default.gate_reuse_worktree);
    let sealed = sealed_workspace_config(&default);
    assert!(!sealed.gate_reuse_worktree);
    assert!(sealed.gate_target_dir.is_empty());
}

#[cfg(unix)]
#[test]
fn reusable_gate_fallback_warning_renders_the_full_directory_error_chain() {
    use std::io::{self, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    let temporary = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temporary.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
    let metadata = std::fs::metadata(temporary.path()).unwrap();
    let requested = temporary.path().join("gate");
    let error = match Directory::open(&requested, Some(&requested))
        .context("gate state directory unavailable")
    {
        Err(error) => error,
        Ok(_) => panic!("unsafe ancestor was admitted"),
    };

    let capture = Capture(Arc::new(Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();

    tracing::subscriber::with_default(subscriber, || {
        warn_reusable_gate_admission_unavailable(temporary.path(), &error);
    });

    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("reused gate admission unavailable"),
        "log: {log}"
    );
    assert!(
        log.contains("gate state directory unavailable"),
        "log: {log}"
    );
    assert!(
        log.contains(&format!("path {:?}", temporary.path())),
        "log: {log}"
    );
    assert!(
        log.contains(&format!(
            "owner uid {}",
            std::os::unix::fs::MetadataExt::uid(&metadata)
        )),
        "log: {log}"
    );
    assert!(log.contains("mode 775"), "log: {log}");
}

#[test]
fn gate_checkout_uses_absolute_registration_paths_when_git_prefers_relative_paths() {
    if !crate::platform::gate_path::verified_workspace_supported() {
        // Verified workspaces are unsupported on this platform: skip.
        return;
    }
    let f = Fixture::new();
    git(&f.repo, &["config", "worktree.useRelativePaths", "true"]);

    // Verify that this Git honors the setting before testing the gate override.
    // Older Git silently ignores the unknown key, which would make a passing
    // gate a false positive for the regression.
    let baseline = f.root.path().join("relative-path-probe");
    let baseline_s = baseline.to_str().unwrap();
    git(
        &f.repo,
        &["worktree", "add", "--detach", baseline_s, &f.first],
    );
    let gitfile = std::fs::read_to_string(baseline.join(".git")).unwrap();
    let gitdir_value = gitfile.strip_prefix("gitdir: ").unwrap().trim();
    let admin = if Path::new(gitdir_value).is_absolute() {
        PathBuf::from(gitdir_value)
    } else {
        baseline.join(gitdir_value)
    };
    let backlink = std::fs::read_to_string(admin.join("gitdir")).unwrap();
    let relative_paths_written =
        !Path::new(gitdir_value).is_absolute() && !Path::new(backlink.trim()).is_absolute();
    git(&f.repo, &["worktree", "remove", "--force", baseline_s]);
    if !relative_paths_written {
        // The test Git ignored worktree.useRelativePaths=true: skip.
        return;
    }

    let mut config = f.config.clone();
    config.gate_reuse_worktree = false;

    let workspace = Workspace::prepare(&f.repo, &f.first, &config).unwrap();
    let gate_gitfile =
        std::fs::read_to_string(workspace.checkout.worktree.path().join(".git")).unwrap();
    let gate_gitdir = gate_gitfile.strip_prefix("gitdir: ").unwrap().trim();
    let gate_backlink = std::fs::read_to_string(Path::new(gate_gitdir).join("gitdir")).unwrap();
    assert!(Path::new(gate_gitdir).is_absolute());
    assert!(Path::new(gate_backlink.trim()).is_absolute());
    drop(workspace);

    assert!(matches!(
        gate_tip(&f.repo, &f.first, &config).unwrap(),
        GateVerdict::Passed
    ));
}

#[test]
fn failed_native_prepare_records_the_registered_worktree_for_quarantine() {
    let f = Fixture::new();
    let result = NativeWorkspace::prepare_with(&f.repo, &f.first, |_repo, _parent, _worktree| {
        Err(anyhow::anyhow!("injected native preparation failure"))
    });
    assert!(matches!(
        result,
        Err(error) if error.to_string().contains("injected native preparation failure")
    ));
    let (canonical_worktree, reason) = poisoned_gate_workspaces()
        .into_iter()
        .find(|(_, reason)| reason.contains("injected native preparation failure"))
        .expect("failed preparation path must be quarantined");
    assert!(reason.contains("after worktree registration"));
    let registrations = git(&f.repo, &["worktree", "list", "--porcelain"]);
    assert!(registrations.lines().any(|line| {
        line.strip_prefix("worktree ")
            .is_some_and(|path| Path::new(path) == canonical_worktree.as_path())
    }));
    assert!(poisoned_gate_workspaces().iter().any(|(path, reason)| {
        path == &canonical_worktree && reason.contains("injected native preparation failure")
    }));
    assert!(
        crate::integrate::gate_quarantines()
            .iter()
            .any(|(path, reason)| {
                path == &canonical_worktree
                    && reason.contains("injected native preparation failure")
            })
    );
    let canonical_worktree_s = canonical_worktree.to_str().unwrap();
    git(
        &f.repo,
        &["worktree", "remove", "--force", canonical_worktree_s],
    );
    std::fs::remove_dir_all(canonical_worktree.parent().unwrap()).unwrap();
}

#[test]
#[expect(clippy::disallowed_methods)]
fn replacement_refs_never_change_gate_materialization_or_inherited_git_view() {
    fn assert_explicit_no_replace(command: &std::process::Command) {
        // get_envs reports explicit assignments, not the parent's inherited
        // environment. A native parent already setting 1 cannot mask deletion
        // of either production setter.
        let assignment = command
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new("GIT_NO_REPLACE_OBJECTS"))
            .map(|(_, value)| value);
        assert_eq!(assignment, Some(Some(std::ffi::OsStr::new("1"))));
    }
    let f = Fixture::new();
    assert_explicit_no_replace(&gate_git(&f.repo));
    if !f.supported_or_refused() {
        return;
    }
    git(&f.repo, &["replace", &f.first, &f.second]);
    // A full native gate itself exports the corrected environment. Explicitly
    // enable replacements for this private counterexample only, not globally.
    let replaced = util::git_cmd(&f.repo)
        .env_remove("GIT_NO_REPLACE_OBJECTS")
        .args(["show", &format!("{}:value", f.first)])
        .output()
        .unwrap();
    assert!(replaced.status.success());
    assert_eq!(replaced.stdout, b"two\n");
    let replacement = git(
        &f.repo,
        &["rev-parse", &format!("refs/replace/{}", f.first)],
    );
    assert_eq!(replacement, f.second);
    let refs = git(&f.repo, &["show-ref"]);
    let config = std::fs::read(f.repo.join(".git/config")).unwrap();
    for reuse in [true, true, false] {
        let mut gate = f.config.clone();
        gate.gate_reuse_worktree = reuse;
        gate.gate_setup_command = "test \"$GIT_NO_REPLACE_OBJECTS\" = 1 && test \"$(git show \"$THEGN_GATE_OID:value\")\" = one && test \"$(cat value)\" = one".into();
        gate.gate_command = "test \"$GIT_NO_REPLACE_OBJECTS\" = 1 && test \"$(git rev-parse HEAD)\" = \"$THEGN_GATE_OID\" && test \"$(git show HEAD:value)\" = one && test \"$(cat value)\" = one && test ! -e setup-proof".into();
        assert!(matches!(
            gate_tip(&f.repo, &f.first, &gate).unwrap(),
            GateVerdict::Passed
        ));
        assert_eq!(git(&f.repo, &["show-ref"]), refs);
        assert_eq!(std::fs::read(f.repo.join(".git/config")).unwrap(), config);
        assert_eq!(
            git(
                &f.repo,
                &["rev-parse", &format!("refs/replace/{}", f.first)]
            ),
            replacement
        );
    }
    let workspace = f.prepare(&f.first);
    for command in ["printf setup", "printf gate"] {
        let (command, _, _, _) = workspace.command_for(command).unwrap();
        assert_explicit_no_replace(&command);
    }
}

#[test]
fn materialization_record_parser_is_conservative_and_nul_framed() {
    for key in [
        "core.sparsecheckout",
        "core.sparsecheckoutcone",
        "index.sparse",
    ] {
        for value in ["false", "FALSE", "no", "off", "0", ""] {
            admit_config(format!("{key}\n{value}\0").as_bytes()).unwrap();
        }
        for value in ["true", "1", "yes", "on", "unexpected", "-1"] {
            assert!(admit_config(format!("{key}\n{value}\0").as_bytes()).is_err());
        }
        assert!(admit_config(format!("{key}\0").as_bytes()).is_err());
    }
    for suffix in ["clean", "smudge", "process"] {
        admit_config(format!("filter.Private.{suffix}\n\0").as_bytes()).unwrap();
    }
    admit_config(b"user.name\nordinary Unicode \xc3\xa9\0filter.x.required\ntrue\0").unwrap();
    assert!(admit_config(b"core.sparsecheckout\nfalse").is_err());
    admit_index(b"H ordinary\0H path\nwith newline\0").unwrap();
    for record in [
        b"S value\0".as_slice(),
        b"s value\0",
        b"h value\0",
        b"M value\0",
        b"H value",
        b"\0",
    ] {
        assert!(admit_index(record).is_err());
    }
}

fn assert_materialization_refusal_unchanged(f: &Fixture, admin: &Path, reason: &str) {
    let refs = git(&f.repo, &["show-ref"]);
    let paths = [
        admin.join("HEAD"),
        admin.join("index"),
        f.wt().join("value"),
        f.wt().join(".git"),
    ];
    let before: Vec<_> = paths
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    let mut config = f.config.clone();
    config.gate_command = "printf ran > gate-must-not-run".into();
    config.gate_setup_command = "printf ran > setup-must-not-run".into();
    let verdict = gate_tip(&f.repo, &f.first, &config).unwrap();
    assert!(matches!(verdict, GateVerdict::Error { log, .. } if log.contains(reason)));
    assert_eq!(git(&f.repo, &["show-ref"]), refs);
    for (path, bytes) in paths.iter().zip(before) {
        assert_eq!(
            std::fs::read(path).unwrap(),
            bytes,
            "mutated {}",
            path.display()
        );
    }
    assert!(!f.wt().join("gate-must-not-run").exists());
    assert!(!f.wt().join("setup-must-not-run").exists());
}

#[test]
fn same_oid_stale_skip_worktree_and_assume_unchanged_are_held_without_repair() {
    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let f = Fixture::new();
        if !f.supported_or_refused() {
            return;
        }
        let workspace = f.prepare(&f.first);
        let admin = workspace.checkout.admin.path().to_owned();
        drop(workspace);
        git(&f.wt(), &["update-index", flag, "value"]);
        std::fs::write(f.wt().join("value"), "stale private bytes\n").unwrap();
        if flag == "--skip-worktree" {
            // Actual Git counterexample: force-checkout of the same OID is
            // successful without restoring the hidden tracked file's bytes.
            git(&f.wt(), &["checkout", "--detach", "--force", &f.first]);
            assert_eq!(
                std::fs::read(f.wt().join("value")).unwrap(),
                b"stale private bytes\n"
            );
        }
        assert_materialization_refusal_unchanged(&f, &admin, "Git index state");
    }
}

#[test]
fn sparse_worktree_configuration_is_held_without_index_or_content_mutation() {
    for key in [
        "core.sparseCheckout",
        "core.sparseCheckoutCone",
        "index.sparse",
    ] {
        let f = Fixture::new();
        if !f.supported_or_refused() {
            return;
        }
        let workspace = f.prepare(&f.first);
        let admin = workspace.checkout.admin.path().to_owned();
        drop(workspace);
        git(&f.repo, &["config", "extensions.worktreeConfig", "true"]);
        git(&f.wt(), &["config", "--worktree", key, "true"]);
        let config = std::fs::read(admin.join("config.worktree")).unwrap();
        assert_materialization_refusal_unchanged(&f, &admin, "sparse Git configuration");
        assert_eq!(
            std::fs::read(admin.join("config.worktree")).unwrap(),
            config
        );
    }
}

fn private_script(f: &Fixture, name: &str, contents: &str) -> String {
    let path = f.root.path().join(name);
    std::fs::write(&path, contents).unwrap();
    format!("sh {}", util::sh_quote(path.to_str().unwrap()))
}

fn materialization_directories(f: &Fixture) -> Vec<PathBuf> {
    let mut paths: Vec<_> = std::fs::read_dir(gate_base_for_repo(&f.repo))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("materialize-")
        })
        .collect();
    paths.sort();
    paths
}

#[test]
fn unused_configured_filters_are_preserved_without_execution() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let marker = f.root.path().join("unused-filter-marker");
    let command = private_script(
        &f,
        "unused-filter.sh",
        &format!(
            "printf unexpected >> {}\nexit 91\n",
            util::sh_quote(marker.to_str().unwrap())
        ),
    );
    for suffix in ["clean", "smudge", "process"] {
        git(
            &f.repo,
            &["config", &format!("filter.unused.{suffix}"), &command],
        );
    }
    let config = std::fs::read(f.repo.join(".git/config")).unwrap();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &f.config).unwrap(),
        GateVerdict::Passed
    ));
    assert!(!marker.exists());
    assert_eq!(std::fs::read(f.repo.join(".git/config")).unwrap(), config);
    assert!(materialization_directories(&f).is_empty());
}

#[test]
fn used_filter_runs_only_during_materialization_and_preserves_real_index() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let mut workspace = f.prepare(&f.first);
    let marker = f.root.path().join("smudge-marker");
    std::fs::write(&marker, "").unwrap();
    let command = private_script(
        &f,
        "smudge.sh",
        &format!(
            "printf 'smudge\\n' >> {}\nprintf 'SMUDGED:'\ncat\n",
            util::sh_quote(marker.to_str().unwrap())
        ),
    );
    git(&f.repo, &["config", "filter.canary.smudge", &command]);
    git(&f.repo, &["config", "filter.canary.required", "true"]);
    std::fs::write(f.wt().join(".gitattributes"), "value filter=canary\n").unwrap();
    let config = std::fs::read(f.repo.join(".git/config")).unwrap();
    let index = std::fs::read(workspace.checkout.admin.path().join("index")).unwrap();
    let refs = git(&f.repo, &["show-ref"]);
    for attempt in 1..=2 {
        std::fs::write(f.wt().join("value"), "stale private bytes\n").unwrap();
        workspace.verify().unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "smudge\n".repeat(attempt - 1)
        );
        workspace = workspace
            .materialize(&AtomicBool::new(false), wait_materialization_child)
            .unwrap();
        assert_eq!(
            std::fs::read(f.wt().join("value")).unwrap(),
            b"SMUDGED:one\n"
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "smudge\n".repeat(attempt)
        );
        assert_eq!(
            std::fs::read(workspace.checkout.admin.path().join("index")).unwrap(),
            index
        );
        assert!(materialization_directories(&f).is_empty());
    }
    assert_eq!(git(&f.repo, &["show-ref"]), refs);
    assert_eq!(std::fs::read(f.repo.join(".git/config")).unwrap(), config);
    drop(workspace);
    std::fs::write(&marker, "").unwrap();
    // Reused gates now clean untracked files before materialization, so the
    // filter attribute must be part of the candidate tree to affect checkout.
    std::fs::write(f.repo.join(".gitattributes"), "value filter=canary\n").unwrap();
    git(
        &f.repo,
        &["-c", "filter.canary.clean=cat", "add", ".gitattributes"],
    );
    git(
        &f.repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "filter.canary.clean=cat",
            "commit",
            "-m",
            "filter attribute",
        ],
    );
    let oid = git(&f.repo, &["rev-parse", "HEAD"]);
    let mut gate = f.config.clone();
    gate.gate_command = "test \"$(cat value)\" = SMUDGED:one".into();
    assert!(matches!(
        gate_tip(&f.repo, &oid, &gate).unwrap(),
        GateVerdict::Passed
    ));
}

#[test]
fn tracked_snapshot_uses_materialized_bytes_without_running_filters() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let marker = f.root.path().join("smudge-marker");
    std::fs::write(&marker, "").unwrap();
    let command = private_script(
        &f,
        "smudge.sh",
        &format!(
            "printf 'smudge\\n' >> {}\nprintf 'SMUDGED:'\ncat\n",
            util::sh_quote(marker.to_str().unwrap())
        ),
    );
    git(&f.repo, &["config", "filter.canary.smudge", &command]);
    git(&f.repo, &["config", "filter.canary.required", "true"]);
    std::fs::write(f.repo.join(".gitattributes"), "value filter=canary\n").unwrap();
    git(
        &f.repo,
        &["-c", "filter.canary.clean=cat", "add", ".gitattributes"],
    );
    git(
        &f.repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "filter.canary.clean=cat",
            "commit",
            "-m",
            "filter attribute",
        ],
    );
    let oid = git(&f.repo, &["rev-parse", "HEAD"]);

    let workspace = f.prepare(&oid);
    let after_materialization = std::fs::read_to_string(&marker).unwrap();
    workspace.verify_snapshot().unwrap();
    workspace.verify_snapshot().unwrap();
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        after_materialization
    );
}

#[test]
fn native_gate_command_rewriting_tracked_file_is_rejected_by_snapshot() {
    let f = Fixture::new();
    if !posix_shell_gate_only() {
        return;
    }
    let workspace = NativeWorkspace::prepare(&f.repo, &f.first, &f.config).unwrap();
    let (output, _) = workspace.spawn("printf rewritten > value", 10).unwrap();
    assert!(matches!(
        output,
        crate::gate_capture::CaptureResult::Completed { status, .. } if status.success()
    ));
    let error = workspace.verify_snapshot().unwrap_err().to_string();
    assert!(error.contains("gate changed 1 tracked file(s) under test: \"value\""));
    workspace.cleanup().unwrap();
}

#[test]
fn native_isolated_snapshot_error_records_quarantine_for_retained_workspace() {
    let f = Fixture::new();
    if !posix_shell_gate_only() {
        return;
    }
    let mut config = f.config.clone();
    config.gate_setup_command = String::new();
    config.gate_command = "printf rewritten > value".into();
    let error = run_native_isolated(&f.repo, &f.first, &config, GateExec::Host)
        .unwrap_err()
        .to_string();
    let quarantines = poisoned_gate_workspaces();
    let (workspace, reason) = quarantines
        .iter()
        .find(|(_, reason)| reason.contains("tracked file(s) under test"))
        .unwrap_or_else(|| panic!("retained native gate was not quarantined: {quarantines:?}"));
    f.own_temp_parent(workspace.parent().unwrap());
    assert!(error.contains("tracked file(s) under test"), "{error}");
    assert!(workspace.ends_with("wt"), "{}", workspace.display());
    assert!(workspace.exists(), "{reason}");
}

#[test]
fn native_gate_unchanged_tracked_tree_passes_snapshot() {
    let f = Fixture::new();
    if !posix_shell_gate_only() {
        return;
    }
    let workspace = NativeWorkspace::prepare(&f.repo, &f.first, &f.config).unwrap();
    let (output, _) = workspace.spawn("test \"$(cat value)\" = one", 10).unwrap();
    assert!(matches!(
        output,
        crate::gate_capture::CaptureResult::Completed { status, .. } if status.success()
    ));
    workspace.verify_snapshot().unwrap();
    workspace.cleanup().unwrap();
}

#[test]
fn workspace_input_check_walks_the_worktree_once_and_sees_untracked_and_ignored() {
    let f = Fixture::new();
    let mut calls = 0;
    let mut counted = |root: &Path, args: &[&str]| {
        calls += 1;
        probe(root, args)
    };
    verify_no_workspace_inputs_with(&f.repo, &mut counted).unwrap();
    assert_eq!(calls, 1, "a clean worktree must cost one ls-files walk");

    std::fs::create_dir_all(f.repo.join(".git/info")).unwrap();
    std::fs::write(f.repo.join(".git/info/exclude"), "/cache\n").unwrap();
    std::fs::write(f.repo.join("cache"), "warm").unwrap();
    let error = verify_no_workspace_inputs_with(&f.repo, probe).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("untracked or ignored workspace inputs"),
        "ignored input must be refused: {error:#}"
    );
    std::fs::remove_file(f.repo.join("cache")).unwrap();

    std::fs::write(f.repo.join("stray"), "new").unwrap();
    let error = verify_no_workspace_inputs_with(&f.repo, probe).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("untracked or ignored workspace inputs"),
        "untracked input must be refused: {error:#}"
    );
}

#[test]
fn native_gate_ignored_file_write_does_not_fail_snapshot() {
    let f = Fixture::new();
    if !posix_shell_gate_only() {
        return;
    }
    std::fs::create_dir_all(f.repo.join(".git/info")).unwrap();
    std::fs::write(f.repo.join(".git/info/exclude"), "/cache\n").unwrap();
    let workspace = NativeWorkspace::prepare(&f.repo, &f.first, &f.config).unwrap();
    let (output, _) = workspace.spawn("printf warm-cache > cache", 10).unwrap();
    assert!(matches!(
        output,
        crate::gate_capture::CaptureResult::Completed { status, .. } if status.success()
    ));
    workspace.verify_snapshot().unwrap();
    workspace.cleanup().unwrap();
}

#[test]
fn required_filter_failure_is_static_infrastructure_and_retains_private_index() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    let admin = workspace.checkout.admin.path().to_owned();
    let index = std::fs::read(admin.join("index")).unwrap();
    std::fs::write(f.wt().join(".gitattributes"), "value filter=canary\n").unwrap();
    let command = private_script(
        &f,
        "failed-smudge.sh",
        "printf 'private-secret-marker' >&2\nexit 42\n",
    );
    git(&f.repo, &["config", "filter.canary.smudge", &command]);
    git(&f.repo, &["config", "filter.canary.required", "true"]);
    let config = std::fs::read(f.repo.join(".git/config")).unwrap();
    let poison = AtomicBool::new(false);
    let error = workspace
        .materialize(&poison, wait_materialization_child)
        .err()
        .unwrap()
        .to_string();
    assert_eq!(
        error,
        "gate materialization command failed; private state retained"
    );
    assert!(!error.contains("private-secret-marker"));
    assert!(
        !poison.load(Ordering::Acquire),
        "a reaped nonzero child is not unknown ownership"
    );
    let held = materialization_directories(&f);
    assert_eq!(held.len(), 1);
    assert!(held[0].join("index").is_file());
    assert_eq!(std::fs::read(admin.join("index")).unwrap(), index);
    assert_eq!(std::fs::read(f.repo.join(".git/config")).unwrap(), config);
    Lock::acquire(&gate_base_for_repo(&f.repo).join("wt.lock")).unwrap();
}

#[test]
fn unknown_wait_retains_whole_lease_and_poison_refuses_reuse_and_throwaway() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    fn reaped_but_reports_unknown(
        child: &mut std::process::Child,
    ) -> std::io::Result<std::process::ExitStatus> {
        // Fault injection exercises unknown-result ownership without leaving an
        // actually live child/zombie in the test process. Production uses wait.
        wait_materialization_child(child)?;
        Err(std::io::Error::other("injected unknown wait"))
    }
    let workspace = f.prepare(&f.first);
    let poison = AtomicBool::new(false);
    let error = workspace
        .materialize(&poison, reaped_but_reports_unknown)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("wait ownership unknown"));
    assert!(poison.load(Ordering::Acquire));
    let held = materialization_directories(&f);
    assert_eq!(held.len(), 1);
    assert!(
        held[0].join("index").is_file(),
        "unknown state was not recursively removed"
    );
    let lock_error = Lock::acquire(&gate_base_for_repo(&f.repo).join("wt.lock"))
        .err()
        .unwrap();
    assert_eq!(lock_error.kind(), std::io::ErrorKind::WouldBlock);
    let refs = git(&f.repo, &["show-ref"]);
    for reuse in [true, false] {
        let mut config = f.config.clone();
        config.gate_reuse_worktree = reuse;
        let error = Workspace::prepare_with(
            &f.repo,
            &f.second,
            &config,
            &poison,
            wait_materialization_child,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("wait ownership unknown"));
        assert_eq!(materialization_directories(&f), held);
        assert_eq!(git(&f.repo, &["show-ref"]), refs);
    }
}

#[test]
fn private_index_cleanup_refuses_replacement_and_never_recurses() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    let mut index = FreshIndex::new(&workspace.parent).unwrap();
    std::fs::write(&index.path, "private original").unwrap();
    index.file = Some(Regular::open_existing(&index.path).unwrap());
    let parent = index.parent.path().to_owned();
    std::fs::rename(&index.path, parent.join("preserved-original")).unwrap();
    std::fs::write(&index.path, "replacement").unwrap();
    assert!(index.cleanup().is_err());
    assert_eq!(std::fs::read(parent.join("index")).unwrap(), b"replacement");
    assert_eq!(
        std::fs::read(parent.join("preserved-original")).unwrap(),
        b"private original"
    );
    let mut index = FreshIndex::new(&workspace.parent).unwrap();
    std::fs::write(&index.path, "owned").unwrap();
    index.file = Some(Regular::open_existing(&index.path).unwrap());
    let parent = index.parent.path().to_owned();
    std::fs::write(parent.join("unexpected-note"), "keep me").unwrap();
    assert!(index.cleanup().is_err());
    assert_eq!(
        std::fs::read(parent.join("unexpected-note")).unwrap(),
        b"keep me"
    );
}

#[test]
#[expect(clippy::disallowed_methods)]
fn fresh_indexes_restore_stale_stat_monitor_modes_links_and_missing_files() {
    for mode in ["default-stat", "weak-stat", "fsmonitor"] {
        let f = Fixture::new();
        if !f.supported_or_refused() {
            return;
        }
        let outside = f.root.path().join("outside-sentinel");
        std::fs::write(&outside, "outside unchanged\n").unwrap();
        crate::platform::symlink_file_for_test(&outside, &f.repo.join("link")).unwrap();
        std::fs::write(f.repo.join("executable"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(f.repo.join("deleted"), "restore missing tracked file\n").unwrap();
        git(&f.repo, &["add", "link", "executable", "deleted"]);
        git(&f.repo, &["update-index", "--chmod=+x", "executable"]);
        git(&f.repo, &["commit", "-qm", "materialization entries"]);
        let oid = git(&f.repo, &["rev-parse", "HEAD"]);
        if mode == "weak-stat" {
            git(&f.repo, &["config", "core.trustctime", "false"]);
            git(&f.repo, &["config", "core.checkstat", "minimal"]);
        }
        let mut workspace = Workspace::prepare(&f.repo, &oid, &f.config).unwrap();
        std::fs::create_dir_all(f.repo.join(".git/info")).unwrap();
        std::fs::write(f.repo.join(".git/info/exclude"), "/ignored-cache\n").unwrap();
        std::fs::write(f.wt().join("ignored-cache"), "warm ignored cache\n").unwrap();
        std::fs::write(f.wt().join("untracked-notes"), "keep untracked notes\n").unwrap();
        assert_eq!(
            git(&f.wt(), &["check-ignore", "ignored-cache"]),
            "ignored-cache"
        );
        let value = f.wt().join("value");
        let past = std::time::UNIX_EPOCH + Duration::from_secs(946_684_800);
        std::fs::File::options()
            .write(true)
            .open(&value)
            .unwrap()
            .set_modified(past)
            .unwrap();
        git(&f.wt(), &["update-index", "--refresh"]);
        let monitor_marker = f.root.path().join("monitor-marker");
        std::fs::write(&monitor_marker, "").unwrap();
        if mode == "fsmonitor" {
            let monitor = private_script(
                &f,
                "monitor.sh",
                &format!(
                    "printf 'monitor\\n' >> {}\nprintf 'private-token\\000'\n",
                    util::sh_quote(monitor_marker.to_str().unwrap())
                ),
            );
            git(&f.repo, &["config", "core.fsmonitor", &monitor]);
            git(&f.repo, &["config", "core.fsmonitorHookVersion", "2"]);
            git(&f.wt(), &["update-index", "--fsmonitor"]);
            git(&f.wt(), &["update-index", "--fsmonitor-valid", "value"]);
        }
        let config = std::fs::read(f.repo.join(".git/config")).unwrap();
        let refs = git(&f.repo, &["show-ref"]);
        for _attempt in 0..2 {
            std::fs::write(&value, "bad\n").unwrap(); // same byte length as one\n
            std::fs::File::options()
                .write(true)
                .open(&value)
                .unwrap()
                .set_modified(past)
                .unwrap();
            assert_eq!(std::fs::metadata(&value).unwrap().modified().unwrap(), past);
            std::fs::remove_file(f.wt().join("link")).unwrap();
            crate::platform::symlink_file_for_test(
                &f.root.path().join("unused-target"),
                &f.wt().join("link"),
            )
            .unwrap();
            std::fs::remove_file(f.wt().join("executable")).unwrap();
            std::fs::write(f.wt().join("executable"), "stale nonexecutable\n").unwrap();
            std::fs::remove_file(f.wt().join("deleted")).unwrap();
            let index = std::fs::read(workspace.checkout.admin.path().join("index")).unwrap();
            let marker = std::fs::read(&monitor_marker).unwrap();
            let tags = probe(&f.wt(), &["ls-files", "--cached", "-v", "-z"]).unwrap();
            assert!(
                tags.split(|byte| *byte == 0)
                    .any(|entry| entry == b"H value"),
                "ordinary tag alone does not prove current bytes"
            );
            workspace.verify().unwrap();
            assert_eq!(std::fs::read(&value).unwrap(), b"bad\n");
            assert_eq!(
                std::fs::read(workspace.checkout.admin.path().join("index")).unwrap(),
                index
            );
            workspace = workspace
                .materialize(&AtomicBool::new(false), wait_materialization_child)
                .unwrap();
            assert_eq!(std::fs::read(&value).unwrap(), b"one\n");
            assert_ne!(std::fs::metadata(&value).unwrap().modified().unwrap(), past);
            assert_eq!(std::fs::read_link(f.wt().join("link")).unwrap(), outside);
            assert_eq!(std::fs::read(&outside).unwrap(), b"outside unchanged\n");
            assert_eq!(
                std::fs::read(f.wt().join("executable")).unwrap(),
                b"#!/bin/sh\nexit 0\n"
            );
            assert!(
                std::process::Command::new(f.wt().join("executable"))
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(
                std::fs::read(f.wt().join("deleted")).unwrap(),
                b"restore missing tracked file\n"
            );
            assert_eq!(
                std::fs::read(f.wt().join("ignored-cache")).unwrap(),
                b"warm ignored cache\n"
            );
            assert_eq!(
                std::fs::read(f.wt().join("untracked-notes")).unwrap(),
                b"keep untracked notes\n"
            );
            assert_eq!(
                std::fs::read(workspace.checkout.admin.path().join("index")).unwrap(),
                index
            );
            assert_eq!(
                std::fs::read(&monitor_marker).unwrap(),
                marker,
                "admission/materialization must not invoke fsmonitor"
            );
            assert_eq!(git(&f.repo, &["show-ref"]), refs);
            assert_eq!(std::fs::read(f.repo.join(".git/config")).unwrap(), config);
            assert!(materialization_directories(&f).is_empty());
        }
        drop(workspace);
        std::fs::write(&value, "bad\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&value)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let marker = std::fs::read(&monitor_marker).unwrap();
        let mut gate = f.config.clone();
        gate.gate_command = "test \"$(cat value)\" = one".into();
        assert!(matches!(
            gate_tip(&f.repo, &oid, &gate).unwrap(),
            GateVerdict::Passed
        ));
        assert_eq!(std::fs::read(&monitor_marker).unwrap(), marker);
    }
}

#[test]
fn oversized_configuration_probe_holds_without_echoing_values_or_mutating_checkout() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    let admin = workspace.checkout.admin.path().to_owned();
    drop(workspace);
    let config_path = f.repo.join(".git/config");
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[privatecanary]\nvalue = ");
    config.push_str(&"secret-canary".repeat(200_000));
    config.push('\n');
    std::fs::write(&config_path, &config).unwrap();
    assert_materialization_refusal_unchanged(&f, &admin, "read-only Git probe unavailable");
    let log = f.assert_error(&f.first);
    assert!(!log.contains("secret-canary"));
    assert!(log.len() < 1000);
    assert_eq!(std::fs::read_to_string(config_path).unwrap(), config);
}

struct Fixture {
    _env: crate::testenv::EnvVarGuard,
    root: tempfile::TempDir,
    owned_temp_parents: RefCell<Vec<PathBuf>>,
    repo: PathBuf,
    first: String,
    second: String,
    config: MergeQueueConfig,
}

#[expect(clippy::disallowed_methods)]
fn git(path: &Path, args: &[&str]) -> String {
    let output = util::git_cmd(path).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("thegn-gate-test-")
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
            .unwrap();
        let state = root.path().join("state");
        let global = root.path().join("gitconfig");
        let template = root.path().join("template");
        std::fs::write(&global, "").unwrap();
        std::fs::create_dir(&template).unwrap();
        let _env = crate::testenv::EnvVarGuard::set(&[
            ("XDG_STATE_HOME", state.to_str().unwrap()),
            (
                "XDG_CONFIG_HOME",
                root.path().join("config").to_str().unwrap(),
            ),
            ("LOCALAPPDATA", state.to_str().unwrap()),
            ("THEGN_PROFILE", ""),
            ("THEGN_DIR", root.path().to_str().unwrap()),
            ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "0"),
            ("GIT_CONFIG_PARAMETERS", ""),
            ("GIT_TEMPLATE_DIR", template.to_str().unwrap()),
            ("SHELL", "/bin/sh"),
        ]);
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Private Gate"]);
        git(&repo, &["config", "user.email", "private@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        git(
            &repo,
            &["config", "core.hooksPath", template.to_str().unwrap()],
        );
        std::fs::write(repo.join("value"), "one\n").unwrap();
        git(&repo, &["add", "value"]);
        git(&repo, &["commit", "-qm", "first"]);
        let first = git(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("value"), "two\n").unwrap();
        git(&repo, &["commit", "-qam", "second"]);
        let second = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["branch", "candidate"]);
        git(&repo, &["reset", "--hard", &first]);
        let config = MergeQueueConfig {
            gate_sandbox: thegn_core::config::GateSandbox::Off,
            gate_command: "test \"$(git rev-parse HEAD)\" = \"$THEGN_GATE_OID\"".into(),
            gate_setup_command: String::new(),
            gate_reuse_worktree: true,
            gate_on: true,
            sign_commits: false,
            ..Default::default()
        };
        Self {
            _env,
            root,
            owned_temp_parents: RefCell::new(Vec::new()),
            repo,
            first,
            second,
            config,
        }
    }

    fn own_temp_parent(&self, path: &Path) {
        self.owned_temp_parents.borrow_mut().push(path.to_owned());
    }

    fn supported_or_refused(&self) -> bool {
        if thegn_core::sandbox_backend::host_os() != thegn_core::sandbox_backend::HostOs::Windows {
            return true;
        }
        let before = git(&self.repo, &["rev-parse", "HEAD"]);
        let mut config = self.config.clone();
        config.gate_command = match thegn_core::shellinv::flavor_of(&thegn_core::util::shell()) {
            thegn_core::shellinv::ShellFlavor::Cmd => "exit /b 0".into(),
            _ => "exit 0".into(),
        };
        assert!(matches!(
            gate_tip(&self.repo, &self.first, &config).unwrap(),
            GateVerdict::Passed
        ));
        assert_eq!(git(&self.repo, &["rev-parse", "HEAD"]), before);
        assert!(
            !gate_base_for_repo(&self.repo).exists(),
            "Windows isolation must not create the Unix-only reused state root"
        );
        false
    }

    fn prepare(&self, oid: &str) -> Workspace {
        Workspace::prepare(&self.repo, oid, &self.config).unwrap()
    }
    fn wt(&self) -> PathBuf {
        gate_base_for_repo(&self.repo).join("wt")
    }
    fn assert_error(&self, oid: &str) -> String {
        match gate_tip(&self.repo, oid, &self.config).unwrap() {
            GateVerdict::Error { log, .. } => log,
            other => panic!("expected infrastructure refusal: {other:?}"),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for path in self.owned_temp_parents.get_mut().drain(..) {
            if let Err(error) = std::fs::remove_dir_all(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "failed to clean retained native gate fixture"
                );
            }
        }
    }
}

#[test]
fn reused_gate_requires_lock_and_cleans_ignored_artifacts_on_admission() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let held = f.prepare(&f.first);
    std::fs::create_dir_all(f.repo.join(".git/info")).unwrap();
    std::fs::create_dir_all(f.repo.join(".git/info")).unwrap();
    std::fs::write(f.repo.join(".git/info/exclude"), "/artifact\n").unwrap();
    std::fs::write(f.wt().join("artifact"), "warm cache").unwrap();
    assert_eq!(git(&f.wt(), &["check-ignore", "artifact"]), "artifact");
    let start = Instant::now();
    assert!(gate_tip(&f.repo, &f.second, &f.config).unwrap().passed());
    assert!(
        start.elapsed() < Duration::from_secs(60),
        "isolated gate took {:?}",
        start.elapsed()
    );
    assert_eq!(git(&f.wt(), &["rev-parse", "HEAD"]), f.first);
    drop(held);
    assert!(gate_tip(&f.repo, &f.second, &f.config).unwrap().passed());
    assert!(!f.wt().join("artifact").exists());
}

#[test]
fn reused_gate_removes_stale_untracked_files_from_a_prior_candidate() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let mut first = f.config.clone();
    first.gate_command = "true".into();
    assert!(gate_tip(&f.repo, &f.first, &first).unwrap().passed());
    std::fs::write(f.wt().join("stale.txt"), "stale").unwrap();
    assert!(f.wt().join("stale.txt").exists());

    let second = MergeQueueConfig {
        gate_command: "test ! -e stale.txt".into(),
        ..f.config.clone()
    };
    assert!(gate_tip(&f.repo, &f.second, &second).unwrap().passed());
    assert!(!f.wt().join("stale.txt").exists());
}

#[test]
fn reused_gate_removes_ignored_artifacts_from_a_prior_candidate() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    std::fs::create_dir_all(f.repo.join(".git/info")).unwrap();
    std::fs::write(f.repo.join(".git/info/exclude"), "/artifact\n").unwrap();
    let first = MergeQueueConfig {
        gate_command: "true".into(),
        ..f.config.clone()
    };
    assert!(gate_tip(&f.repo, &f.first, &first).unwrap().passed());
    // Simulate ignored state left by an interrupted prior invocation.
    std::fs::write(f.wt().join("artifact"), "warm").unwrap();

    let second = MergeQueueConfig {
        gate_command: "test ! -e stale.txt && test ! -e artifact".into(),
        ..f.config.clone()
    };
    assert!(gate_tip(&f.repo, &f.second, &second).unwrap().passed());
    assert!(!f.wt().join("stale.txt").exists());
    assert!(!f.wt().join("artifact").exists());
}

#[test]
fn setup_that_creates_an_undeclared_workspace_input_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let config = MergeQueueConfig {
        gate_setup_command: "printf generated > generated-input".into(),
        gate_command: "printf ran > gate-ran".into(),
        ..f.config.clone()
    };
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &config).unwrap(),
        GateVerdict::Error { log, .. } if log.contains("untracked or ignored workspace inputs")
    ));
    assert!(!f.wt().join("gate-ran").exists());
}

#[test]
fn lock_acquisition_failure_isolates_without_touching_reused_worktree() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let base = gate_base_for_repo(&f.repo);
    std::fs::create_dir_all(&base).unwrap();
    // A directory at the sidecar path deterministically makes lock admission
    // fail before the reused `wt` is inspected or mutated.
    std::fs::create_dir(base.join("wt.lock")).unwrap();
    std::fs::create_dir(base.join("wt")).unwrap();
    let sentinel = base.join("wt/sentinel");
    std::fs::write(&sentinel, "untouched").unwrap();
    let before = std::fs::metadata(&sentinel).unwrap().modified().unwrap();

    assert!(gate_tip(&f.repo, &f.second, &f.config).unwrap().passed());

    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "untouched");
    assert_eq!(
        std::fs::metadata(&sentinel).unwrap().modified().unwrap(),
        before
    );
}

#[test]
fn linked_and_aliased_worktrees_share_the_canonical_gate_identity() {
    let f = Fixture::new();
    let linked = f.root.path().join("linked");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            &f.first,
        ],
    );
    assert_eq!(
        gate_base_for_repo(&f.repo),
        gate_base_for_repo(&linked),
        "linked worktrees must use one Git common-directory gate root"
    );
    // Aliasing needs a symlink, which only the platform seam creates; Windows
    // has no equivalent alias to assert against, so that half is host-gated
    // while the linked-worktree identity above stays platform-free.
    if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
        return;
    }
    let alias = f.root.path().join("repo-alias");
    crate::platform::gate_path::history_test_symlink(&f.repo, &alias).unwrap();
    assert_eq!(
        gate_base_for_repo(&f.repo),
        gate_base_for_repo(&alias),
        "filesystem aliases must use one Git common-directory gate root"
    );
}

#[test]
fn concurrent_distinct_oid_gates_isolate_instead_of_rechecking_out_active_tree() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let ready = f.root.path().join("ready");
    let release = f.root.path().join("release");
    let first_observed = f.root.path().join("first-oid");
    let second_observed = f.root.path().join("second-oid");
    let mut config = f.config.clone();
    config.gate_command = format!(
        "printf \"$THEGN_GATE_OID\" > {}; printf ready > {}; i=0; while test ! -e {}; do i=$((i+1)); test $i -lt 200 || exit 125; sleep 0.02; done; test \"$(git rev-parse HEAD)\" = \"$THEGN_GATE_OID\"",
        util::sh_quote(first_observed.to_str().unwrap()),
        util::sh_quote(ready.to_str().unwrap()),
        util::sh_quote(release.to_str().unwrap())
    );
    f.config.gate_command = format!(
        "printf \"$THEGN_GATE_OID\" > {}; test \"$(git rev-parse HEAD)\" = \"$THEGN_GATE_OID\"",
        util::sh_quote(second_observed.to_str().unwrap())
    );
    let repo = f.repo.clone();
    let oid = f.first.clone();
    struct ReleaseOnDrop(PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Err(error) = std::fs::write(&self.0, "release") {
                std::io::Write::write_fmt(
                    &mut std::io::stderr(),
                    format_args!("private gate rendezvous release failed: {error}\n"),
                )
                .unwrap_or(()); // Best-effort diagnostic during cleanup/unwind.
            }
        }
    }
    let (started, contender, released, original) = std::thread::scope(|scope| {
        let worker = scope.spawn(move || gate_tip(&repo, &oid, &config));
        // This drops before the scope joins on every unwind path. The shell
        // rendezvous also has its own finite bound if filesystem release fails.
        let _release_on_drop = ReleaseOnDrop(release.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = ready.exists();
        let contender = started.then(|| gate_tip(&f.repo, &f.second, &f.config));
        let released = std::fs::write(&release, "release");
        let original = worker.join();
        (started, contender, released, original)
    });
    released.unwrap();
    let original = original.unwrap().unwrap();
    assert!(started, "original private gate never started");
    assert!(original.passed(), "{original:?}");
    assert!(matches!(contender, Some(Ok(GateVerdict::Passed))));
    assert_eq!(std::fs::read_to_string(first_observed).unwrap(), f.first);
    assert_eq!(std::fs::read_to_string(second_observed).unwrap(), f.second);
    assert_eq!(git(&f.wt(), &["rev-parse", "HEAD"]), f.first);
}

#[test]
fn unknown_directory_and_foreign_repository_are_never_deleted() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    std::fs::create_dir_all(f.wt()).unwrap();
    std::fs::write(f.wt().join("sentinel"), "foreign").unwrap();
    assert!(f.assert_error(&f.first).contains("identity refused"));
    assert_eq!(
        std::fs::read_to_string(f.wt().join("sentinel")).unwrap(),
        "foreign"
    );
    git(&f.wt(), &["init", "-q"]);
    assert!(f.assert_error(&f.first).contains("identity refused"));
    assert_eq!(
        std::fs::read_to_string(f.wt().join("sentinel")).unwrap(),
        "foreign"
    );
    assert!(f.wt().join(".git").is_dir());
}

#[test]
fn stale_registration_is_not_pruned_or_force_recreated() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    let admin = workspace.checkout.admin.path().to_path_buf();
    drop(workspace);
    let displaced = f.root.path().join("displaced");
    std::fs::rename(f.wt(), &displaced).unwrap();
    assert!(f.assert_error(&f.second).contains("creation failed"));
    assert!(admin.is_dir());
    assert_eq!(
        std::fs::read_to_string(displaced.join("value")).unwrap(),
        "one\n"
    );
    assert!(!f.wt().exists());
}

#[test]
fn checkout_failure_preserves_existing_gate_and_index_lock() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    let lock = workspace.checkout.admin.path().join("index.lock");
    std::fs::write(&lock, "private contention").unwrap();
    drop(workspace);
    assert!(f.assert_error(&f.second).contains("checkout failed"));
    assert_eq!(git(&f.wt(), &["rev-parse", "HEAD"]), f.first);
    assert_eq!(std::fs::read_to_string(lock).unwrap(), "private contention");
    assert_eq!(
        std::fs::read_to_string(f.wt().join("value")).unwrap(),
        "one\n"
    );
}

#[test]
fn changed_backlink_or_common_directory_holds_without_checkout() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    let admin = workspace.checkout.admin.path().to_owned();
    drop(workspace);
    let backlink = std::fs::read(admin.join("gitdir")).unwrap();
    std::fs::write(
        admin.join("gitdir"),
        f.root.path().join("foreign/.git").to_str().unwrap(),
    )
    .unwrap();
    assert!(f.assert_error(&f.second).contains("registration"));
    std::fs::write(admin.join("gitdir"), backlink).unwrap();
    std::fs::write(admin.join("commondir"), f.root.path().to_str().unwrap()).unwrap();
    assert!(f.assert_error(&f.second).contains("common directory"));
    assert_eq!(
        std::fs::read_to_string(f.wt().join("value")).unwrap(),
        "one\n"
    );
}

#[test]
fn setup_or_successful_gate_cannot_change_the_commit_under_test() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    f.config.gate_setup_command = format!("git checkout --detach --force {}", f.second);
    assert!(f.assert_error(&f.first).contains("HEAD"));
    f.config.gate_setup_command.clear();
    f.config.gate_command = format!("git checkout --detach --force {}", f.second);
    assert!(f.assert_error(&f.first).contains("HEAD"));
}

#[test]
fn replaced_lock_during_success_is_infrastructure_not_green() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let path = gate_base_for_repo(&f.repo).join("wt.lock");
    f.config.gate_command = format!(
        "mv {} {}; printf replacement > {}",
        util::sh_quote(path.to_str().unwrap()),
        util::sh_quote(f.root.path().join("old-lock").to_str().unwrap()),
        util::sh_quote(path.to_str().unwrap())
    );
    assert!(f.assert_error(&f.first).contains("identity"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "replacement");
}

#[test]
fn throwaway_has_owned_unique_parent_and_exact_scoped_cleanup() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    f.config.gate_reuse_worktree = false;
    let workspace = f.prepare(&f.first);
    let parent = workspace.temporary_parent.as_ref().unwrap().clone();
    assert!(parent.is_dir());
    assert_eq!(workspace.checkout.worktree.path(), parent.join("wt"));
    workspace.cleanup().unwrap();
    assert!(!parent.exists());
    assert_eq!(git(&f.repo, &["rev-parse", "HEAD"]), f.first);
}

#[test]
fn gate_isolation_never_advances_or_blames_candidate() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let held = f.prepare(&f.first);
    // The held reusable lock selects the private fallback. Make that isolated
    // gate fail as infrastructure so this exercises the hold path rather than
    // asserting that a successful isolated gate must not land.
    let mut config = f.config.clone();
    config.gate_command = "exit 127".into();
    let report = run_fold(
        &config,
        &f.repo,
        vec![Branch {
            name: "candidate".into(),
            tip: f.second.clone(),
        }],
    )
    .unwrap();
    assert!(!report.advanced);
    assert!(report.landed.is_empty());
    assert!(matches!(
        report.gate,
        crate::integrate::GateOutcome::Errored { .. }
    ));
    assert!(!report.deferred.iter().any(|row| row.gate_failed));
    assert_eq!(git(&f.repo, &["rev-parse", "HEAD"]), f.first);
    drop(held);
}

/// `sleep N` as a gate command is POSIX-shell-only. Skip at RUNTIME rather than
/// with `#[cfg(unix)]`: this file is not on `test/platform-cfg-host-ratchet.txt`
/// and the ratchet is shrink-only, so a platform `#[cfg]` here fails the build —
/// and a test that compiles everywhere and skips is worth more than one that does
/// not exist on Windows, because it still type-checks there.
fn posix_shell_gate_only() -> bool {
    thegn_core::sandbox_backend::host_os() != thegn_core::sandbox_backend::HostOs::Windows
}

fn assert_gate_command_is_error_and_main_is_unchanged(f: &Fixture, command: &str, reuse: bool) {
    let main_before = git(&f.repo, &["show-ref", "refs/heads/main"]);
    let mut config = f.config.clone();
    config.gate_reuse_worktree = reuse;
    config.gate_command = command.into();
    assert!(matches!(
        gate_tip(&f.repo, &f.second, &config).unwrap(),
        GateVerdict::Error { .. }
    ));
    assert_eq!(git(&f.repo, &["show-ref", "refs/heads/main"]), main_before);
}

#[test]
fn gate_that_rewrites_the_index_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    assert_gate_command_is_error_and_main_is_unchanged(&f, "git read-tree HEAD~1", true);
}

#[test]
fn gate_that_detaches_head_elsewhere_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    assert_gate_command_is_error_and_main_is_unchanged(&f, "git checkout -q --detach HEAD~1", true);
}

#[test]
fn gate_that_checks_out_a_branch_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    assert_gate_command_is_error_and_main_is_unchanged(&f, "git checkout -q -B moved HEAD~1", true);
}

#[test]
fn gate_that_only_refreshes_the_index_still_passes() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    assert!(matches!(
        gate_tip(
            &f.repo,
            &f.second,
            &MergeQueueConfig {
                gate_command: "git status --porcelain >/dev/null && git update-index --refresh -q"
                    .into(),
                ..f.config.clone()
            }
        )
        .unwrap(),
        GateVerdict::Passed
    ));
}

#[test]
fn setup_that_rewrites_a_tracked_file_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let main_before = git(&f.repo, &["show-ref", "refs/heads/main"]);
    let config = MergeQueueConfig {
        gate_setup_command: "printf fixed > value".into(),
        ..f.config.clone()
    };
    let log = match gate_tip(&f.repo, &f.first, &config).unwrap() {
        GateVerdict::Error { log, .. } => log,
        other => panic!("expected tracked-file mutation to be an infrastructure error: {other:?}"),
    };
    assert!(
        log.contains("value"),
        "gate error did not identify the path: {log}"
    );
    assert_eq!(git(&f.repo, &["show-ref", "refs/heads/main"]), main_before);
}

#[test]
fn gate_that_rewrites_a_tracked_file_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let main_before = git(&f.repo, &["show-ref", "refs/heads/main"]);
    let config = MergeQueueConfig {
        gate_command: "printf fixed > value".into(),
        ..f.config.clone()
    };
    let log = match gate_tip(&f.repo, &f.first, &config).unwrap() {
        GateVerdict::Error { log, .. } => log,
        other => panic!("expected tracked-file mutation to be an infrastructure error: {other:?}"),
    };
    assert!(
        log.contains("value"),
        "gate error did not identify the path: {log}"
    );
    assert_eq!(git(&f.repo, &["show-ref", "refs/heads/main"]), main_before);
}

#[test]
fn gate_that_changes_tracked_executable_bit_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let config = MergeQueueConfig {
        gate_command: "chmod +x value".into(),
        ..f.config.clone()
    };
    let log = match gate_tip(&f.repo, &f.first, &config).unwrap() {
        GateVerdict::Error { log, .. } => log,
        other => panic!("expected executable-bit mutation to be a gate error: {other:?}"),
    };
    assert!(
        log.contains("value"),
        "gate error did not identify the path: {log}"
    );
}

#[test]
fn gate_that_deletes_a_tracked_file_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let main_before = git(&f.repo, &["show-ref", "refs/heads/main"]);
    let config = MergeQueueConfig {
        gate_command: "rm value".into(),
        ..f.config.clone()
    };
    let log = match gate_tip(&f.repo, &f.first, &config).unwrap() {
        GateVerdict::Error { log, .. } => log,
        other => panic!("expected tracked-file deletion to be an infrastructure error: {other:?}"),
    };
    assert!(
        log.contains("value"),
        "gate error did not identify the path: {log}"
    );
    assert_eq!(git(&f.repo, &["show-ref", "refs/heads/main"]), main_before);
}

#[test]
fn gate_that_retypes_a_tracked_file_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let main_before = git(&f.repo, &["show-ref", "refs/heads/main"]);
    let config = MergeQueueConfig {
        gate_command: "rm value && mkdir value".into(),
        ..f.config.clone()
    };
    let log = match gate_tip(&f.repo, &f.first, &config).unwrap() {
        GateVerdict::Error { log, .. } => log,
        other => panic!("expected tracked-file retype to be an infrastructure error: {other:?}"),
    };
    assert!(
        log.contains("value"),
        "gate error did not identify the path: {log}"
    );
    assert_eq!(git(&f.repo, &["show-ref", "refs/heads/main"]), main_before);
}

#[test]
fn gate_creating_untracked_or_ignored_outputs_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let config = MergeQueueConfig {
        gate_command: "mkdir -p out && echo x > out/build.log && echo y > artifact".into(),
        ..f.config.clone()
    };
    std::fs::create_dir_all(f.repo.join(".git/info")).unwrap();
    std::fs::write(f.repo.join(".git/info/exclude"), "/artifact\n").unwrap();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &config).unwrap(),
        GateVerdict::Error { log, .. } if log.contains("untracked or ignored workspace inputs")
    ));
}

#[test]
fn throwaway_gate_that_rewrites_the_index_is_a_gate_error() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    assert_gate_command_is_error_and_main_is_unchanged(&f, "git read-tree HEAD~1", false);
}

#[test]
fn timeout_is_a_public_hold_and_a_live_group_quarantines_the_reused_lease() {
    if !posix_shell_gate_only() {
        return;
    }
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let mut timeout = f.config.clone();
    timeout.gate_command = "sleep 3".into();
    timeout.gate_timeout_secs = 1;
    let report = run_fold(
        &timeout,
        &f.repo,
        vec![Branch {
            name: "candidate".into(),
            tip: f.second.clone(),
        }],
    )
    .unwrap();
    assert!(!report.advanced);
    assert!(report.landed.is_empty());
    assert!(matches!(
        report.gate,
        crate::integrate::GateOutcome::Errored { .. }
    ));
    assert!(!report.deferred.iter().any(|row| row.gate_failed));
    assert_eq!(git(&f.repo, &["rev-parse", "HEAD"]), f.first);

    let mut escaped = f.config.clone();
    escaped.gate_command = "(sleep 2 >/dev/null 2>&1) & exit 0".into();
    escaped.gate_timeout_secs = 1;
    let verdict = gate_tip(&f.repo, &f.first, &escaped).unwrap();
    assert!(
        matches!(verdict, GateVerdict::Error { reason, log, .. } if reason.contains("quarantined") && log.contains("outlived its leader"))
    );
    let old_gate = gate_base_for_repo(&f.repo).join("wt");
    assert!(gate_base_for_repo(&f.repo).join("gate.poisoned").is_file());

    let marker = f.root.path().join("selected-gate-worktree");
    let mut retry = f.config.clone();
    retry.gate_command = format!(
        "printf '%s' \"$THEGN_WORKTREE\" > {}",
        util::sh_quote(marker.to_str().unwrap())
    );
    assert!(gate_tip(&f.repo, &f.second, &retry).unwrap().passed());
    assert_ne!(
        std::fs::read_to_string(marker).unwrap(),
        old_gate.to_string_lossy().into_owned()
    );
    assert_eq!(git(&old_gate, &["rev-parse", "HEAD"]), f.first);
}

#[test]
fn symlink_gate_path_is_not_followed_or_removed() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    std::fs::create_dir_all(gate_base_for_repo(&f.repo)).unwrap();
    let foreign = f.root.path().join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    std::fs::write(foreign.join("sentinel"), "untouched").unwrap();
    crate::platform::symlink_file_for_test(&foreign, &f.wt()).unwrap();
    assert!(f.assert_error(&f.first).contains("identity refused"));
    assert_eq!(
        std::fs::read_to_string(foreign.join("sentinel")).unwrap(),
        "untouched"
    );
    assert!(
        std::fs::symlink_metadata(f.wt())
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn root_git_mapping_is_revalidated_before_reporting_success() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    // Resolve the fixture's gate path while its Git common-dir mapping is
    // valid. The mutation below intentionally makes the production identity
    // probe fail; the test must not turn the helper's expect into the contract.
    let worktree = f.wt();
    // Adding this mapping would retarget subsequent root Git invocations even
    // though the root/.git directory inode itself did not move.
    std::fs::write(
        f.repo.join(".git/commondir"),
        f.root.path().to_str().unwrap(),
    )
    .unwrap();
    assert!(format!("{:#}", workspace.verify().err().unwrap()).contains("association changed"));
    assert!(worktree.join("value").exists());
}

#[test]
fn setup_failure_keeps_exit_code_and_does_not_run_gate() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    f.config.gate_setup_command = "printf setup-marker; exit 42".into();
    f.config.gate_command = "printf gate-marker".into();
    match gate_tip(&f.repo, &f.first, &f.config).unwrap() {
        GateVerdict::Error {
            reason,
            log,
            phase,
            class,
        } => {
            assert!(reason.contains("exit 42"));
            assert!(log.contains("setup-marker"));
            assert!(!log.contains("gate-marker"));
            assert_eq!(phase, crate::integrate::GatePhase::Setup);
            assert_eq!(class, crate::integrate::GateErrorClass::SetupFailed);
        }
        other => panic!("expected setup infrastructure error: {other:?}"),
    }
}

#[test]
fn host_execution_header_prefixes_a_failed_gate_log() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    f.config.gate_command = "printf red-marker; exit 3".into();
    match gate_tip(&f.repo, &f.first, &f.config).unwrap() {
        GateVerdict::Failed { log } => {
            assert!(log.starts_with(thegn_core::gate::HOST_EXECUTION_LOG_HEADER));
            assert!(log.contains("red-marker"));
        }
        other => panic!("expected failed gate verdict: {other:?}"),
    }
}

#[test]
fn host_execution_keeps_silent_failed_gate_log_empty() {
    let mut f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    f.config.gate_command = "exit 3".into();
    match gate_tip(&f.repo, &f.first, &f.config).unwrap() {
        GateVerdict::Failed { log } => assert!(log.is_empty()),
        other => panic!("expected failed gate verdict: {other:?}"),
    }
}

#[test]
fn host_execution_entries_are_in_doctor_json() {
    let report = crate::cmd::doctor::doctor_json(&thegn_core::config::Config::default());
    let entries = report["host_execution"]
        .as_array()
        .expect("doctor host_execution should be an array");
    let routes: Vec<_> = entries
        .iter()
        .map(|entry| entry["route"].as_str().expect("route should be text"))
        .collect();
    let expected: Vec<_> = thegn_core::gate::HOST_EXECUTION_ROUTES
        .iter()
        .map(|route| route.id)
        .collect();
    assert_eq!(routes, expected);
}

#[test]
fn setup_timeout_is_an_infrastructure_hold_and_does_not_run_gate() {
    if !posix_shell_gate_only() {
        return;
    }
    let f = Fixture::new();
    let marker = f.root.path().join("gate-ran-after-setup-timeout");
    let mut config = f.config.clone();
    config.gate_setup_command = "sleep 3".into();
    config.gate_setup_timeout_secs = 1;
    config.gate_command = format!(
        "printf unexpected > {}",
        util::sh_quote(marker.to_str().unwrap())
    );
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &config).unwrap(),
        GateVerdict::Error { reason, phase, class, .. }
            if reason.contains("gate_setup_command timed out")
                && phase == crate::integrate::GatePhase::Setup
                && class == crate::integrate::GateErrorClass::Timeout
    ));
    assert!(!marker.exists());
    assert_eq!(git(&f.repo, &["rev-parse", "HEAD"]), f.first);
}

#[test]
fn linked_root_gitfile_reassignment_is_not_a_new_repository() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let linked = f.root.path().join("linked-root");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            &f.first,
        ],
    );
    let root = Repository::capture(&linked).unwrap();
    std::fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", f.repo.join(".git").display()),
    )
    .unwrap();
    assert!(format!("{:#}", root.verify().err().unwrap()).contains("gitfile association changed"));
    assert_eq!(
        std::fs::read_to_string(linked.join("value")).unwrap(),
        "one\n"
    );
}

#[test]
fn gate_exit_classes_distinguish_spawn_timeout_and_red_verdicts() {
    if !posix_shell_gate_only() {
        return;
    }
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }

    let mut spawn = f.config.clone();
    spawn.gate_command = "exit 127".into();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &spawn).unwrap(),
        GateVerdict::Error {
            phase: crate::integrate::GatePhase::Gate,
            class: crate::integrate::GateErrorClass::Spawn,
            ..
        }
    ));

    let mut timeout = f.config.clone();
    timeout.gate_command = "sleep 3".into();
    timeout.gate_timeout_secs = 1;
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &timeout).unwrap(),
        GateVerdict::Error {
            phase: crate::integrate::GatePhase::Gate,
            class: crate::integrate::GateErrorClass::Timeout,
            ..
        }
    ));

    let mut red = f.config.clone();
    red.gate_command = "exit 1".into();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &red).unwrap(),
        GateVerdict::Failed { .. }
    ));
}

#[test]
fn direct_exec_exit_127_is_failed_but_shell_exit_127_is_spawn_error() {
    if !posix_shell_gate_only() {
        return;
    }
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }

    let direct = f.root.path().join("direct-exit-127");
    std::fs::write(&direct, "#!/bin/sh\nexit 127\n").unwrap();
    thegn_core::fsperm::set_mode_for_test(&direct, 0o755).unwrap();

    let mut direct_config = f.config.clone();
    direct_config.gate_command = direct.to_string_lossy().into_owned();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &direct_config).unwrap(),
        GateVerdict::Failed { .. }
    ));

    let mut shell_config = f.config.clone();
    shell_config.gate_command = "printf shell-marker; exit 127".into();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &shell_config).unwrap(),
        GateVerdict::Error {
            phase: crate::integrate::GatePhase::Gate,
            class: crate::integrate::GateErrorClass::Spawn,
            ..
        }
    ));

    let mut missing_config = f.config.clone();
    missing_config.gate_command = f
        .root
        .path()
        .join("missing-direct-gate")
        .to_string_lossy()
        .into_owned();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &missing_config).unwrap(),
        GateVerdict::Error {
            phase: crate::integrate::GatePhase::Gate,
            class: crate::integrate::GateErrorClass::Spawn,
            ..
        }
    ));
}

#[test]
fn supplied_parent_grammar_preserves_only_pinned_ancestor_traversal() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    let admin = workspace.checkout.admin.path();
    assert_eq!(
        read_regular(&admin.join("commondir")).unwrap().trim(),
        "../.."
    );
    assert_eq!(resolve_path(admin, "../..\n").unwrap(), f.repo.join(".git"));
    for value in [
        "alias/../target",
        "../alias/../target",
        "./target",
        "a//b",
        "a/./b",
        "/root/../target",
        "/root/alias/../target",
    ] {
        assert!(resolve_path(admin, value).is_err(), "accepted {value}");
    }
    assert!(gitfile_path(f.wt().as_path(), "gitdir: ../relative\n").is_err());
    workspace.verify().unwrap();
}

#[test]
fn forged_symlink_parent_gitfile_refuses_before_any_checkout_mutation() {
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    let original_admin = workspace.checkout.admin.path().to_owned();
    drop(workspace);
    let foreign_repo = f.root.path().join("foreign-repo");
    git(
        f.root.path(),
        &[
            "clone",
            "--no-local",
            "--no-hardlinks",
            f.repo.to_str().unwrap(),
            foreign_repo.to_str().unwrap(),
        ],
    );
    let foreign_wt = f.root.path().join("foreign-checkout/wt");
    std::fs::create_dir(foreign_wt.parent().unwrap()).unwrap();
    git(
        &foreign_repo,
        &[
            "worktree",
            "add",
            "--detach",
            foreign_wt.to_str().unwrap(),
            &f.first,
        ],
    );
    let foreign_admin = PathBuf::from(git(&foreign_wt, &["rev-parse", "--absolute-git-dir"]));
    assert_eq!(original_admin.file_name(), foreign_admin.file_name());
    let pivot = foreign_admin.parent().unwrap().join("pivot");
    std::fs::create_dir(&pivot).unwrap();
    let alias = original_admin.parent().unwrap().join("alias");
    crate::platform::symlink_file_for_test(&pivot, &alias).unwrap();
    let forged = format!(
        "gitdir: {}/../{}\n",
        alias.display(),
        original_admin.file_name().unwrap().to_str().unwrap()
    );
    std::fs::write(f.wt().join(".git"), &forged).unwrap();
    // This is real Git's interpretation of the original supplied string, not
    // our resolver's normalization. The private foreign admin is selected.
    assert_eq!(
        PathBuf::from(git(&f.wt(), &["rev-parse", "--absolute-git-dir"])),
        foreign_admin
    );
    std::fs::write(foreign_wt.join("sentinel"), "foreign unchanged").unwrap();
    let original_refs = git(&f.repo, &["show-ref"]);
    let foreign_refs = git(&foreign_repo, &["show-ref"]);
    let paths = [
        original_admin.join("HEAD"),
        original_admin.join("index"),
        foreign_admin.join("HEAD"),
        foreign_admin.join("index"),
        f.wt().join("value"),
        foreign_wt.join("value"),
        foreign_wt.join("sentinel"),
    ];
    let before: Vec<_> = paths
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    assert!(f.assert_error(&f.second).contains("parent traversal"));
    assert_eq!(git(&f.repo, &["show-ref"]), original_refs);
    assert_eq!(git(&foreign_repo, &["show-ref"]), foreign_refs);
    for (path, bytes) in paths.iter().zip(before) {
        assert_eq!(
            std::fs::read(path).unwrap(),
            bytes,
            "mutated {}",
            path.display()
        );
    }
    assert_eq!(
        std::fs::read_to_string(f.wt().join(".git")).unwrap(),
        forged
    );
}

#[test]
fn shared_gate_target_reused_keys_explicit_dir_by_repository() {
    let first = gate_target_for(
        "/cache/gate",
        Some(Path::new("/s/thegn/gate/repo-abc")),
        Path::new("/tmp/p"),
    )
    .unwrap();
    let second = gate_target_for(
        "/cache/gate",
        Some(Path::new("/s/thegn/gate/repo-def")),
        Path::new("/tmp/p"),
    )
    .unwrap();
    assert_eq!(first, (PathBuf::from("/cache/gate/repo-abc"), false));
    assert_eq!(second, (PathBuf::from("/cache/gate/repo-def"), false));
    assert_ne!(first.0, second.0);
}

#[test]
fn shared_gate_target_isolated_never_uses_explicit_dir() {
    assert_eq!(
        gate_target_for("/cache/gate", None, Path::new("/tmp/p")).unwrap(),
        (PathBuf::from("/tmp/p/target"), true)
    );
}

#[test]
fn shared_gate_target_defaults_unchanged() {
    let base = Path::new("/s/thegn/gate/repo-abc");
    let parent = Path::new("/tmp/p");
    assert_eq!(
        gate_target_for("", Some(base), parent).unwrap(),
        (base.join("target"), false)
    );
    assert_eq!(
        gate_target_for("", None, parent).unwrap(),
        (parent.join("target"), true)
    );
}

#[test]
fn shared_gate_target_reused_requires_repository_base_name() {
    assert!(gate_target_for("/cache/gate", Some(Path::new("/")), Path::new("/tmp/p")).is_err());
}

// THE-2200: the sealed merge gate.

#[test]
fn a_sealed_gate_that_cannot_resolve_is_an_error_never_failed() {
    let verdict = sandbox_unavailable("no sandbox runtime".into());
    match verdict {
        GateVerdict::Error {
            reason,
            phase,
            class,
            ..
        } => {
            assert_eq!(reason, "no sandbox runtime");
            assert_eq!(phase, GatePhase::Preparation);
            assert_eq!(class, GateErrorClass::Spawn);
        }
        other => panic!("a sandbox resolve error must not blame the branch: {other:?}"),
    }
}

#[test]
fn exit_125_in_sealed_mode_is_a_spawn_error() {
    assert!(sandbox_refused(true, Some(125)));
    assert!(
        !sandbox_refused(false, Some(125)),
        "host gates keep today's mapping"
    );
    assert!(!sandbox_refused(true, Some(1)));
    assert!(!sandbox_refused(true, None));
    for setup in [false, true] {
        match sandbox_refused_verdict(setup, "bwrap: setting up uid map".into()) {
            GateVerdict::Error {
                phase, class, log, ..
            } => {
                assert_eq!(class, GateErrorClass::Spawn);
                assert_eq!(
                    phase,
                    if setup {
                        GatePhase::Setup
                    } else {
                        GatePhase::Gate
                    }
                );
                assert!(log.contains("uid map"));
            }
            other => panic!("expected an infrastructure hold: {other:?}"),
        }
    }
    // On the host, 125 is the command's own exit: a red gate, as today.
    assert_eq!(
        thegn_core::gate::classify_exit(Some(125), false),
        thegn_core::gate::GateClass::Failed
    );
}

#[test]
fn a_refused_sandbox_entry_spawns_nothing_and_reads_as_spawn_failure() {
    let refused: Result<PreparedCommand> = Err(anyhow::Error::new(SandboxEntryRefused(
        "the sealed merge gate cannot start: runtime missing".into(),
    )));
    let (result, exec_confirmed) = spawn_prepared(refused, 10).unwrap();
    assert!(!exec_confirmed);
    let (verdict, keep) = capture_verdict(
        result,
        false,
        exec_confirmed,
        &RunMode::Sealed {
            header: "sandboxed gate (network: none)\n".into(),
        },
    );
    assert!(!keep);
    assert!(matches!(
        verdict,
        GateVerdict::Error {
            class: GateErrorClass::Spawn,
            ..
        }
    ));
    // Any other preparation error stays an error, not a spawn.
    let other: Result<PreparedCommand> = Err(anyhow::anyhow!("checkout moved"));
    assert!(spawn_prepared(other, 10).is_err());
}

#[test]
fn a_sealed_preflight_that_does_not_start_is_a_preparation_hold() {
    use crate::gate_capture::CaptureResult;
    let sealed = RunMode::Sealed {
        header: "sandboxed gate (network: none)\n".into(),
    };
    let started = CaptureResult::Completed {
        status: std::process::ExitStatus::default(),
        log: String::new(),
    };
    assert!(preflight_verdict(started, &sealed).is_none());
    for result in [
        CaptureResult::SpawnFailed {
            reason: "bwrap: Can't chdir".into(),
            log: "bwrap: Can't chdir to /state/gate/wt".into(),
        },
        CaptureResult::Timeout {
            log: "stuck".into(),
        },
    ] {
        let (verdict, keep) = preflight_verdict(result, &sealed).expect("held");
        assert!(!keep);
        match verdict {
            GateVerdict::Error {
                reason,
                phase,
                class,
                ..
            } => {
                assert_eq!(reason, "the gate sandbox could not start (preflight)");
                assert!(matches!(phase, GatePhase::Preparation));
                assert!(matches!(class, GateErrorClass::Spawn));
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn gate_logs_are_headed_by_their_execution_mode() {
    let sealed = RunMode::Sealed {
        header: "sandboxed gate (network: none)\n".into(),
    };
    let red = GateVerdict::Failed {
        log: "error: could not download crate".into(),
    };
    match label_execution(
        red.clone(),
        match &sealed {
            RunMode::Sealed { header } => header,
            RunMode::Host => unreachable!(),
        },
    ) {
        GateVerdict::Failed { log } => {
            assert!(log.starts_with("sandboxed gate (network: none)\n"));
            assert!(!log.contains(thegn_core::gate::HOST_EXECUTION_LOG_HEADER));
        }
        other => panic!("{other:?}"),
    }
    match label_execution(red, thegn_core::gate::HOST_EXECUTION_LOG_HEADER) {
        GateVerdict::Failed { log } => {
            assert!(log.starts_with(thegn_core::gate::HOST_EXECUTION_LOG_HEADER));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(RunMode::of(&GateExec::Host), RunMode::Host);
}

#[test]
fn the_gate_env_is_the_same_host_or_sealed() {
    let env = gate_env(
        Path::new("/state/gate/wt"),
        Some(Path::new("/state/gate/target")),
        "abc",
    );
    let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    assert_eq!(get("CARGO_TARGET_DIR"), Some("/state/gate/target"));
    assert_eq!(get("THEGN_GATE"), Some("1"));
    assert_eq!(get("THEGN_WORKTREE"), Some("/state/gate/wt"));
    assert_eq!(get("THEGN_GATE_OID"), Some("abc"));
    assert_eq!(get("GIT_NO_REPLACE_OBJECTS"), Some("1"));
    assert_eq!(
        gate_env(Path::new("/wt"), None, "abc")
            .iter()
            .filter(|(k, _)| k == "CARGO_TARGET_DIR")
            .count(),
        0
    );
}

/// Host mode is byte-for-byte today's gate: the cpucap-wrapped direct argv
/// in the checkout with the four gate env assignments and the git-env scrub,
/// no sandbox entry and no credential scrub.
#[test]
fn host_mode_gate_command_is_unchanged() {
    let f = Fixture::new();
    if !posix_shell_gate_only() || !f.supported_or_refused() {
        return;
    }
    let workspace = f.prepare(&f.first);
    assert!(matches!(workspace.exec, GateExec::Host));
    let (command, exec_confirmed, env_file, _) = workspace.command_for("printf gate").unwrap();
    assert!(env_file.is_none());
    let (expected, wrap) = thegn_core::sandbox_cpucap::wrap_background_argv_tagged_reporting(
        thegn_core::shellinv::direct_argv("printf gate", "/bin/sh").unwrap(),
        &thegn_core::sandbox_cpucap::ScopeTag {
            kind: thegn_core::sandbox_cpucap::ScopeKind::Gate,
            worktree: workspace.repo.root.path().to_string_lossy().into_owned(),
        },
    );
    assert_eq!(
        exec_confirmed,
        !matches!(
            wrap,
            thegn_core::sandbox_cpucap::BackgroundWrap::Wrapped
                | thegn_core::sandbox_cpucap::BackgroundWrap::NotInSlice
        )
    );
    let mut actual = vec![command.get_program().to_string_lossy().into_owned()];
    actual.extend(
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned()),
    );
    assert_eq!(actual, expected);
    assert_eq!(
        command.get_current_dir(),
        Some(workspace.checkout.worktree.path())
    );
    let envs: Vec<(String, Option<String>)> = command
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    let set = |key: &str| {
        envs.iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.clone())
    };
    assert_eq!(set("THEGN_GATE").as_deref(), Some("1"));
    assert_eq!(set("GIT_NO_REPLACE_OBJECTS").as_deref(), Some("1"));
    assert_eq!(set("THEGN_GATE_OID").as_deref(), Some(f.first.as_str()));
    assert!(set("CARGO_TARGET_DIR").is_some());
    for key in thegn_core::util::GIT_ENV_VARS {
        assert!(envs.iter().any(|(k, v)| k == key && v.is_none()));
    }
    // The host gate does not apply the sealed credential scrub.
    assert!(
        !envs
            .iter()
            .any(|(k, v)| k == "SSH_AUTH_SOCK" && v.is_none())
    );
}

#[test]
fn windows_host_gate_resolves_shell_commands_and_preserves_spawn_verdicts() {
    if thegn_core::sandbox_backend::host_os() != thegn_core::sandbox_backend::HostOs::Windows
        || thegn_core::shellinv::flavor_of(&thegn_core::util::shell())
            != thegn_core::shellinv::ShellFlavor::Pwsh
    {
        return;
    }
    let f = Fixture::new();
    if !f.supported_or_refused() {
        return;
    }

    let mut resolved = f.config.clone();
    resolved.gate_command = "Write-Output gate".into();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &resolved).unwrap(),
        GateVerdict::Passed
    ));

    let mut missing = f.config.clone();
    missing.gate_command = "thegn-command-that-does-not-exist".into();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &missing).unwrap(),
        GateVerdict::Error {
            phase: crate::integrate::GatePhase::Gate,
            class: crate::integrate::GateErrorClass::Spawn,
            ..
        }
    ));

    let mut failed = f.config.clone();
    failed.gate_command = "Write-Output gate; exit 1".into();
    assert!(matches!(
        gate_tip(&f.repo, &f.first, &failed).unwrap(),
        GateVerdict::Failed { .. }
    ));
}

#[cfg(unix)]
#[test]
fn gate_checkout_never_runs_repository_hooks() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    if !posix_shell_gate_only() {
        return;
    }
    // A relative `core.hooksPath` (husky-style) resolves inside the candidate
    // checkout; an absolute one is the operator's. Neither may fire from the
    // host-automatic gate checkout (THE-225).
    let hooks = f.root.path().join("gate-hooks");
    std::fs::create_dir(&hooks).unwrap();
    let marker = f.root.path().join("gate-hook-fired");
    let hook = hooks.join("post-checkout");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\necho fired >> {}\n",
            util::sh_quote(marker.to_str().unwrap())
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    git(
        &f.repo,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );

    for reuse in [true, false] {
        let mut config = f.config.clone();
        config.gate_reuse_worktree = reuse;
        // Reuse: the first run registers the worktree, the second re-checks it out.
        for oid in [&f.first, &f.second] {
            assert!(gate_tip(&f.repo, oid, &config).unwrap().passed());
            if reuse {
                let wt = gate_base_for_repo(&f.repo).join("wt");
                assert!(
                    wt.is_dir(),
                    "reusable gate checkout should exist after preparation"
                );
                assert_eq!(git(&wt, &["rev-parse", "HEAD"]), oid.as_str());
            }
        }
    }

    let relative_hooks = f.repo.join("gate-hooks");
    std::fs::create_dir(&relative_hooks).unwrap();
    let relative_hook = relative_hooks.join("post-checkout");
    std::fs::write(
        &relative_hook,
        format!(
            "#!/bin/sh\necho fired >> {}\n",
            util::sh_quote(marker.to_str().unwrap())
        ),
    )
    .unwrap();
    std::fs::set_permissions(&relative_hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    git(&f.repo, &["add", "gate-hooks/post-checkout"]);
    git(&f.repo, &["commit", "-qm", "candidate repository hook"]);
    let relative_oid = git(&f.repo, &["rev-parse", "HEAD"]);
    git(&f.repo, &["config", "core.hooksPath", "gate-hooks"]);

    let mut reusable = f.config.clone();
    assert!(gate_tip(&f.repo, &f.first, &reusable).unwrap().passed());
    let wt = gate_base_for_repo(&f.repo).join("wt");
    assert!(
        wt.is_dir(),
        "reusable gate checkout should exist after initial preparation"
    );
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), f.first);
    assert!(
        gate_tip(&f.repo, &relative_oid, &reusable)
            .unwrap()
            .passed()
    );
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), relative_oid);

    reusable.gate_reuse_worktree = false;
    assert!(
        gate_tip(&f.repo, &relative_oid, &reusable)
            .unwrap()
            .passed()
    );
    assert!(!marker.exists(), "gate checkout fired a repository hook");
}
