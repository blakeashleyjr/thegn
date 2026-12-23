use super::*;
use anyhow::anyhow;

fn runtime(prefix: &[&str]) -> OciRuntime {
    OciRuntime::new(prefix.iter().map(|part| (*part).to_string()).collect())
}

fn ports(values: &[u16]) -> BTreeSet<u16> {
    values.iter().copied().collect()
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn pick_runtime_uses_the_only_runtime_that_reached() {
    let result = pick_runtime(
        "thegn-app",
        vec![
            (runtime(&["podman"]), Reach::Reached(ports(&[3000]))),
            (runtime(&["docker"]), Reach::Absent),
            (runtime(&["sudo", "-n", "podman"]), Reach::Absent),
        ],
    )
    .unwrap();

    assert_eq!(result, (names(&["podman"]), ports(&[3000])));
}

#[test]
fn pick_runtime_refuses_a_name_reached_in_two_runtimes() {
    let result = pick_runtime(
        "thegn-app",
        vec![
            (runtime(&["podman"]), Reach::Reached(ports(&[3000]))),
            (runtime(&["docker"]), Reach::Reached(ports(&[8080]))),
        ],
    );

    let Err(error) = result else {
        panic!("same-named containers in two runtimes must be refused");
    };
    let refusal = error
        .downcast_ref::<AmbiguousRuntime>()
        .expect("ambiguous reach must retain its typed refusal");
    assert_eq!(refusal.runtimes, names(&["podman", "docker"]));
    let message = error.to_string();
    assert!(message.contains("thegn-app"));
    assert!(message.contains("podman"));
    assert!(message.contains("docker"));
}

#[test]
fn pick_runtime_is_blocked_by_an_unknown_probe() {
    let result = pick_runtime(
        "thegn-app",
        vec![
            (runtime(&["podman"]), Reach::Reached(ports(&[3000]))),
            (
                runtime(&["docker"]),
                Reach::Unknown("vpn: subprocess timed out after 10s".into()),
            ),
        ],
    );

    let Err(error) = result else {
        panic!("unknown reachability must block selecting a runtime");
    };
    assert!(error.downcast_ref::<AmbiguousRuntime>().is_none());
    assert!(error.to_string().contains("docker"));
    assert!(error.to_string().contains("timed out"));
}

#[test]
fn pick_runtime_without_any_reach_is_an_error() {
    let result = pick_runtime(
        "thegn-app",
        vec![
            (runtime(&["podman"]), Reach::Absent),
            (runtime(&["docker"]), Reach::Absent),
        ],
    );

    let Err(error) = result else {
        panic!("no runtime reach must be an error");
    };
    assert!(error.to_string().contains("no OCI runtime could reach"));
}

#[test]
fn classify_probe_treats_a_missing_runtime_binary_as_absent() {
    let missing = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound))
        .context("vpn: spawn docker");
    assert_eq!(classify_probe(Err(missing)), Reach::Absent);
    assert_eq!(classify_probe(Ok((false, String::new()))), Reach::Absent);
    assert_eq!(
        classify_probe(Ok((true, "LISTEN 0 4096 0.0.0.0:3000 0.0.0.0:*\n".into()))),
        Reach::Reached(ports(&[3000]))
    );
}

#[test]
fn classify_probe_keeps_a_timeout_unknown() {
    let result = classify_probe(Err(anyhow!("vpn: subprocess timed out after 10s")));

    assert!(matches!(result, Reach::Unknown(reason) if reason.contains("timed out")));
}

#[test]
fn probe_runtimes_asks_every_runtime_at_once_and_keeps_their_order() {
    // Each probe holds until all three are in flight (or a bounded wait runs
    // out), so probing in turn would leave every probe alone and fail here.
    let in_flight = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    let all_started = std::sync::Arc::new(std::sync::Condvar::new());
    let runtimes = vec![
        runtime(&["podman"]),
        runtime(&["docker"]),
        runtime(&["sudo", "-n", "podman"]),
    ];
    let expected = runtimes.len();

    let outcomes = probe_runtimes(runtimes, move |probed| {
        let mut started = in_flight.lock().unwrap();
        *started += 1;
        all_started.notify_all();
        let (started, _) = all_started
            .wait_timeout_while(started, std::time::Duration::from_secs(2), |started| {
                *started < expected
            })
            .unwrap();
        if *started < expected {
            Reach::Unknown(format!("only {} probes in flight", *started))
        } else if probed.prefix == names(&["docker"]) {
            Reach::Reached(ports(&[8080]))
        } else {
            Reach::Absent
        }
    });

    assert_eq!(
        outcomes,
        vec![
            (runtime(&["podman"]), Reach::Absent),
            (runtime(&["docker"]), Reach::Reached(ports(&[8080]))),
            (runtime(&["sudo", "-n", "podman"]), Reach::Absent),
        ]
    );
}

