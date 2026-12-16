#![cfg(unix)]

use super::{ResumeOutcome, resume_blocking};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

const THREAD_UUID: &str = "4f8b2f2e-8c55-4f39-91e0-30f9c76c78d4";
const MESSAGE: &str = "follow-up with spaces, $dollars, and 'quotes'\nsecond line";

#[test]
fn resume_streams_exact_cli_output_and_classifies_documented_outcomes_once() {
    let fixture = tempfile::tempdir().expect("fake codex fixture");
    let binary = fixture.path().join("codex");
    let calls = fixture.path().join("calls");
    let input = fixture.path().join("input");
    let path = fixture_path(fixture.path());

    let completed = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"",
        "4f8b2f2e-8c55-4f39-91e0-30f9c76c78d4\"}\n",
        "{\"type\":\"turn.completed\",\"usage\":{}}\n"
    );
    let cases = [
        (
            "completed",
            completed,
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
            "interrupted",
            "{\"type\":\"turn.started\"}\n",
            "",
            130,
            ResumeOutcome::Interrupted,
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
    ];

    for (name, stdout, stderr, exit_code, expected) in cases {
        let output = fixture.path().join(format!("{name}.jsonl"));
        write_fake_cli(&binary, &calls, &input, stdout, stderr, exit_code);
        let outcome =
            resume_blocking("codex", Some(&path), THREAD_UUID, MESSAGE, &output)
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
        assert_eq!(fs::read_to_string(&calls).expect("invocation count"), "x");
        fs::remove_file(&calls).expect("reset invocation counter");
        fs::remove_file(&input).expect("reset input capture");
    }
}

fn write_fake_cli(
    binary: &Path,
    calls: &Path,
    input: &Path,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
) {
    let split = stdout.find('\n').map_or(stdout.len(), |index| index + 1);
    let (first_burst, second_burst) = stdout.split_at(split);
    let script = format!(
        "#!/bin/sh\nprintf x >> {calls}\n[ \"$#\" -eq 5 ] || exit 91\n[ \"$1\" = exec ] || exit 92\n[ \"$2\" = --cloud ] || exit 93\n[ \"$3\" = --json ] || exit 94\n[ \"$4\" = resume ] || exit 95\n[ \"$5\" = {uuid} ] || exit 96\ncat > {input}\nprintf '%s' {first_burst}\n/bin/sleep 0.02\nprintf '%s' {second_burst}\nprintf '%s' {stderr} >&2\nexit {exit_code}\n",
        calls = shell_literal(&calls.display().to_string()),
        input = shell_literal(&input.display().to_string()),
        uuid = shell_literal(THREAD_UUID),
        first_burst = shell_literal(first_burst),
        second_burst = shell_literal(second_burst),
        stderr = shell_literal(stderr),
    );
    fs::write(binary, script).expect("write fake codex");
    fs::set_permissions(binary, fs::Permissions::from_mode(0o700))
        .expect("make fake codex executable");
}

fn fixture_path(directory: &Path) -> OsString {
    let mut directories = vec![directory.to_path_buf()];
    if let Some(path) = std::env::var_os("PATH") {
        directories.extend(std::env::split_paths(&path));
    }
    std::env::join_paths(directories).expect("fixture PATH")
}

fn shell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
