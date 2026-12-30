//! `thegn lead pause` as a process with a remote server selected: what a script
//! and an operator read when the halt cannot be sent (THE-4798).

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

struct Machine {
    root: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["home/config", "runtime"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// `thegn lead <args>` on the dev channel (stable refuses `lead`) with only
    /// `env` selecting a server.
    #[expect(
        clippy::disallowed_methods,
        reason = "process integration test waits for its isolated CLI child"
    )]
    fn lead(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("THEGN_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(self.root.path())
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("home/config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env("THEGN_NO_MIGRATE", "1")
            .env("THEGN_CHANNEL", "dev")
            .envs(env.iter().copied())
            .arg("lead")
            .args(args)
            .output()
            .unwrap()
    }

    fn locally_paused(&self) -> bool {
        let db = thegn_core::db::Db::open_at(&self.path("state/thegn/thegn.db")).unwrap();
        thegn_core::automation_control::paused_strict(&db).unwrap()
    }
}

/// An address nothing listens on: bound once, then dropped.
fn unreachable_server() -> String {
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    gone.local_addr().unwrap().to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The one JSON document stdout must hold.
fn document(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("{error}: {stdout:?}\n{}", stderr(output)))
}

#[test]
fn an_unreachable_server_is_named_and_never_pauses_this_machine() {
    let machine = Machine::new();
    let server = unreachable_server();
    let remote = [
        ("THEGN_CONNECT", server.as_str()),
        ("THEGN_CONNECT_TOKEN", "tok"),
    ];

    let json = machine.lead(&["pause", "--json"], &remote);
    assert_eq!(json.status.code(), Some(1), "{}", stderr(&json));
    let outcome = document(&json);
    assert_eq!(outcome["halted"], false);
    assert_eq!(outcome["flag_set"], false);
    assert!(
        outcome["error"].as_str().unwrap().contains(&server),
        "{outcome}"
    );

    let human = machine.lead(&["pause"], &remote);
    assert_eq!(human.status.code(), Some(1));
    let message = stderr(&human);
    assert!(message.contains(&server), "{message}");
    assert!(message.contains("NOT paused"), "{message}");

    for verb in ["resume", "status"] {
        let output = machine.lead(&[verb], &remote);
        assert_eq!(output.status.code(), Some(1), "{verb}");
        let message = stderr(&output);
        assert!(message.contains(&server), "{verb}: {message}");
    }
    assert!(!machine.locally_paused());

    // Control: with no server selected the same command does set this flag.
    let local = machine.lead(&["pause", "--json"], &[]);
    assert_eq!(local.status.code(), Some(3), "{}", stderr(&local));
    assert!(machine.locally_paused());
}

#[test]
fn a_selection_without_a_token_still_prints_one_document() {
    let machine = Machine::new();
    let remote = [("THEGN_CONNECT", "http://127.0.0.1:1")];

    let json = machine.lead(&["pause", "--json"], &remote);
    assert_eq!(json.status.code(), Some(1), "{}", stderr(&json));
    let outcome = document(&json);
    assert_eq!(outcome["halted"], false);
    assert_eq!(outcome["flag_set"], false);
    assert_eq!(outcome["failure"], "connection_failed");
    let message = stderr(&json);
    for text in [outcome["error"].as_str().unwrap(), message.as_str()] {
        assert!(text.contains("NOT paused"), "{text}");
        assert!(text.contains("THEGN_CONNECT_TOKEN"), "{text}");
    }
    assert!(!machine.locally_paused());
}
