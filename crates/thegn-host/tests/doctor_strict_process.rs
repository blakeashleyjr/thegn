#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture {
    _root: tempfile::TempDir,
    root: PathBuf,
}

fn strict_snapshot(name: &str) -> serde_json::Value {
    let source = match name {
        "healthy" => include_str!("../src/cmd/fixtures/doctor-strict-healthy.json"),
        "no-backend" => include_str!("../src/cmd/fixtures/doctor-strict-no-backend.json"),
        "update-available" => {
            include_str!("../src/cmd/fixtures/doctor-strict-update-available.json")
        }
        "ssh-no-persistence" => {
            include_str!("../src/cmd/fixtures/doctor-strict-ssh-no-persistence.json")
        }
        _ => unreachable!("fixed snapshot name"),
    };
    serde_json::from_str(source).unwrap()
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["home", "config", "state", "runtime", "bin"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        Self {
            root: root.path().to_path_buf(),
            _root: root,
        }
    }

    fn config(&self, name: &str, text: &str) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn command(&self, config: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            .env("THEGN_DIR", self.root.join("app"))
            .env("PATH", self.root.join("bin"))
            .args(["--config"])
            .arg(config)
            .args(args);
        command
    }

    fn run(&self, config: &Path, args: &[&str]) -> Output {
        #[expect(
            clippy::disallowed_methods,
            reason = "process integration test executes the real doctor CLI"
        )]
        let output = self.command(config, args).output().unwrap();
        output
    }

    fn cache_update_result(&self, result: &str) {
        let path = self.root.join("state/thegn/update-check.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let checked_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let include_prereleases = env!("CARGO_PKG_VERSION").contains('-');
        let latest = if result != "release_found" {
            "null"
        } else if include_prereleases {
            "\"9999999.0.0-alpha.1\""
        } else {
            "\"9999999.0.0\""
        };
        std::fs::write(
            path,
            format!(r#"{{"checked_at":{checked_at},"latest":{latest},"stable_latest":{latest},"prerelease_latest":{latest},"include_prereleases":{include_prereleases},"last_check":"{result}"}}"#),
        )
        .unwrap();
    }
}

#[test]
fn doctor_strict_process_exit_codes_follow_production_text_and_json_paths() {
    let fixture = Fixture::new();
    let healthy = fixture.config(
        "healthy.toml",
        "[update]\ncheck = false\n\n[sandbox]\nenabled = false\n",
    );
    let missing_backend = fixture.config(
        "no-backend.toml",
        "[update]\ncheck = false\n\n[sandbox]\nenabled = true\nbackend = \"auto\"\nbackend_chain = []\nisolation_floor = \"shared-kernel\"\n",
    );
    let update_enabled = fixture.config(
        "update-enabled.toml",
        "[update]\ncheck = true\n\n[sandbox]\nenabled = false\n",
    );
    fixture.cache_update_result("release_found");

    for (config, json, strict, expected, snapshot) in [
        (&healthy, false, true, 0, None),
        (&healthy, true, true, 0, Some("healthy")),
        (&missing_backend, false, true, 1, None),
        (&missing_backend, true, true, 1, Some("no-backend")),
        (&missing_backend, false, false, 0, None),
        (&missing_backend, true, false, 0, None),
        (&update_enabled, true, true, 0, Some("update-available")),
    ] {
        let mut args = vec!["doctor"];
        if strict {
            args.push("--strict");
        }
        if json {
            args.push("--json");
        }
        let output = fixture.run(config, &args);
        assert_eq!(output.status.code(), Some(expected), "{args:?}");
        if json && strict {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["strict"]["ok"], expected == 0);
            let snapshot = strict_snapshot(snapshot.expect("JSON strict case has snapshot"));
            let expected_strict = snapshot.get("strict").unwrap_or(&snapshot);
            assert_eq!(
                report["strict"]["violations"],
                expected_strict["violations"]
            );
            if config == &update_enabled {
                assert_eq!(report["update_check"]["enabled"], true);
                assert!(
                    report["update"]["version"]
                        .as_str()
                        .unwrap()
                        .starts_with("9999999.0.0")
                );
            }
        }
    }
}

