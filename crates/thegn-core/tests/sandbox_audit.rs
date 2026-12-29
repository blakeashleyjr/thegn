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
    let host_canary = std::env::var("THEGN_AUDIT_HOST_CANARY").unwrap();
    assert!(
        std::fs::read_to_string(&host_canary).is_err(),
        "sealed sandbox can read host HOME canary at {host_canary}"
    );
    assert!(
        std::env::var_os("THEGN_CONTROL_SOCKET").is_none(),
        "THEGN_CONTROL_SOCKET must be unset in the sealed payload"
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
    let ipv6_routes = std::fs::read_to_string("/proc/net/ipv6_route").unwrap();
    assert!(
        !ipv6_routes.lines().any(|line| {
            line.split_whitespace().next() == Some("00000000000000000000000000000000")
        }),
        "sandbox has a default IPv6 route"
    );
    assert!(
        TcpStream::connect_timeout(&"1.1.1.1:443".parse().unwrap(), Duration::from_secs(1))
            .is_err(),
        "public IP route is reachable"
    );
    assert!(
        TcpStream::connect_timeout(
            &"[2606:4700:4700::1111]:443".parse().unwrap(),
            Duration::from_secs(1)
        )
        .is_err(),
        "public IPv6 route is reachable"
    );
    assert!(
        !("sandbox-audit.invalid", 443)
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
    use thegn_core::config::{SandboxBackend, SandboxProfile};
    use thegn_core::placement::Placement;
    use thegn_core::remote::GitLoc;

    if !thegn_core::testenv::require_or_skip("bwrap on PATH", thegn_core::util::have("bwrap")) {
        return;
    }
    let userns_available = std::process::Command::new("unshare")
        .args(["-Ur", "true"])
        .status()
        .is_ok_and(|status| status.success());
    if !thegn_core::testenv::require_or_skip(
        "unprivileged user namespaces for bwrap",
        userns_available,
    ) {
        return;
    }

    let fixture = tempfile::tempdir().unwrap();
    let private_home = fixture.path().join("home");
    let worktree = fixture.path().join("worktree");
    let runtime_dir = worktree.join("runtime");
    let control_dir = runtime_dir.join("thegn");
    fs::create_dir_all(&private_home).unwrap();
    fs::create_dir_all(&control_dir).unwrap();
    let host_canary = private_home.join("host-canary");
    fs::write(&host_canary, "must be hidden").unwrap();
    // SAFETY: nextest runs each test in its own process; no other test reads these paths.
    unsafe {
        std::env::set_var("HOME", &private_home);
        std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);
    }
    let host_socket = control_dir.join("control.sock");
    let _listener = UnixListener::bind(&host_socket).unwrap();

    let payload = std::env::current_exe().unwrap();
    let guest_payload = "/thegn-sandbox-audit";
    let loopback_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let loopback_address = loopback_listener.local_addr().unwrap().to_string();
    let command = format!(
        "{} --exact sealed_bwrap_payload_observes_confinement --nocapture",
        shell_quote(guest_payload)
    );
    let cfg = thegn_core::config::SandboxConfig {
        enabled: true,
        backend: SandboxBackend::Bwrap,
        limits: thegn_core::config::SandboxLimits {
            cpu_total: Some("off".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let loc = GitLoc::Local(worktree.clone());
    let Some(mut spec) = thegn_core::sandbox::resolve_placed(
        &cfg,
        &loc,
        "sealed-audit-bwrap",
        SandboxProfile::Sealed,
        Placement::Local,
    )
    .ok()
    .flatten() else {
        assert!(!thegn_core::testenv::require_or_skip(
            "a resolvable sealed bwrap spec",
            false,
        ));
        return;
    };
    spec.mounts.push(thegn_core::sandbox::Mount {
        host: payload.to_string_lossy().into_owned(),
        dest: guest_payload.into(),
        ro: true,
        cache: false,
    });
    spec.env.extend([
        ("THEGN_SANDBOX_AUDIT_PAYLOAD".into(), "1".into()),
        (
            "THEGN_AUDIT_SOCKET".into(),
            host_socket.to_string_lossy().into_owned(),
        ),
        (
            "THEGN_AUDIT_HOST_CANARY".into(),
            host_canary.to_string_lossy().into_owned(),
        ),
        (
            "THEGN_CONTROL_SOCKET".into(),
            host_socket.to_string_lossy().into_owned(),
        ),
        ("THEGN_AUDIT_LOOPBACK_LISTENER".into(), loopback_address),
    ]);
    let entered = thegn_core::sandbox::enter_argv_guarded_background(&spec, &command)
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
