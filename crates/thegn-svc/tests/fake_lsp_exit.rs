//! `exit` must end the fake server even while the client keeps stdin open.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn exit_notification_terminates_process_with_stdin_open() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fake_lsp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn fake_lsp");
    let mut stdin = child.stdin.take().unwrap();
    let shutdown = r#"{"jsonrpc":"2.0","id":1,"method":"shutdown"}"#;
    write!(
        stdin,
        "Content-Length: {}\r\n\r\n{shutdown}",
        shutdown.len()
    )
    .unwrap();
    let body = r#"{"jsonrpc":"2.0","method":"exit"}"#;
    write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    stdin.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "fake_lsp exited unsuccessfully: {status}");
            return;
        }
        if Instant::now() > deadline {
            if let Err(error) = child.kill() {
                child.wait().expect("reap fake_lsp after failed kill");
                panic!("kill stuck fake_lsp: {error}");
            }
            child.wait().expect("reap stuck fake_lsp");
            panic!("fake_lsp ignored exit while stdin stayed open");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
