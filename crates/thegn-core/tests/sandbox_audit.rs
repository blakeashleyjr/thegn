//! Suite I — Audit trail (Tier 1 for DB; Tier 2 for no-podman smoke).
//!
//! Tests container_events insert/query/prune semantics using in-memory SQLite,
//! plus a no-panic smoke test for sandbox_events spawn without podman.

use thegn_core::db::Db;
use thegn_core::store::WorktreeAuxStore;

#[path = "support/bounded_run.rs"]
mod bounded_run;

fn db() -> Db {
    Db::open_memory().unwrap()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

// ── I1: insert + query round-trip ────────────────────────────────────────────

#[test]
fn i1_container_events_round_trip() {
    let db = db();
    let n = now();
    db.insert_container_event("/wt/feat", n, "exec", Some("cargo build"), None)
        .unwrap();
    db.insert_container_event("/wt/feat", n + 1, "exec", Some("git status"), Some(0))
        .unwrap();
    db.insert_container_event("/wt/feat", n + 2, "die", None, Some(137))
        .unwrap();

    let events = db.container_events("/wt/feat", 10).unwrap();
    assert_eq!(events.len(), 3);
    // Newest first.
    assert_eq!(events[0].kind, "die");
    assert_eq!(events[0].exit_code, Some(137));
    assert_eq!(events[1].detail.as_deref(), Some("git status"));
    assert_eq!(events[1].exit_code, Some(0));
    assert_eq!(events[2].detail.as_deref(), Some("cargo build"));
}

// ── I2: prune removes old rows across worktrees ──────────────────────────────

#[test]
fn i2_prune_removes_old_rows_across_worktrees() {
    let db = db();
    let n = now();
    // Old events for /wt/a (8 days ago).
    for i in 0..5i64 {
        db.insert_container_event("/wt/a", n - 8 * 86400 + i, "exec", Some("old"), None)
            .unwrap();
    }
    // Recent events for /wt/b.
    for i in 0..3i64 {
        db.insert_container_event("/wt/b", n + i, "exec", Some("recent"), None)
            .unwrap();
    }
    // Prune older than 7 days.
    let removed = db.prune_container_events(7 * 24 * 3600).unwrap();
    assert_eq!(removed, 5, "all 5 old events should be pruned");
    assert!(
        db.container_events("/wt/a", 10).unwrap().is_empty(),
        "/wt/a events should all be pruned"
    );
    assert_eq!(
        db.container_events("/wt/b", 10).unwrap().len(),
        3,
        "/wt/b events must be untouched"
    );
}

// ── I3: limit is honoured ────────────────────────────────────────────────────

#[test]
fn i3_limit_honoured() {
    let db = db();
    let n = now();
    for i in 0..15i64 {
        db.insert_container_event("/wt/feat", n + i, "exec", None, None)
            .unwrap();
    }
    let ten = db.container_events("/wt/feat", 10).unwrap();
    assert_eq!(ten.len(), 10, "limit=10 must return exactly 10 rows");
}

// The parent test launches this same test binary through the real bwrap argv.
// Keeping the assertions in a child test means they observe the pane's procfs,
// network namespace, HOME mount and socket view rather than the host test runner.
#[cfg(target_os = "linux")]
#[test]
fn sealed_bwrap_payload_observes_confinement() {
    if std::env::var_os("THEGN_SANDBOX_AUDIT_PAYLOAD").is_none() {
        return;
    }

    use std::net::{TcpStream, ToSocketAddrs};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}:")).map(str::to_owned))
            .unwrap_or_else(|| panic!("{name} missing from /proc/self/status"))
            .trim()
            .to_owned()
    };
    assert_eq!(field("CapEff"), "0000000000000000");
    assert_eq!(field("CapBnd"), "0000000000000000");
    assert_eq!(field("NoNewPrivs"), "1");

    let home = std::env::var("HOME").unwrap();
    let entries = std::fs::read_dir(&home)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        entries.is_empty(),
        "sealed HOME contains host entries: {entries:?}"
    );

    let loopback_listener = std::env::var("THEGN_AUDIT_LOOPBACK_LISTENER").unwrap();
    assert!(
        TcpStream::connect_timeout(&loopback_listener.parse().unwrap(), Duration::from_secs(1))
            .is_err(),
        "host loopback listener is reachable at {loopback_listener}"
    );
    let routes = std::fs::read_to_string("/proc/net/route").unwrap();
    assert!(
        !routes
            .lines()
            .skip(1)
            .any(|line| line.split_whitespace().nth(1) == Some("00000000")),
        "sandbox has a default IPv4 route"
    );
    assert!(
        TcpStream::connect_timeout(
            &"1.1.1.1:443".parse().unwrap(),
            Duration::from_secs(1)
        )
        .is_err(),
        "public IP route is reachable"
    );
    assert!(
        !("example.com", 443)
            .to_socket_addrs()
            .is_ok_and(|mut addresses| addresses.next().is_some()),
        "DNS resolved a public hostname"
    );

    let socket = std::env::var("THEGN_AUDIT_SOCKET").unwrap();
    assert!(
        UnixStream::connect(&socket).is_err(),
        "the daemon control socket is reachable at {socket}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sealed_bwrap_real_backend_enforces_the_claimed_controls() {
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::process::Command;
    use thegn_core::config::{FileAccess, Network};
    use thegn_core::sandbox::{Backend, Mount, SandboxSpec, enter_argv_guarded_background};

    if bounded_run::sandbox_backend_forced_none()
        || std::env::var_os("CI").is_some()
        || std::env::var_os("SKIP_SANDBOX_E2E").is_some()
        || !thegn_core::util::have("bwrap")
    {
        return;
    }

    let host_home = std::env::var_os("HOME").expect("test runner HOME is required");
    let private_home = tempfile::tempdir_in(std::path::PathBuf::from(host_home))
        .expect("create isolated test HOME");
    fs::write(private_home.path().join("host-canary"), "must be hidden").unwrap();

    let control_dir = tempfile::tempdir().unwrap();
    let host_socket = control_dir.path().join("control.sock");
    let _listener = UnixListener::bind(&host_socket).unwrap();
    thegn_core::sandbox_control_guard::publish_control_socket_dir(
        control_dir.path().to_path_buf(),
    );

    let worktree = std::env::current_dir().unwrap();
    let payload = std::env::current_exe().unwrap();
    let guest_payload = "/thegn-sandbox-audit";
    let loopback_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let loopback_address = loopback_listener.local_addr().unwrap().to_string();
    let guest_socket_dir = "/run/thegn-audit-control";
    let guest_socket = format!("{guest_socket_dir}/control.sock");
    let command = format!(
        "{} --exact sealed_bwrap_payload_observes_confinement --nocapture",
        shell_quote(guest_payload)
    );
    let spec = SandboxSpec {
        backend: Backend::Bwrap,
        worktree: worktree.clone(),
        mounts: vec![
            Mount {
                host: worktree.to_string_lossy().into_owned(),
                dest: worktree.to_string_lossy().into_owned(),
                ro: true,
                cache: false,
            },
            Mount {
                host: payload.to_string_lossy().into_owned(),
                dest: guest_payload.into(),
                ro: true,
                cache: false,
            },
            Mount {
                host: control_dir.path().to_string_lossy().into_owned(),
                dest: guest_socket_dir.into(),
                ro: false,
                cache: false,
            },
        ],
        network: Network::None,
        read_only_root: true,
        no_new_privileges: true,
        drop_capabilities: vec!["ALL".into()],
        file_access: FileAccess::Worktree,
        seal_home: Some(private_home.path().to_string_lossy().into_owned()),
        env: vec![
            ("HOME".into(), private_home.path().to_string_lossy().into_owned()),
            ("THEGN_SANDBOX_AUDIT_PAYLOAD".into(), "1".into()),
            ("THEGN_AUDIT_SOCKET".into(), guest_socket),
            ("THEGN_AUDIT_LOOPBACK_LISTENER".into(), loopback_address),
        ],
        name: "sealed-audit-bwrap".into(),
        ..SandboxSpec::default()
    };
    let entered = enter_argv_guarded_background(&spec, &command)
        .expect("sealed bwrap entry should pass launch admission");
    let argv = entered.argv();
    let output = bounded_run::output(Command::new(&argv[0]).args(&argv[1..]))
        .expect("run the bwrap confinement audit");
    assert!(
        output.status.success(),
        "sealed bwrap audit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