#[test]
fn probe_runtimes_marks_a_refused_worker_unknown_and_keeps_other_workers_joined() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let first_started = std::sync::Arc::new(AtomicBool::new(false));
    let first_started_lock = std::sync::Arc::new((
        std::sync::Mutex::new(false),
        std::sync::Condvar::new(),
    ));
    let first_started_worker = std::sync::Arc::clone(&first_started_lock);
    let first_started_spawner = std::sync::Arc::clone(&first_started_lock);
    let first_started_probe = std::sync::Arc::clone(&first_started);
    let spawns = std::cell::Cell::new(0usize);
    let runtimes = vec![
        runtime(&["podman"]),
        runtime(&["docker"]),
        runtime(&["sudo", "-n", "podman"]),
    ];

    let outcomes = probe_runtimes_with(
        runtimes,
        move |probed| {
            if probed.prefix == names(&["podman"]) {
                first_started_probe.store(true, Ordering::SeqCst);
                let (lock, condvar) = &*first_started_worker;
                *lock.lock().unwrap() = true;
                condvar.notify_all();
                Reach::Reached(ports(&[3000]))
            } else {
                Reach::Absent
            }
        },
        move |name, work| {
            let spawn = spawns.get();
            spawns.set(spawn + 1);
            if spawn == 0 {
                return thegn_core::thread_name::try_spawn_named(name, work);
            }
            // Refuse only after the earlier worker has actually started, so the
            // call also proves that started workers are joined and reported.
            let (lock, condvar) = &*first_started_spawner;
            let started = lock.lock().unwrap();
            let (_started, _) = condvar
                .wait_timeout_while(started, std::time::Duration::from_secs(2), |started| {
                    !*started
                })
                .unwrap();
            Err(std::io::Error::other("fixture thread limit"))
        },
    );

    assert!(first_started.load(Ordering::SeqCst));
    assert_eq!(outcomes.len(), 3);
    assert_eq!(
        outcomes[0],
        (runtime(&["podman"]), Reach::Reached(ports(&[3000])))
    );
    assert!(matches!(
        &outcomes[1].1,
        Reach::Unknown(reason) if reason.contains("failed to start")
    ));
    assert!(matches!(&outcomes[2].1, Reach::Unknown(reason) if reason.contains("failed to start")));
    // Unknown answers still refuse selection, but the call returned normally.
    assert!(pick_runtime("thegn-app", outcomes).is_err());

    // A later resolution in the same process is unaffected by the refusal.
    let retried = probe_runtimes(vec![runtime(&["docker"])], |_| {
        Reach::Reached(ports(&[8080]))
    });
    assert_eq!(
        retried,
        vec![(runtime(&["docker"]), Reach::Reached(ports(&[8080])))]
    );
    assert!(pick_runtime("thegn-app", retried).is_ok());
}

#[test]
fn probe_runtimes_reports_a_panicking_probe_as_unknown() {
    let outcomes = probe_runtimes(vec![runtime(&["podman"]), runtime(&["docker"])], |probed| {
        assert!(probed.prefix != names(&["docker"]), "fixture probe panic");
        Reach::Reached(ports(&[3000]))
    });

    assert_eq!(outcomes[0].1, Reach::Reached(ports(&[3000])));
    assert!(matches!(&outcomes[1].1, Reach::Unknown(reason) if reason.contains("panicked")));
    // An unknown probe still blocks selection, as for a timed-out runtime.
    assert!(pick_runtime("thegn-app", outcomes).is_err());
}

#[test]
fn ss_probe_cmd_prefers_ss_then_netstat() {
    let c = ss_probe_cmd();
    assert_eq!(c[0], "sh");
    assert_eq!(c[1], "-c");
    assert!(c[2].contains("ss -ltnH"));
    assert!(c[2].contains("netstat -ltn"));
    // `|| true` keeps the exec exit 0 so a missing tool reads as "no ports".
    assert!(c[2].ends_with("|| true"));
}

