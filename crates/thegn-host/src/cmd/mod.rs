//! Non-interactive CLI verbs folded into the single `thegn`(=`thegn`) binary.
//!
//! These are the user-facing commands that used to live in the standalone
//! `thegn-cli` crate and had no zellij coupling — `pr`, `issue`, `diff`,
//! `list`, `repos`, `recent`, `config`. The plugin-bridge commands (status/
//! stats/theme/hints/workspaces/worktrees/snapshot/activity) were deleted with
//! the zellij substrate: the native host computes all of that in-process.
//!
//! Each verb is a thin shell over `thegn-core`; `run.rs` (the compositor) is
//! the default when no subcommand is given.

pub mod agent;
pub mod agent_spawn;
pub mod api;
pub mod attach;
pub mod automations;
pub mod autopilot;
pub mod batteries_doctor;
pub mod browser;
pub mod builder;
pub mod bundle;
pub mod ci;
pub mod config;
pub mod config_health;
pub mod creds;
pub mod daemon;
pub mod db;
pub mod debug;
pub mod diff;
pub mod disk;
pub mod dispatch;
pub mod dispatch_commit;
pub mod doctor;
pub(crate) mod doctor_exposure;
pub(crate) mod doctor_lead;
pub(crate) mod doctor_local_agents;
pub(crate) mod doctor_placement;
pub(crate) mod doctor_posture;
pub mod doctor_remote;
pub(crate) mod doctor_share;
pub mod env;
pub mod env_adopt;
pub mod env_disown;
pub mod env_image;
pub mod env_pool;
pub mod env_reap;
pub mod env_status;
pub mod env_sync_retry;
pub mod events;
pub mod fleet;
pub mod fleet_inspect;
pub mod fleet_lanes;
pub mod fleet_remotes;
pub mod forward;
pub mod host;
pub mod inbox;
pub mod info;
pub mod instance;
pub mod integrate;
pub(crate) mod integrate_order;
pub mod issue;
pub mod issue_tracker;
pub mod job;
pub mod job_failures;
pub mod job_shim;
pub mod kaneo;
pub mod keys;
pub mod land;
pub mod lead;
pub mod list;
pub mod logs;
pub mod map;
pub mod mcp;
pub mod mcp_proxy_cmd;
pub mod merge;
pub mod notify;
pub mod open;
pub mod pair;
pub mod placement;
pub mod plugin;
pub mod pr;
pub mod pr_queue;
pub mod project;
pub mod proxy;
pub mod release;
pub mod repo_forget;
pub mod repos;
pub mod sandbox;
pub mod sandbox_containers;
pub mod sandbox_profile;
pub mod scrub;
pub mod search;
pub mod secret;
pub mod session;
pub mod session_brief;
pub mod session_fork;
pub mod session_move;
mod session_move_prefs;
pub mod session_tmp_warn;
pub mod session_track;
pub mod share;
pub mod skills;
pub mod skills_doctor;
pub mod stop;
pub mod supervise;
pub mod target;
pub mod theme;
pub mod usage;
pub mod views;
pub mod voice;
pub mod worker;
pub mod wt;
pub mod wt_batch;
pub mod wt_prune;
pub mod zone;

use std::path::{Path, PathBuf};
use std::process::Command;

/// Exit-code contract for scripting. `anyhow` errors default to [`EXIT_ERROR`];
/// commands opt into the other codes deliberately (retryable and not-found
/// errors are downcast by the top-level process wrapper). Scripts branch on
/// these — treat them as a stable API.
pub const EXIT_OK: i32 = 0;
/// Generic failure.
pub const EXIT_ERROR: i32 = 1;
/// Transient/retryable failure (e.g. a host provision step worth re-running).
pub const EXIT_RETRYABLE: i32 = 2;
/// The named target (repo, worktree, branch, …) does not exist.
pub const EXIT_NOT_FOUND: i32 = 3;
/// `automations pause` / `lead pause` only: the pause flag is set, but the halt
/// is incomplete or unconfirmed. Not 2, which `clap` also uses for usage errors.
pub const EXIT_KILL_SWITCH_INCOMPLETE: i32 = 3;

/// Typed [`EXIT_KILL_SWITCH_INCOMPLETE`] error, downcast in `main()`.
#[derive(Debug)]
pub struct KillSwitchIncomplete;

impl std::fmt::Display for KillSwitchIncomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("automations kill switch incomplete")
    }
}

impl std::error::Error for KillSwitchIncomplete {}

/// Typed "target does not exist" error: `bail!`-compatible via `anyhow`, and
/// downcast in `main()` to map the process exit code to [`EXIT_NOT_FOUND`]
/// while cmd functions stay plain `anyhow::Result`.
#[derive(Debug)]
pub struct NotFound(pub String);

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFound {}

