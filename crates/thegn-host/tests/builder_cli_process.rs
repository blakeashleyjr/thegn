#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "process integration tests invoke the actual CLI binary"
)]

use std::os::unix::fs::PermissionsExt as _;
use std::process::{Command, Output};

struct Fixture {
    root: tempfile::TempDir,
    config: std::path::PathBuf,
    bin: std::path::PathBuf,
    socket: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ssh = bin.join("ssh");
        std::fs::write(
            &ssh,
            r##"#!/bin/sh
if [ -z "$SSH_AUTH_SOCK" ] || [ ! -e "$SSH_AUTH_SOCK" ]; then
  printf '\033[31magent unavailable\033[0m\n' >&2
  exit 255
fi
if [ "$BUILDER_FIXTURE_MODE" = fail ]; then
  printf '\033[31mREMOTE_FAILURE\033[0m\n' >&2
  exit 1
fi
mem=8388608
running=0
queued=0
if [ "$BUILDER_FIXTURE_MODE" = busy ]; then running=1; queued=2; fi
if [ "$BUILDER_FIXTURE_MODE" = floor ]; then mem=1024; fi
printf '%s\n' 'NPROC=8' 'MEM_TOTAL_KB=16777216' "MEM_AVAIL_KB=$mem" 'LOAD1_MILLI=1200' 'DISK_FREE=21474836480' 'CONTAINERS=0' "RUNNING=$running" "QUEUED=$queued"
"##,
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            "[env.builder]\nplacement = \"ssh\"\n[env.builder.ssh]\nhost = \"build-host-1\"\ntransport = \"ssh\"\n[env.builder.builder]\nmin_free_ram_mib = 4096\n[env.second]\nplacement = \"ssh\"\n[env.second.ssh]\nhost = \"build-host-2\"\ntransport = \"ssh\"\n[env.second.builder]\n",
        )
        .unwrap();
        let socket = root.path().join("agent.sock");
        std::fs::write(&socket, "fixture agent socket marker").unwrap();
        Self {
            root,
            config,
            bin,
            socket,
        }
    }

    fn run(&self, args: &[&str], mode: &str, authenticated: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .env("HOME", self.root.path().join("home"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_CACHE_HOME", self.root.path().join("cache"))
            .env("THEGN_DIR", self.root.path().join("thegn"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("BUILDER_FIXTURE_MODE", mode)
            .arg("--config")
            .arg(&self.config)
            .args(args);
        if authenticated {
            command.env("SSH_AUTH_SOCK", &self.socket);
        }
        command.output().unwrap()
    }
}

fn json(output: &Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "thegn failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn builder_cli_status_and_list_emit_one_json_document_for_configured_inventory() {
    let fixture = Fixture::new();
    let list = json(&fixture.run(&["builder", "list", "--json"], "idle", true));
    assert_eq!(list["schema"], 1);
    assert_eq!(list["builders"].as_array().unwrap().len(), 2);

    let status = json(&fixture.run(&["builder", "status", "second", "--json"], "idle", true));
    assert_eq!(status["builders"].as_array().unwrap().len(), 1);
    assert_eq!(status["builders"][0]["env"], "second");
    assert_eq!(status["builders"][0]["state"], "up");
}

#[test]
fn builder_admit_queues_busy_work_and_preserves_floor_refusal_sample() {
    let fixture = Fixture::new();
    let queued = json(&fixture.run(&["builder", "admit", "builder", "--json"], "busy", true));
    assert_eq!(queued["decision"], "queue");
    assert_eq!(queued["jobs"]["queued"], 2);

    let refused = json(&fixture.run(&["builder", "admit", "builder", "--json"], "floor", true));
    assert_eq!(refused["decision"], "refuse");
    assert_eq!(refused["headroom"]["mem_available_kb"], 1024);
    assert!(refused["reason"].as_str().unwrap().contains("below"));
}

#[test]
fn builder_cli_requires_an_available_agent_and_sanitizes_only_text_output() {
    let fixture = Fixture::new();
    let text = fixture.run(&["builder", "status", "builder"], "idle", false);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    // The remote stderr tail drops ANSI CSI sequences before it reaches any
    // output (transport_error::stderr_tail), so neither form carries them.
    assert!(text.contains("agent unavailable"), "{text:?}");
    assert!(!text.contains('\u{1b}'));
    assert!(!text.contains("[31m"), "{text:?}");

    let json_output = fixture.run(&["builder", "status", "builder", "--json"], "idle", false);
    let report = json(&json_output);
    let reason = report["builders"][0]["reason"].as_str().unwrap();
    assert!(!reason.contains('\u{1b}'));
    assert!(!reason.contains("[31m"), "{reason:?}");
    assert!(reason.contains("agent unavailable"));
}

#[test]
fn failed_builder_probe_returns_refusal_with_original_remote_reason() {
    let fixture = Fixture::new();
    let report = json(&fixture.run(&["builder", "admit", "builder", "--json"], "fail", true));
    assert_eq!(report["decision"], "refuse");
    assert!(
        report["reason"]
            .as_str()
            .unwrap()
            .contains("REMOTE_FAILURE")
    );
    assert!(!report["reason"].as_str().unwrap().contains('\u{1b}'));
    assert!(!report["reason"].as_str().unwrap().contains("[31m"));
}
