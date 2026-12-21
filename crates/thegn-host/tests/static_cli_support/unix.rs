use super::*;
use std::ffi::CString;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::process::Stdio;

fn assert_source_refused(fixture: &mut Fixture, args: &[&str], config: &Path, profile: bool) {
    let mut before_refusal = fixture.snapshot();
    if profile {
        // Named-profile startup prepares its private THEGN_DIR before command
        // dispatch. That bootstrap is part of profile selection, not a write
        // by the refused config inspection command.
        before_refusal
            .retain(|path, _| path != Path::new("app") && !path.starts_with("app/profiles"));
    }
    assert_fifo_source_refused(fixture, args, config, profile);
    let mut after_refusal = fixture.snapshot();
    if profile {
        after_refusal
            .retain(|path, _| path != Path::new("app") && !path.starts_with("app/profiles"));
    }
    assert_eq!(
        after_refusal, before_refusal,
        "configured command refusal mutated root: {args:?}"
    );
    let regular_config = config.with_extension("regular.toml");
    std::fs::write(&regular_config, "").unwrap();
    if profile {
        let profile_config = fixture
            .path("config")
            .join("thegn/profiles/fixture-profile/config.toml");
        std::fs::remove_file(&profile_config).unwrap();
        std::fs::write(profile_config, "").unwrap();
    }
    let control = fixture.run(args, Some(&regular_config), profile);
    assert!(
        control.status.success(),
        "same command accepts a regular configuration source: {args:?}: {}",
        control.stderr
    );
    std::fs::remove_file(regular_config).unwrap();
}

fn assert_fifo_source_refused(fixture: &mut Fixture, args: &[&str], config: &Path, profile: bool) {
    let output = fixture.run(args, Some(config), profile);
    assert!(
        !output.status.success(),
        "configured counterpart accepted a non-regular configuration source: {args:?}"
    );
    assert!(
        output.stderr.contains("The command could not complete"),
        "expected a non-regular-source refusal for {args:?}, got: {}",
        output.stderr
    );
}

fn fifo(path: &Path) {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated private TempDir path, valid mode, no borrowed fd.
    assert_eq!(
        unsafe { libc::mkfifo(path.as_ptr(), 0o600) },
        0,
        "fixture FIFO creation must succeed"
    );
}

#[test]
fn static_commands_skip_config_but_configured_commands_refuse_fifo_sources() {
    let mut fixture = Fixture::new();
    let config = fixture.path("blocking.toml");
    fifo(&config);
    let before = fixture.snapshot();
    for args in STATIC {
        let output = fixture.run(args, Some(&config), false);
        check_output(args, &output, &config, "thegn");
        assert_eq!(
            fixture.snapshot(),
            before,
            "static commands must leave private state unchanged when config is a FIFO"
        );
    }
    let before_configured_refusals = fixture.snapshot();
    // No FIFO writer is opened. All configured commands refuse the same source
    // kind with a concrete reason, while static commands above never inspect it.
    let configured: &[&[&str]] = &[
        &["api", "call", "worktrees.list"],
        &["config", "get", "drawer.height"],
    ];
    assert_fifo_source_refused(&mut fixture, configured[0], &config, false);
    assert_eq!(
        fixture.snapshot(),
        before_configured_refusals,
        "configured command FIFO refusal mutated root"
    );
    assert_source_refused(&mut fixture, configured[1], &config, false);
    fixture.close();
}

#[test]
fn config_get_still_inspects_malformed_regular_configuration() {
    let mut fixture = Fixture::new();
    let config = fixture.path("malformed.toml");
    std::fs::write(&config, b"[drawer\nheight = ").unwrap();

    let output = fixture.run(&["config", "get", "drawer.height"], Some(&config), false);
    assert!(
        output.status.success(),
        "malformed regular config should remain inspectable: {}",
        output.stderr
    );
    assert!(
        output.stderr.contains("parse error"),
        "malformed TOML should still be reported: {}",
        output.stderr
    );
    fixture.close();
}

#[test]
fn tolerant_inspection_refuses_oversized_regular_configuration() {
    let mut fixture = Fixture::new();
    let config = fixture.path("oversized.toml");
    let limit = thegn_core::config_budget::MAX_SOURCE_BYTES;
    std::fs::write(&config, vec![b' '; limit + 1]).unwrap();

    assert_source_refused(
        &mut fixture,
        &["config", "get", "drawer.height"],
        &config,
        false,
    );
    fixture.close();
}

#[test]
fn tolerant_inspection_refuses_nonregular_profile_configuration() {
    let mut fixture = Fixture::new();
    let base = fixture.path("base.toml");
    std::fs::write(&base, "").unwrap();
    let profile_dir = fixture
        .path("config")
        .join("thegn/profiles/fixture-profile");
    std::fs::create_dir_all(&profile_dir).unwrap();
    let profile = profile_dir.join("config.toml");
    fifo(&profile);

    assert_source_refused(
        &mut fixture,
        &["config", "get", "drawer.height"],
        &base,
        true,
    );
    fixture.close();
}

fn closed_reader() -> Stdio {
    let mut fds = [-1; 2];
    // SAFETY: writable two-element fd output array. Success transfers two new
    // owned descriptors; each is converted exactly once and the reader closes.
    assert_eq!(
        unsafe { libc::pipe(fds.as_mut_ptr()) },
        0,
        "fixture pipe creation must succeed"
    );
    let reader = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let writer = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    drop(reader);
    Stdio::from(writer)
}

#[test]
fn early_closed_stdout_keeps_schema_catalog_and_completion_exit_success() {
    let mut fixture = Fixture::new();
    let config = fixture.path("blocking.toml");
    fifo(&config);
    for args in [
        &["config", "schema"][..],
        &["api", "list", "--json"][..],
        &["api", "schema"][..],
        &["completions", "bash"][..],
        &["completions", "bash", "--static"][..],
    ] {
        let output = fixture.run_binary(
            &fixture.binary(),
            args,
            Some(&config),
            false,
            Some(closed_reader()),
        );
        success(&output);
        assert!(
            output.stdout.is_empty(),
            "static command {args:?} with closed stdout must produce empty stdout"
        );
    }
    fixture.close();
}
