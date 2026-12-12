#![cfg(unix)]

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use thegn_core::testenv::{IsolatedState, state_env_all};

const FIRST_FRAME_DEADLINE: Duration = Duration::from_secs(60);

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the process test waits for and reaps its isolated TUI child"
)]
fn fresh_repo_first_launch_emits_no_merge_guard_prompt_before_first_frame() {
    let state = IsolatedState::new();
    let repo = state.root().join("repo");
    let template = state.root().join("empty-template");
    let runtime = state.root().join("runtime");
    std::fs::create_dir(&repo).expect("create repository directory");
    std::fs::create_dir(&template).expect("create empty git template directory");
    std::fs::create_dir(&runtime).expect("create private runtime directory");
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
        .expect("restrict runtime directory permissions");
    let init = thegn_core::util::git_cmd(&repo)
        .args(["init", "--quiet", "--template"])
        .arg(&template)
        .output()
        .expect("initialize fresh repository");
    assert!(
        init.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize {
            rows: 50,
            cols: 160,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open first-launch PTY");
    let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_thegn"));
    command.cwd(&repo);
    command.env_clear();
    for (key, value) in state_env_all(state.root()) {
        command.env(key, value);
    }
    command.env(
        "PATH",
        std::env::var_os("PATH").expect("PATH is required for the launch child"),
    );
    command.env("XDG_RUNTIME_DIR", &runtime);
    // env_clear drops NEXTEST; without it the child's THE-744 guard treats the
    // temp XDG_STATE_HOME as the real state root and refuses to open the DB.
    if let Some(nextest) = std::env::var_os("NEXTEST") {
        command.env("NEXTEST", nextest);
    }
    command.env("TERM", "xterm-256color");
    command.env("THEGN_DIR", state.root().join(".thegn"));
    command.env(thegn_core::util::THEGN_CONFIG_DIR_ENV, "");
    // This process test exercises merge-guard startup, not local sandbox
    // availability; keep the first frame independent of host user namespaces.
    command.env("THEGN_SANDBOX_ENABLED", "0");
    command.env("THEGN_BENCH_FIRST_FRAME_EXIT", "1");

    let mut child = pair
        .slave
        .spawn_command(command)
        .expect("spawn thegn in fresh repo");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("clone PTY reader");
    let output = Arc::new(Mutex::new(Vec::new()));
    let output_by_reader = Arc::clone(&output);
    let reader_thread = thread::Builder::new()
        .name("merge-guard-first-launch-pty".into())
        .spawn(move || {
            let mut buffer = [0_u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => output_by_reader
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend_from_slice(&buffer[..count]),
                }
            }
        })
        .expect("start PTY output reader");

    let deadline = Instant::now() + FIRST_FRAME_DEADLINE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let kill_result = child.kill();
                let _status = child.wait().expect("reap timed-out first-launch child");
                reader_thread.join().expect("join PTY reader after timeout");
                panic!(
                    "first launch did not reach its first frame within {FIRST_FRAME_DEADLINE:?}; \
                     kill result: {kill_result:?}; output: {}",
                    String::from_utf8_lossy(
                        &output
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    )
                );
            }
            Err(error) => {
                let kill_result = child.kill();
                let wait_result = child.wait();
                reader_thread
                    .join()
                    .expect("join PTY reader after poll error");
                panic!(
                    "could not poll first-launch child: {error}; kill: {kill_result:?}; \
                     wait: {wait_result:?}"
                );
            }
        }
    };
    reader_thread.join().expect("join PTY output reader");
    assert!(
        status.success(),
        "first launch failed with code {}; output: {}",
        status.exit_code(),
        String::from_utf8_lossy(
            &output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        )
    );

    let output = output
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let output = String::from_utf8_lossy(&output);
    assert!(
        !output.contains("Install it? [y/N]"),
        "fresh-repo launch wrote the merge-guard prompt before the first frame: {output}"
    );

    let common = thegn_core::util::git_common_dir(&repo);
    assert_eq!(thegn_core::merge_guard::consent(&common), None);
    assert!(
        !common
            .join("hooks")
            .join(thegn_core::merge_guard::HOOK_NAME)
            .exists(),
        "first launch without recorded consent must leave the hook uninstalled"
    );
}