#[test]
fn doctor_process_reports_empty_and_failed_update_checks_in_text_and_json() {
    let fixture = Fixture::new();
    let config = fixture.config(
        "update-enabled.toml",
        "[update]\ncheck = true\n\n[sandbox]\nenabled = false\n",
    );
    for (result, phrase) in [
        ("no_release_found", "no release found"),
        ("request_error", "request error"),
    ] {
        fixture.cache_update_result(result);
        let text = fixture.run(&config, &["doctor"]);
        assert!(String::from_utf8_lossy(&text.stdout).contains(phrase));
        let json = fixture.run(&config, &["doctor", "--json"]);
        let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        assert_eq!(report["update_check"]["result"], phrase);
    }
}

#[test]
fn plain_ssh_with_only_remote_mosh_server_fails_the_production_strict_path() {
    let fixture = Fixture::new();
    let ssh = fixture.root.join("bin/ssh");
    std::fs::write(&ssh, "#!/bin/sh\nprintf '__TG_MISS__'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = fixture.config(
        "ssh.toml",
        "[update]\ncheck = false\n\n[sandbox]\nenabled = false\n\n[env.example]\nplacement = \"ssh\"\n\n[env.example.ssh]\nhost = \"example-host\"\ntransport = \"ssh\"\n",
    );
    let output = fixture.run(&config, &["doctor", "--strict", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ssh_persistence"][0]["status"], "not_persistent");
    assert_eq!(
        report["strict"]["violations"][0]["check"],
        "ssh_persistence"
    );
    assert_eq!(
        report["strict"]["violations"][0],
        strict_snapshot("ssh-no-persistence")["violations"][0]
    );
}

/// The documented "Linux VM on a Mac" config, taken from the help page itself.
fn documented_vm_config() -> String {
    let page = include_str!("../../../docs/help/builders.md");
    let section = page
        .split("## Linux VM on a Mac\n")
        .nth(1)
        .expect("VM section");
    let block = section.split("```toml\n").nth(1).expect("VM config block");
    block.split("```").next().unwrap().to_owned()
}

#[test]
fn documented_vm_config_validates() {
    let fixture = Fixture::new();
    let config = fixture.config("vm.toml", &documented_vm_config());
    // An empty directory as the repo keeps this checkout's own overlay out.
    let repo = fixture.root.join("home");
    let output = fixture.run(
        &config,
        &["config", "validate", "--repo", repo.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn doctor_tells_a_stopped_vm_from_an_unreachable_jump_host() {
    use std::os::unix::fs::PermissionsExt;

    const VM_DOWN: &str = "jump host reachable, target not reachable behind it";
    const JUMP_DOWN: &str = "jump host not reachable";

    let fixture = Fixture::new();
    let config = fixture.config(
        "vm.toml",
        &format!(
            "[update]\ncheck = false\n\n[sandbox]\nenabled = false\n\n{}",
            documented_vm_config()
        ),
    );
    let ssh = fixture.root.join("bin/ssh");
    for (script, jump_reachable, shown, absent) in [
        // Only connections that go through the jump host fail.
        (
            "#!/bin/sh\ncase \" $* \" in *\" -J \"*) exit 255 ;; esac\nexit 0\n",
            true,
            VM_DOWN,
            JUMP_DOWN,
        ),
        ("#!/bin/sh\nexit 255\n", false, JUMP_DOWN, VM_DOWN),
    ] {
        std::fs::write(&ssh, script).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let output = fixture.run(&config, &["doctor"]);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains(shown), "{text}");
        assert!(!text.contains(absent), "{text}");

        let output = fixture.run(&config, &["doctor", "--json"]);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let rows = report["ssh_persistence"].as_array().unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            assert_eq!(row["reachable"], false, "{row}");
            assert_eq!(row["jump_host_reachable"], jump_reachable, "{row}");
        }
    }
}