/// A command failed for a transient reason and should be retried by a
/// supervisor. The original error is retained so the command's diagnostic is
/// not reduced to an exit code.
#[derive(Debug)]
pub struct Retryable(pub anyhow::Error);

impl std::fmt::Display for Retryable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for Retryable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Emit one machine-readable JSON document on stdout (compact, single line, no
/// ANSI). Control and Unicode format characters use `\u` escapes, so the
/// terminal never receives them raw (THE-507); the parsed value is unchanged.
/// The `--json` convention for list-shaped read commands: exactly one document
/// per invocation, shape treated as a stable API. (`notify list --json`
/// predates this and stays NDJSON; `doctor --json` keeps its object; `wt prune
/// --json` streams NDJSON through [`emit_json_record`].)
pub fn emit_json<T: serde::Serialize>(value: &T) -> anyhow::Result<()> {
    thegn_core::outln!("{}", serialize_terminal_json(value)?);
    Ok(())
}

/// [`emit_json`] for one line of a stream that may be cut short (`wt prune
/// --json`). The line and its newline reach stdout in a single write, so the
/// caller can stop between records and leave only whole lines behind.
pub fn emit_json_record<T: serde::Serialize>(value: &T) -> anyhow::Result<()> {
    thegn_core::out::record(&serialize_terminal_json(value)?);
    Ok(())
}

fn serialize_terminal_json<T: serde::Serialize>(value: &T) -> anyhow::Result<String> {
    let json = serde_json::to_string(value)?;
    Ok(thegn_core::pipeline_report::json_terminal_safe(&json).into_owned())
}

/// Resolve the worktree a command targets: explicit arg; else the cwd's git
/// toplevel when it is a different Git root than `$THEGN_WORKTREE`; else
/// `$THEGN_WORKTREE`; else the cwd toplevel; else the cwd.
///
/// `$THEGN_WORKTREE` is the **host-canonical** path the parent thegn injects. In
/// a local sandbox the worktree is bind-mounted at that same real path, so it
/// exists and is used as-is. On a **remote sprite** the worktree is mounted at a
/// *different* local path (e.g. `/home/sprite/workspace`), so the host path does
/// not exist here — trusting it blindly breaks every worktree-scoped command
/// (`merge add`, `land`, `wt`, `disk`, …). Guard on existence so a stale host
/// path falls through to the git toplevel of the cwd; remote sprites then work
/// out of the box.
pub fn resolve_worktree(arg: Option<String>) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env_wt = std::env::var("THEGN_WORKTREE").ok(); // best-effort: optional input: the variable may legitimately be unset
    resolve_worktree_from(arg, env_wt, &cwd)
}

/// Pure core of [`resolve_worktree`] (env/cwd read out) so the fallthrough is
/// unit-testable. A `$THEGN_WORKTREE` that doesn't exist locally (a remote
/// sprite's host path) is skipped in favor of the cwd's git toplevel.
fn resolve_worktree_from(arg: Option<String>, env_wt: Option<String>, cwd: &Path) -> PathBuf {
    if let Some(arg) = arg {
        return absolute_worktree_arg(&arg, cwd);
    }
    let env_wt = env_wt.map(PathBuf::from).filter(|p| p.exists());
    let top = thegn_core::repo::toplevel(cwd);
    match (top, env_wt) {
        // An inherited `$THEGN_WORKTREE` for a distinct Git root must not beat
        // the checkout the user `cd`'d into (including a nested checkout).
        (Some(top), Some(env)) => {
            let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            let (top_c, env_c) = (canon(&top), canon(&env));
            if top_c == env_c { env } else { top }
        }
        (Some(top), None) => top,
        (None, Some(env)) => env,
        (None, None) => cwd.to_path_buf(),
    }
}

/// An explicit `--worktree` value in the form recorders key rows by: an
/// absolute path is kept verbatim (it may name a remote host path that does not
/// exist here); an existing relative local Git path resolves to its worktree
/// root, other relative paths are canonicalized or left lexically joined.
pub(crate) fn absolute_worktree_arg(arg: &str, cwd: &Path) -> PathBuf {
    // Re-collecting the components drops a trailing slash and `.` segments, so
    // `/repo/` keys the same row as `/repo` (THE-3296).
    let path: PathBuf = Path::new(arg).components().collect();
    if path.is_absolute() {
        return thegn_core::repo::worktree_root_for_cwd(&path).unwrap_or(path);
    }
    let joined = cwd.join(&path);
    let resolved = joined.canonicalize().unwrap_or(joined);
    thegn_core::repo::worktree_root_for_cwd(&resolved).unwrap_or(resolved)
}

