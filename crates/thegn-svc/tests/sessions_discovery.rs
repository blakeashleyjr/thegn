#![cfg(unix)]

use std::{
    collections::HashSet,
    ffi::CString,
    os::unix::ffi::OsStrExt,
    sync::mpsc,
    time::Duration,
};

use thegn_core::{config::UsageConfig, usage::UsageAccount};
use thegn_svc::sessions::{SessionFilter, discover};

const CLAUDE_HEAD: &str = concat!(
    r#"{"type":"user","cwd":"/home/u/code/thegn","message":{"role":"user","content":"Fix the bug"}}"#,
    "\n",
);

#[test]
fn discovery_ignores_fifo_and_symlink_entries_without_blocking() {
    let home = tempfile::tempdir().expect("temporary Claude home");
    let project = home.path().join("projects/p");
    std::fs::create_dir_all(&project).expect("Claude project directory");
    let real = project.join("real-uuid.jsonl");
    std::fs::write(&real, CLAUDE_HEAD).expect("real transcript fixture");

    let fifo = CString::new(project.join("fifo-uuid.jsonl").as_os_str().as_bytes())
        .expect("FIFO path has no nul byte");
    // SAFETY: `fifo` is a valid nul-terminated path and the mode is a valid
    // permission mask for the FIFO fixture.
    let result = unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) };
    assert_eq!(
        result,
        0,
        "create FIFO fixture: {}",
        std::io::Error::last_os_error()
    );

    std::os::unix::fs::symlink(&real, project.join("linked-uuid.jsonl"))
        .expect("symlink to valid transcript fixture");

    let cfg = thegn_core::config::Config {
        usage: UsageConfig {
            enabled: true,
            allow_network: false,
            discover_profiles: false,
            profile_roots: Vec::new(),
            providers: vec!["claude".into()],
            accounts: vec![UsageAccount {
                name: "test".into(),
                provider: "claude".into(),
                dir: home.path().display().to_string(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let records = discover(&cfg, &SessionFilter::default(), &HashSet::new());
        tx.send(records).expect("send discovery result");
    });
    let records = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("discovery blocked on a FIFO in the session store");
    let ids: Vec<&str> = records.iter().map(|record| record.id.as_str()).collect();
    assert_eq!(ids, ["real-uuid"], "only the regular transcript is listed");
}
