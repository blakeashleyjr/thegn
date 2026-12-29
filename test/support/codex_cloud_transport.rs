#![cfg(unix)]

use super::{JsonlSink, ResumeOutcome, resume_blocking, resume_into, resume_with};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const THREAD_UUID: &str = "4f8b2f2e-8c55-4f39-91e0-30f9c76c78d4";
const MESSAGE: &str = "follow-up with spaces, $dollars, and 'quotes'\nsecond line";
const USAGE: &str = r#""usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":2,"reasoning_output_tokens":0}"#;

#[tokio::test]
async fn resume_streams_schema_valid_output_once_with_trusted_context() {
    let fixture = tempfile::tempdir().expect("fake codex fixture");
    let approved_bin = fixture.path().join("approved");
    fs::create_dir(&approved_bin).expect("approved Codex bin directory");
    let binary = approved_bin.join("codex");
    let calls = fixture.path().join("calls");
    let input = fixture.path().join("input");
    let cwd_capture = fixture.path().join("cwd");
    let cwd = fixture.path().join("worktree");
    fs::create_dir_all(cwd.join(".git")).expect("fixture Git working directory");
    let shadow_bin = cwd.join("shadow");
    fs::create_dir(&shadow_bin).expect("relative shadow PATH directory");
    let shadow = shadow_bin.join("codex");
    fs::write(&shadow, "#!/bin/sh\nexit 99\n").expect("write relative shadow Codex");
    fs::set_permissions(&shadow, fs::Permissions::from_mode(0o700))
        .expect("make relative shadow executable");
    let path = fixture_path(&approved_bin, Some("shadow"));
    let completed = format!("{{\"type\":\"turn.completed\",{USAGE}}}\n");
    let cases = [
        (
            "completed",
            completed.as_str(),
            "",
            0,
            ResumeOutcome::Completed,
        ),
        (
            "approval",
            "{\"type\":\"item.started\"}\n",
            "Error: Cloud thread 4f8b2f2e-8c55-4f39-91e0-30f9c76c78d4 is waiting for approval or user input. Open it in an interactive client to continue.\n",
            1,
            ResumeOutcome::NeedsApprovalOrUserInput,
        ),
        (
            "user-input",
            "{\"type\":\"turn.started\"}\n",
            "Error: Cloud thread 4f8b2f2e-8c55-4f39-91e0-30f9c76c78d4 is waiting for approval or user input. Open it in an interactive client to continue.\n",
            1,
            ResumeOutcome::NeedsApprovalOrUserInput,
        ),
        (
            "approval-for-different-thread-is-ambiguous",
            "{\"type\":\"turn.started\"}\n",
            "Error: Cloud thread 11111111-1111-4111-8111-111111111111 is waiting for approval or user input.\n",
            1,
            ResumeOutcome::AmbiguousFailure,
        ),
        (
            "turn-failed-interruption-wording-is-ambiguous",
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"connection interrupted\"}}\n",
            "",
            1,
            ResumeOutcome::AmbiguousFailure,
        ),
        (
            "upstream-exit-1-without-terminal-event",
            "{\"type\":\"turn.started\"}\n",
            "",
            1,
            ResumeOutcome::AmbiguousFailure,
        ),
        (
            "exit-130-is-ambiguous",
            "{\"type\":\"turn.started\"}\n",
            "",
            130,
            ResumeOutcome::AmbiguousFailure,
        ),
        (
            "malformed-output",
            "not-json\n{\"type\":\"turn.started\"}\n",
            "",
            1,
            ResumeOutcome::AmbiguousFailure,
        ),
        (
            "ambiguous-exit",
            "{\"type\":\"turn.started\"}\n",
            "",
            7,
            ResumeOutcome::AmbiguousFailure,
        ),
        (
            "approval-text-with-success",
            completed.as_str(),
            "incidental: is waiting for approval or user input.\n",
            0,
            ResumeOutcome::Completed,
        ),
        (
            "corrupt-plus-completion",
            "not-json\n{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"cached_input_tokens\":0,\"output_tokens\":2,\"reasoning_output_tokens\":0}}\n",
            "",
            0,
            ResumeOutcome::AmbiguousFailure,
        ),
    ];

    for (name, stdout, stderr, exit_code, expected) in cases {
        let output = fixture.path().join(format!("{name}.jsonl"));
        write_fake_cli(
            &binary,
            &calls,
            &input,
            &cwd_capture,
            stdout,
            stderr,
            exit_code,
            None,
        );
        let outcome = resume_with(
            Some(path.clone()),
            cwd.clone(),
            THREAD_UUID,
            MESSAGE,
            &output,
        )
        .await
        .expect("transport invocation");

        assert_eq!(outcome, expected, "fixture {name}");
        assert_eq!(
            fs::read(&output).expect("persisted output"),
            stdout.as_bytes()
        );
        assert_eq!(
            fs::read(&input).expect("separate message input"),
            MESSAGE.as_bytes()
        );
        assert_eq!(
            fs::read_to_string(&cwd_capture).expect("explicit cwd"),
            cwd.to_string_lossy().to_string()
        );
        assert_eq!(fs::read_to_string(&calls).expect("invocation count"), "x");
        if cfg!(unix) {
            assert_eq!(
                fs::metadata(&output)
                    .expect("output metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        fs::remove_file(&calls).expect("reset invocation counter");
        fs::remove_file(&input).expect("reset input capture");
        fs::remove_file(&cwd_capture).expect("reset cwd capture");
    }
}

#[tokio::test]
async fn resume_sigint_process_exit_is_interrupted() {
    let fixture = tempfile::tempdir().expect("fake codex fixture");
    let binary = fixture.path().join("codex");
    let calls = fixture.path().join("calls");
    let input = fixture.path().join("input");
    let cwd_capture = fixture.path().join("cwd");
    let path = fixture_path(fixture.path(), None);
    let output = fixture.path().join("sigint.jsonl");
    write_fake_cli(
        &binary,
        &calls,
        &input,
        &cwd_capture,
        "{\"type\":\"turn.started\"}\n",
        "",
        0,
        Some("kill -INT $$"),
    );
    let executable = crate::codex_cloud_probe::resolve_codex_on_path(Some(&path))
        .expect("absolute fixture executable");
    let outcome = resume_blocking(
        &executable,
        Some(&path),
        Path::new(env!("CARGO_MANIFEST_DIR")),
        THREAD_UUID,
        MESSAGE,
        &output,
        Duration::from_secs(30),
    )
    .expect("SIGINT invocation");
    assert_eq!(outcome, ResumeOutcome::Interrupted);
    assert_eq!(
        fs::read_to_string(&calls).expect("single SIGINT invocation"),
        "x"
    );
    assert_eq!(
        fs::read(output).expect("partial SIGINT output"),
        b"{\"type\":\"turn.started\"}\n"
    );
}

#[tokio::test]
async fn stdout_is_persisted_before_the_second_burst_is_released() {
    let fixture = tempfile::tempdir().expect("fake codex fixture");
    let binary = fixture.path().join("codex");
    let calls = fixture.path().join("calls");
    let input = fixture.path().join("input");
    let cwd_capture = fixture.path().join("cwd");
    let release = fixture.path().join("release");
    let first = "{\"type\":\"turn.started\"}\n";
    let second = format!("{{\"type\":\"turn.completed\",{USAGE}}}\n");
    let stdout = format!("{first}{second}");
    let output = fixture.path().join("bursts.jsonl");
    let path = fixture_path(fixture.path(), None);
    let wait_for_release = format!(
        "deadline=$((SECONDS + 2)); while [ ! -e {} ]; do [ \"$SECONDS\" -lt \"$deadline\" ] || exit 97; done",
        shell_literal(&release.display().to_string())
    );
    write_fake_cli(
        &binary,
        &calls,
        &input,
        &cwd_capture,
        &stdout,
        "",
        0,
        Some(&wait_for_release),
    );

    let observer_output = output.clone();
    let observer_release = release.clone();
    let observer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if fs::metadata(&observer_output)
                .is_ok_and(|metadata| metadata.len() >= first.len() as u64)
            {
                fs::write(observer_release, b"release").expect("release second burst");
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("first stdout burst was not persisted within deadline");
    });
    let outcome = resume_with(
        Some(path),
        Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf(),
        THREAD_UUID,
        MESSAGE,
        &output,
    )
    .await
    .expect("transport invocation");
    observer.join().expect("output observer");
    assert_eq!(outcome, ResumeOutcome::Completed);
    assert_eq!(
        fs::read(output).expect("streamed output"),
        stdout.as_bytes()
    );
    assert_eq!(fs::read_to_string(calls).expect("single invocation"), "x");
}

#[cfg(target_os = "linux")]
#[test]
fn sink_write_failure_keeps_parsing_and_reports_error() {
    let output = fs::File::options()
        .write(true)
        .open("/dev/full")
        .expect("/dev/full");
    let mut sink = JsonlSink::new(output);
    sink.feed(format!("{{\"type\":\"turn.completed\",{USAGE}}}\n").as_bytes());
    let state = sink.finish();
    assert!(state.write_error.is_some());
    assert!(state.completed);
}

#[test]
fn sink_persists_partial_record_on_finish() {
    let fixture = tempfile::tempdir().expect("temporary output directory");
    let path = fixture.path().join("partial.jsonl");
    let output = thegn_core::fsperm::create_owner_only_exclusive(&path).expect("private output");
    let mut sink = JsonlSink::new(output);
    sink.feed(b"partial");
    let state = sink.finish();
    assert!(state.write_error.is_none());
    assert_eq!(fs::read(path).expect("retained bytes"), b"partial");
}

#[cfg(target_os = "linux")]
#[test]
fn resume_keeps_draining_stdout_after_destination_write_fails() {
    let fixture = tempfile::tempdir().expect("fake codex fixture");
    let binary = fixture.path().join("codex");
    let done = fixture.path().join("done");
    let after_output = format!(
        "yes '{{\"type\":\"turn.started\"}}' | head -n 20000; : > {}",
        shell_literal(&done.display().to_string())
    );
    write_fake_cli(
        &binary,
        &fixture.path().join("calls"),
        &fixture.path().join("input"),
        &fixture.path().join("cwd"),
        "",
        "",
        0,
        Some(&after_output),
    );
    let started = Instant::now();
    let result = resume_into(
        &binary,
        None,
        fixture.path(),
        THREAD_UUID,
        MESSAGE,
        fs::File::options()
            .write(true)
            .open("/dev/full")
            .expect("/dev/full"),
        Duration::from_secs(20),
    );
    assert!(result.is_err_and(|error| error.starts_with("codex_cloud_output_write_failed")));
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(done.is_file(), "fake CLI finished writing all stdout");
}

#[test]
fn resume_kills_hung_codex_after_deadline() {
    let fixture = tempfile::tempdir().expect("fake codex fixture");
    let binary = fixture.path().join("codex");
    let output = fixture.path().join("timeout.jsonl");
    let path = fixture_path(fixture.path(), None);
    let executable = binary.clone();
    let pidfile = fixture.path().join("pid");
    let script = format!(
        "sleep 600 & printf '%s' $! > {}; wait",
        shell_literal(&pidfile.display().to_string())
    );
    write_fake_cli(
        &binary,
        &fixture.path().join("calls"),
        &fixture.path().join("input"),
        &fixture.path().join("cwd"),
        "burst\n",
        "",
        0,
        Some(&script),
    );
    let started = Instant::now();
    let outcome = resume_blocking(
        &executable,
        Some(&path),
        fixture.path(),
        THREAD_UUID,
        MESSAGE,
        &output,
        Duration::from_millis(500),
    )
    .expect("bounded resume");
    assert_eq!(outcome, ResumeOutcome::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(fs::read(output).expect("partial output"), b"burst\n");
    let pid = fs::read_to_string(pidfile)
        .expect("grandchild PID")
        .parse::<u32>()
        .expect("numeric grandchild PID");
    let alive = std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .expect("check grandchild process");
    assert!(!alive.success(), "timed out process group was terminated");
}

#[allow(clippy::too_many_arguments)]
fn write_fake_cli(
    binary: &Path,
    calls: &Path,
    input: &Path,
    cwd_capture: &Path,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
    after_stdout: Option<&str>,
) {
    let split = stdout.find('\n').map_or(stdout.len(), |index| index + 1);
    let (first_burst, second_burst) = stdout.split_at(split);
    let script = format!(
        "#!/bin/bash\nprintf x >> {calls}\n[ \"$#\" -eq 5 ] || exit 91\n[ \"$1\" = exec ] || exit 92\n[ \"$2\" = --cloud ] || exit 93\n[ \"$3\" = --json ] || exit 94\n[ \"$4\" = resume ] || exit 95\n[ \"$5\" = {uuid} ] || exit 96\nprintf '%s' \"$PWD\" > {cwd_capture}\ncat > {input}\nprintf '%s' {first_burst}\n{after_stdout}\nprintf '%s' {second_burst}\nprintf '%s' {stderr} >&2\nexit {exit_code}\n",
        calls = shell_literal(&calls.display().to_string()),
        input = shell_literal(&input.display().to_string()),
        cwd_capture = shell_literal(&cwd_capture.display().to_string()),
        uuid = shell_literal(THREAD_UUID),
        first_burst = shell_literal(first_burst),
        second_burst = shell_literal(second_burst),
        stderr = shell_literal(stderr),
        after_stdout = after_stdout.unwrap_or(":"),
    );
    fs::write(binary, script).expect("write fake codex");
    fs::set_permissions(binary, fs::Permissions::from_mode(0o700))
        .expect("make fake codex executable");
}

fn fixture_path(directory: &Path, relative_first: Option<&str>) -> OsString {
    let mut directories = Vec::new();
    if let Some(relative_first) = relative_first {
        directories.push(PathBuf::from(relative_first));
    }
    directories.push(directory.to_path_buf());
    if let Some(path) = std::env::var_os("PATH") {
        directories.extend(std::env::split_paths(&path));
    }
    std::env::join_paths(directories).expect("fixture PATH")
}

fn shell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