#[test]
fn exec_bridge_argv_enters_netns_and_dials_loopback() {
    let argv = exec_bridge_argv(&["podman".into()], "tg-app-feat", 3000);
    assert_eq!(argv[0], "podman");
    assert_eq!(argv[1], "exec");
    assert_eq!(argv[2], "-i"); // interactive: stdio is the bridge
    assert_eq!(argv[3], "tg-app-feat");
    // The bridge dials the container's own loopback (reachable from inside the
    // netns), not a host-visible address.
    let script = argv.last().unwrap();
    assert!(script.contains("TCP:127.0.0.1:3000"));
    assert!(script.contains("socat"));
    assert!(script.contains("nc 127.0.0.1 3000"));
}

/// Run the bridge script under `sh` with fake `socat`/`nc` on PATH that log
/// their invocation; returns the log.
#[cfg(unix)]
fn run_bridge_with(socat_exit: Option<i32>, missing_interpreter: bool) -> String {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let tools = dir.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    let write_tool = |name: &str, exit: i32| {
        let path = tools.join(name);
        let interpreter = if missing_interpreter && name == "socat" {
            "#!/missing/fixture-interpreter"
        } else {
            "#!/bin/sh"
        };
        std::fs::write(
            &path,
            format!("{interpreter}\necho {name} >> calls.log\nexit {exit}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    if let Some(exit) = socat_exit {
        write_tool("socat", exit);
    }
    write_tool("nc", 0);
    run_bridge_script_in(dir.path())
}

/// Run the bridge script in `dir` with only `dir/tools` on PATH, so a socat
/// installed on the test host cannot stand in for a fake; returns the log the
/// fakes (shell builtins only) append to.
#[cfg(unix)]
fn run_bridge_script_in(dir: &std::path::Path) -> String {
    let script = exec_bridge_argv(&["podman".into()], "c", 3000)
        .pop()
        .unwrap();
    std::process::Command::new("/bin/sh")
        .args(["-c", &script])
        .current_dir(dir)
        .env("PATH", "./tools")
        .stdin(std::process::Stdio::null())
        .status()
        .unwrap();
    std::fs::read_to_string(dir.join("calls.log")).expect("fake bridge tools must write calls.log")
}

/// socat before 1.8 accepts only `-d`, `-dd`, ... as debug options: any other
/// `-d<x>` prints the usage text and exits 1 without opening an address.
#[cfg(unix)]
#[test]
fn bridge_passes_socat_only_options_that_releases_before_1_8_accept() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let tools = dir.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    let socat = tools.join("socat");
    std::fs::write(
        &socat,
        concat!(
            "#!/bin/sh\n",
            "for arg in \"$@\"; do\n",
            "  case \"$arg\" in\n",
            "    -d|-dd|-ddd|-dddd) ;;\n",
            "    -d*) echo \"usage $arg\" >> calls.log; exit 1 ;;\n",
            "  esac\n",
            "done\n",
            "echo \"socat $*\" >> calls.log\n",
        ),
    )
    .unwrap();
    std::fs::set_permissions(&socat, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        run_bridge_script_in(dir.path()),
        "socat STDIO TCP:127.0.0.1:3000\n"
    );
}

#[cfg(unix)]
#[test]
fn bridge_does_not_redial_through_nc_after_socat_ran() {
    // socat exits 1 when the bridged connection ends with a reset; that must
    // not open a second connection through nc.
    assert_eq!(run_bridge_with(Some(1), false), "socat\n");
    assert_eq!(run_bridge_with(Some(0), false), "socat\n");
}

#[cfg(unix)]
#[test]
fn bridge_falls_back_to_nc_when_socat_is_missing() {
    assert_eq!(run_bridge_with(None, false), "nc\n");
}

#[cfg(unix)]
#[test]
fn bridge_falls_back_to_nc_when_socat_cannot_start() {
    assert_eq!(run_bridge_with(Some(0), true), "nc\n");
}

#[test]
fn exec_bridge_argv_preserves_sudo_prefix() {
    let argv = exec_bridge_argv(&["sudo".into(), "-n".into(), "podman".into()], "c", 8080);
    assert_eq!(&argv[..4], &["sudo", "-n", "podman", "exec"]);
}