/// Yes/no confirmation (gum if present, else a y/N stdin prompt).
#[allow(clippy::disallowed_macros)] // a raw interactive prompt, not a log line
pub fn confirm(message: &str) -> bool {
    if thegn_core::util::have("gum") {
        // CLI path: interactive confirm prompt, no event loop.
        #[expect(clippy::disallowed_methods)]
        return Command::new("gum")
            .args(["confirm", message])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    eprint!("{message} [y/N] ");
    use std::io::{BufRead, Write};
    let _ = std::io::stderr().flush(); // best-effort: flush: display-only
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim(), "y" | "Y" | "yes" | "YES")
}

#[cfg(test)]
mod resolve_worktree_tests {
    use super::{absolute_worktree_arg, resolve_worktree_from, serialize_terminal_json};
    use std::path::{Path, PathBuf};

    #[test]
    fn terminal_json_emitter_escapes_hostile_text_and_round_trips_values() {
        let value = serde_json::json!({
            "title": "PR\nname\u{202e}\u{00ad}\u{fff9}",
            "ref": "feat\u{202e}ure",
            "url": "https://example.com/界"
        });
        let bytes = serialize_terminal_json(&value).unwrap();
        assert!(!bytes.contains('\n'));
        assert!(!bytes.contains('\u{202e}'));
        assert!(!bytes.contains('\u{00ad}'));
        assert!(!bytes.contains('\u{fff9}'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&bytes).unwrap(),
            value
        );
    }

    #[test]
    fn explicit_arg_wins() {
        let got = resolve_worktree_from(
            Some("/some/arg".into()),
            Some("/env".into()),
            Path::new("/cwd"),
        );
        assert_eq!(got, PathBuf::from("/some/arg"));
    }

    #[test]
    fn explicit_relative_arg_is_made_absolute_against_the_cwd() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("r");
        git_repo(&repo);
        let canon = repo.canonicalize().unwrap();
        let got = resolve_worktree_from(Some(".".into()), None, &repo);
        assert_eq!(got, canon);
        let got = resolve_worktree_from(Some("r".into()), Some("/env".into()), t.path());
        assert_eq!(got, canon);
        let sub = repo.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(absolute_worktree_arg(".", &sub), canon);
        // A relative path that does not exist is still anchored to the cwd.
        assert_eq!(
            absolute_worktree_arg("missing/wt", Path::new("/cwd")),
            PathBuf::from("/cwd/missing/wt")
        );
    }

    fn git_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        // Test fixture: a one-shot synchronous `git init`, no event loop.
        #[expect(clippy::disallowed_methods)]
        let out = thegn_core::util::git_cmd(dir)
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    #[test]
    fn env_worktree_same_repo_wins_over_subdir_cwd() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("r");
        git_repo(&repo);
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let got = resolve_worktree_from(None, Some(repo.to_string_lossy().into()), &sub);
        assert_eq!(got, repo);
    }

    #[test]
    fn cwd_repo_beats_env_worktree_of_other_repo() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        git_repo(&a);
        git_repo(&b);
        let got = resolve_worktree_from(None, Some(a.to_string_lossy().into()), &b);
        assert_eq!(got.canonicalize().unwrap(), b.canonicalize().unwrap());
    }

    #[test]
    fn env_worktree_used_when_cwd_not_a_repo() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a");
        git_repo(&a);
        let plain = t.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let got = resolve_worktree_from(None, Some(a.to_string_lossy().into()), &plain);
        assert_eq!(got, a);
    }

    #[test]
    fn existing_env_worktree_is_used() {
        // A $THEGN_WORKTREE that exists (a local sandbox's bind-mounted path).
        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();
        let got = resolve_worktree_from(
            None,
            Some(dir_path.to_string_lossy().into()),
            Path::new("/nonexistent/cwd"),
        );
        assert_eq!(got, dir_path);
    }

    #[test]
    fn nonexistent_env_worktree_falls_through() {
        // The remote-sprite case: the host path isn't mounted here, so it must be
        // ignored rather than trusted. The cwd does not exist inside the owned
        // tempdir, so git cannot discover a repository above it; resolution lands
        // on that cwd itself — never the dead path.
        let cwd = tempfile::tempdir().unwrap();
        let cwd_path = cwd.path().join("not-a-repo");
        let dead = "/definitely/not/here/thegn-xyz";
        let got = resolve_worktree_from(None, Some(dead.into()), &cwd_path);
        assert_ne!(got, PathBuf::from(dead));
        assert_eq!(got, cwd_path);
    }
}
