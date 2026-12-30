//! Sandbox workspace-dir resolution keyed on the sandbox user's real `$HOME`.
//!
//! The provisioning "Prepare workspace" step, the pane's `cd`, chrome's git/fs
//! reads (via the persisted `GitLoc`), and the "already-provisioned" marker
//! checks must all agree on ONE workdir. The default can't be a fixed path: a
//! sandbox may run as any user, and only that user's `$HOME` is writable — a
//! bare `/workspace` at the root fs fails the provisioning `mkdir` with EACCES.
//! (machine0's stock NixOS image logs in as `nix`, HOME=`/home/nix`; ubuntu
//! images as `ubuntu`; others as root. The run-as user is a property of the
//! image, not of thegn.)
//!
//! So provisioning probes the sandbox `$HOME` once (or reuses a valid cached
//! value for a locally marked provisioned sandbox) and caches it here (a tiny
//! per-sandbox state file, same pattern as `machine0_bridge`'s (ip,user) cache);
//! every workdir consumer resolves against that cache so they stay consistent
//! across the process and across restarts (the file persists). An explicit
//! `[env.<name>.provider] workdir` always wins and short-circuits the cache.

use std::path::{Path, PathBuf};

use thegn_core::config::EnvProviderConfig;
use thegn_svc::provider::Provider;

/// The root of the per-sandbox provider state: `$XDG_STATE_HOME/thegn/provider`.
/// This is the DB's own resolver (not `thegn_dir()`, which follows `$HOME`), so
/// every process of one instance agrees on it — a session opened from a Claude
/// profile shell (`HOME=~/.claude-profiles/x`) sees the markers the daemon wrote.
fn state_root() -> PathBuf {
    thegn_core::util::xdg_state_home().join("thegn/provider")
}

fn cache_dir() -> PathBuf {
    state_root().join("sandbox-home")
}

/// The pre-THE-2040 location under `thegn_dir()` (`$HOME`-relative).
fn legacy_cache_dir() -> PathBuf {
    thegn_core::util::thegn_dir().join("sandbox-home")
}

/// Create (owner-only) and hold `state_root()/<sub>`. The anchor is the
/// instance's `$XDG_STATE_HOME/thegn` (the DB dir, trusted, may itself resolve
/// through a symlink); `provider/<sub>` beneath it is walked without following
/// links and pinned by the returned handle.
fn private_state_dir(sub: &str) -> std::io::Result<thegn_core::fsperm::PrivateDir> {
    let anchor = thegn_core::util::xdg_state_home().join("thegn");
    std::fs::create_dir_all(&anchor)?;
    thegn_core::fsperm::ensure_private_dir_beneath(&anchor, &Path::new("provider").join(sub))
}

/// Records of the automatic close checkpoints, one file per sandbox (see
/// `crate::agent_teardown::auto_checkpoint`).
pub(crate) fn auto_checkpoints_dir() -> PathBuf {
    state_root().join("auto-checkpoints")
}

/// `auto_checkpoints_dir`, created owner-only.
pub(crate) fn private_auto_checkpoints_dir() -> std::io::Result<thegn_core::fsperm::PrivateDir> {
    private_state_dir("auto-checkpoints")
}

fn cache_file(id: &str) -> PathBuf {
    // The sandbox id is already a filesystem-safe token (repo/worktree tokens +
    // a path-hash), so use it verbatim.
    cache_dir().join(id)
}

/// Whether `h` is a plausible absolute `$HOME`: an absolute path with no interior
/// whitespace. The whitespace check is load-bearing — an ssh client diagnostic
/// that leaks into the probe's captured stream (e.g. `ControlSocket <path> already
/// exists, disabling multiplexing`) concatenates onto the real home and yields a
/// space-containing token that `starts_with('/')` alone would wrongly accept and
/// cache, poisoning every later workdir lookup.
fn is_valid_home(h: &str) -> bool {
    h.starts_with('/') && !h.chars().any(char::is_whitespace)
}

/// Record the sandbox's resolved `$HOME` so later workdir lookups (pane, chrome,
/// marker) match what provisioning used. Best-effort: the cache is an
/// optimization — a miss just falls back to the bare default until re-probed.
pub fn cache_home(id: &str, home: &str) {
    let home = home.trim();
    if !is_valid_home(home) {
        return;
    }
    // best-effort: cache write (a failure just costs a later re-probe)
    let _ = private_state_dir("sandbox-home")
        .and_then(|dir| dir.write_owner_only_atomic(id, home.as_bytes()));
}

/// The cached sandbox `$HOME`, if provisioning recorded one. Rejects a
/// previously-poisoned value (interior whitespace) so a bad cache written by an
/// older build self-heals to the bare default until the next provision re-probes.
///
/// Falls back to the legacy `thegn_dir()` location. Lookups deliberately do not
/// promote legacy values: doing so can race cache invalidation and restore a
/// stale home after teardown.
pub fn cached_home(id: &str) -> Option<String> {
    let read = |path: PathBuf| {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| is_valid_home(s))
    };
    if let Some(home) = read(cache_file(id)) {
        return Some(home);
    }
    read(legacy_cache_dir().join(id))
}

/// The default workspace dir under a sandbox `$HOME` (the repo clone root).
pub fn default_workdir(home: &str) -> String {
    format!("{}/workspace", home.trim_end_matches('/'))
}

/// Prefix `cmd` with a `cd` into the provisioned workdir for a managed-PROVIDER
/// pane. Its ssh/exec session lands at the login user's `$HOME` and no prefix cds
/// to the workspace (only the sprite native-exec path does), so `shell_inner`'s
/// `direnv exec .` would run at `$HOME` (no `.envrc`) and never enter the devShell
/// — the machine0 bare `sh` at `/home/nix`. No-op for `clean-shell` (the bare
/// escape hatch) or a non-provider placement.
///
/// An explicit `[env.<name>.provider] workdir` (`explicit_workdir`, non-empty)
/// always wins, matching where provisioning cloned the repo. Otherwise, before
/// the home is cached locally (e.g. this host never ran the provision), the
/// `cd` targets the REMOTE `$HOME/workspace` — `$HOME` is expanded by the
/// provider's shell, not here — falling back to the bare `/workspace`.
pub fn with_workdir_cd(
    choice: &str,
    placement: Option<&thegn_core::placement::Placement>,
    explicit_workdir: &str,
    cmd: String,
) -> String {
    if choice == "clean-shell" {
        return cmd;
    }
    let Some(thegn_core::placement::Placement::Provider(p)) = placement else {
        return cmd;
    };
    let explicit = explicit_workdir.trim();
    if !explicit.is_empty() {
        let wd = thegn_core::util::sh_quote(explicit);
        return format!("cd {wd} 2>/dev/null; {cmd}");
    }
    let Some(home) = cached_home(&p.id) else {
        return format!("cd \"$HOME/workspace\" 2>/dev/null || cd /workspace 2>/dev/null; {cmd}");
    };
    let wd = thegn_core::util::sh_quote(&default_workdir(&home));
    format!("cd {wd} 2>/dev/null; {cmd}")
}

// --- local "provisioned" marker -------------------------------------------
//
// A cheap, LOCAL record (a tiny file, no network) that a sandbox `id` completed
// its full provisioning (repo clone + toolchain + the remote `.tg` marker). The
// authoritative signal is the REMOTE marker, but reading it costs a network
// round-trip — unsafe on the event loop (the 0%-idle invariant). This local
// mirror lets the on-loop attach path (`spawn_worktree_shell_pane` → `launch_spec`)
// cheaply refuse to drop a BARE shell onto an unprovisioned provider VM. It's
// set at provision completion and cleared on teardown; a stale/missing marker is
// self-correcting — a false "unprovisioned" just routes through the (idempotent)
// materialize provision, which re-sets it.

fn provisioned_dir() -> PathBuf {
    state_root().join("provisioned")
}

/// The pre-THE-2042 marker location under `thegn_dir()` (`$HOME`-relative).
fn legacy_provisioned_dir() -> PathBuf {
    thegn_core::util::thegn_dir().join("provisioned")
}

/// Record that sandbox `id` finished provisioning (local mirror of the remote
/// `.tg` marker). Best-effort — a missed write costs one extra idempotent
/// re-provision.
pub fn mark_provisioned(id: &str) {
    // best-effort: cache write: a miss just costs one idempotent re-provision
    let _ = private_state_dir("provisioned").and_then(|dir| dir.write_owner_only_atomic(id, b"1"));
}

/// Whether sandbox `id` has the LOCAL provisioned marker — a cheap file stat,
/// safe to call on the event loop (unlike the network remote-marker read).
/// A marker found only at the legacy `thegn_dir()` location counts, and is
/// promoted into the shared state dir (best-effort).
pub fn is_provisioned_locally(id: &str) -> bool {
    if provisioned_dir().join(id).exists() {
        return true;
    }
    if legacy_provisioned_dir().join(id).exists() {
        mark_provisioned(id);
        return true;
    }
    false
}

/// Check either marker location without promoting legacy state.
pub fn is_provisioned_locally_read_only(id: &str) -> bool {
    provisioned_dir().join(id).exists() || legacy_provisioned_dir().join(id).exists()
}

/// Drop the local provisioned marker (sandbox destroyed/recycled) so a recreated
/// bare VM under the same id isn't treated as provisioned.
/// Removes both the shared-state marker and any legacy `thegn_dir()` one, so a
/// stale legacy marker can't be re-promoted. The cached sandbox `$HOME` (new
/// and legacy) goes too: a sandbox recreated under the same id may boot a
/// different image (ubuntu → nixos), so the old home would point every workdir
/// lookup at a non-existent dir until the next provision re-probed. The
/// automatic-checkpoint record goes as well: a recreated sandbox can reuse ids.
pub fn clear_provisioned(id: &str) {
    let checkpoints = auto_checkpoints_dir();
    if checkpoints.is_dir()
        && let Err(error) = thegn_core::fsperm::open_private_dir(&checkpoints)
            .and_then(|dir| dir.remove_file(id))
    {
        tracing::debug!(target: "thegn::provider", %id, %error, "could not clear the automatic checkpoint record");
    }
    // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    let _ = thegn_core::fsperm::open_private_dir(&provisioned_dir())
        .and_then(|dir| dir.remove_file(id));
    let _ = std::fs::remove_file(legacy_provisioned_dir().join(id)); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    let _ = thegn_core::fsperm::open_private_dir(&cache_dir()).and_then(|dir| dir.remove_file(id));
    let _ = open_legacy_cache_dir().and_then(|dir| dir.remove_file(id)); // best-effort: cleanup: no-follow pinned legacy cache dir
}

/// Pin the legacy cache dir no-follow. A pre-THE-2040 dir was created with
/// default permissions, which `open_private_dir` refuses; tighten a real
/// directory (never a symlink) to owner-only first so its stale home can
/// still be invalidated.
fn open_legacy_cache_dir() -> std::io::Result<thegn_core::fsperm::PrivateDir> {
    let dir = legacy_cache_dir();
    match thegn_core::fsperm::open_private_dir(&dir) {
        Err(error)
            if error.kind() == std::io::ErrorKind::PermissionDenied
                && std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) =>
        {
            thegn_core::fsperm::restrict_dir_to_owner(&dir)?;
            thegn_core::fsperm::open_private_dir(&dir)
        }
        other => other,
    }
}

/// The sandbox login's real `$HOME` (absolute), via one cheap exec. Falls back to
/// `/root` when the probe fails or returns a non-absolute path (the historical
/// default). Sites the workspace + personal-layer uploads under the actual login
/// user's home, whatever the image boots as (`nix`, `ubuntu`, root, …).
pub fn probe_sandbox_home(provider: &Provider, id: &str) -> String {
    // Wrap `$HOME` in sentinels and extract exactly what's between them. A bare
    // `printf %s "$HOME"` has no delimiter, so any junk that leaks into the
    // captured stream — notably the ssh client's `ControlSocket <path> already
    // exists, disabling multiplexing` mux warning — concatenates directly onto
    // the path (`/home/nix` → `/home/nixControlSocket /run/...`), producing a
    // bogus workdir whose provisioning `mkdir` fails with EACCES. The markers
    // survive leading/trailing leakage; whitespace validation is the backstop.
    const PRE: &str = "<<THEGN_HOME:";
    const POST: &str = ":THEGN_HOME>>";
    crate::agent::block_on_provider(|| async {
        provider
            .run_exec(
                id,
                &[
                    "/bin/sh".to_string(),
                    "-lc".to_string(),
                    format!("printf '{PRE}%s{POST}' \"$HOME\""),
                ],
                None,
                &[],
            )
            .await
    })
    .ok()
    .and_then(|(_, out)| extract_home(&out))
    .filter(|h| is_valid_home(h))
    .unwrap_or_else(|| "/root".to_string())
}

/// Pull the `$HOME` value out of the sentinel-wrapped probe output, tolerating
/// arbitrary leading/trailing junk (leaked ssh mux diagnostics). Returns `None`
/// when the markers are absent (probe genuinely failed).
fn extract_home(out: &str) -> Option<String> {
    const PRE: &str = "<<THEGN_HOME:";
    const POST: &str = ":THEGN_HOME>>";
    let start = out.find(PRE)? + PRE.len();
    let rest = &out[start..];
    let end = rest.find(POST)?;
    Some(rest[..end].trim().to_string())
}

/// Provisioning entry point: reuse a valid cached `$HOME` for a locally marked
/// provisioned sandbox, otherwise probe and cache it, then return `(home,
/// workdir)` — the home for personal-layer uploads and the effective workspace
/// dir (explicit `[env] workdir` config wins, else `<home>/workspace`).
pub fn probe_and_resolve(
    provider: &Provider,
    id: &str,
    pc: &EnvProviderConfig,
) -> (String, String) {
    probe_and_resolve_with(|| probe_sandbox_home(provider, id), id, pc)
}

fn probe_and_resolve_with(
    provider_probe: impl FnOnce() -> String,
    id: &str,
    pc: &EnvProviderConfig,
) -> (String, String) {
    let home = if is_provisioned_locally(id) {
        cached_home(id)
            .filter(|home| is_valid_home(home))
            .unwrap_or_else(provider_probe)
    } else {
        provider_probe()
    };
    cache_home(id, &home);
    let w = pc.workdir.trim();
    let workdir = if w.is_empty() {
        default_workdir(&home)
    } else {
        w.to_string()
    };
    (home, workdir)
}

/// Resolve the sandbox workdir for `pc`'s env, keyed on the sandbox `id`: an
/// explicit `workdir` config wins; else the cached-`$HOME`-relative default
/// (`<home>/workspace`); else the bare [`EnvProviderConfig::sync_workdir`]
/// fallback (`/workspace`) when no home is cached yet (before the first
/// provision — where the marker is absent anyway, so a provision runs and
/// populates the cache).
pub fn resolve(pc: &EnvProviderConfig, id: &str) -> String {
    let w = pc.workdir.trim();
    if !w.is_empty() {
        return w.to_string();
    }
    match cached_home(id) {
        Some(home) => default_workdir(&home),
        None => pc.sync_workdir(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EnvProviderConfig, cache_file, cache_home, cached_home, clear_provisioned, default_workdir,
        extract_home, is_provisioned_locally, is_provisioned_locally_read_only, is_valid_home,
        legacy_cache_dir, legacy_provisioned_dir, mark_provisioned, probe_and_resolve_with,
        provisioned_dir, resolve, with_workdir_cd,
    };

    // These tests mutate process-global env (HOME / THEGN_DIR / XDG_STATE_HOME)
    // only through `testenv::IsolatedState`, which holds the crate-wide
    // `testenv::ENV_LOCK` and restores every state key on drop (even on panic).

    fn pc(provider: &str, workdir: &str) -> EnvProviderConfig {
        EnvProviderConfig {
            api_version: None,
            provider: provider.into(),
            workdir: workdir.into(),
            ..Default::default()
        }
    }

    fn provider_placement(id: &str) -> thegn_core::placement::Placement {
        thegn_core::placement::Placement::Provider(thegn_core::placement::ProviderPlacement {
            provider: "machine0".into(),
            id: id.into(),
            interactive_prefix: vec![],
            control_prefix: vec![],
            up_command: vec![],
            down_command: vec![],
        })
    }

    #[test]
    fn default_workdir_joins_under_home() {
        assert_eq!(default_workdir("/home/nix"), "/home/nix/workspace");
        assert_eq!(default_workdir("/home/nix/"), "/home/nix/workspace");
        assert_eq!(default_workdir("/root"), "/root/workspace");
    }

    #[test]
    fn explicit_workdir_wins_over_cache() {
        // No cache lookup at all when the env pins a workdir.
        assert_eq!(resolve(&pc("machine0", "/srv/code"), "id-1"), "/srv/code");
    }

    #[test]
    fn legacy_home_lookup_does_not_restore_cache_after_invalidation() {
        let _state = crate::testenv::IsolatedState::new();
        let id = "tg-legacy-home";
        std::fs::create_dir_all(legacy_cache_dir()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(legacy_cache_dir(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        std::fs::write(legacy_cache_dir().join(id), "/home/ubuntu").unwrap();

        assert_eq!(cached_home(id).as_deref(), Some("/home/ubuntu"));
        assert!(!cache_file(id).exists(), "legacy lookup must not promote");
        clear_provisioned(id);
        assert_eq!(cached_home(id), None);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_home_invalidation_does_not_follow_cache_directory_symlink() {
        use std::os::unix::fs::symlink;

        let _state = crate::testenv::IsolatedState::new();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("tg-legacy-symlink");
        std::fs::write(&outside_file, "/home/ubuntu").unwrap();
        let legacy = legacy_cache_dir();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        if legacy.exists() {
            std::fs::remove_dir_all(&legacy).unwrap();
        }
        symlink(outside.path(), &legacy).unwrap();

        clear_provisioned("tg-legacy-symlink");
        assert!(
            outside_file.exists(),
            "unlink must stay anchored to cache dir"
        );
    }

    #[test]
    fn extract_home_survives_leaked_ssh_mux_diagnostics() {
        // Clean output.
        assert_eq!(
            extract_home("<<THEGN_HOME:/home/nix:THEGN_HOME>>").as_deref(),
            Some("/home/nix")
        );
        // The real-world corruption: an ssh mux warning bleeds into the stream.
        // With sentinels we still recover the exact home (no `/home/nixControlSocket`).
        let leaked = "ControlSocket /run/user/1000/tg-ssh/cm-b35d already exists, disabling \
                      multiplexing<<THEGN_HOME:/home/nix:THEGN_HOME>>";
        assert_eq!(extract_home(leaked).as_deref(), Some("/home/nix"));
        // Trailing junk after the closing marker is ignored too.
        assert_eq!(
            extract_home("<<THEGN_HOME:/home/ubuntu:THEGN_HOME>>ControlSocket junk").as_deref(),
            Some("/home/ubuntu")
        );
        // No markers ⇒ the probe genuinely failed.
        assert_eq!(extract_home("/home/nixControlSocket /run/..."), None);
    }

    #[test]
    fn poisoned_home_with_whitespace_is_rejected_not_cached() {
        // A space-containing value (the leaked-diagnostic shape) is refused by
        // both the writer and the reader, so it can never drive a workdir.
        assert!(!is_valid_home(
            "/home/nixControlSocket /run/user/1000/tg-ssh/cm"
        ));
        assert!(is_valid_home("/home/nix"));
        assert!(!is_valid_home("relative/home"));
    }

    #[test]
    fn with_workdir_cd_prefixes_provider_panes_only() {
        use thegn_core::placement::Placement;
        let _state = crate::testenv::IsolatedState::new();
        let provider = provider_placement("tg-x-abc");
        // Cached home ⇒ cd into <home>/workspace first.
        cache_home("tg-x-abc", "/home/nix");
        assert_eq!(
            with_workdir_cd("shell", Some(&provider), "", "run".into()),
            "cd /home/nix/workspace 2>/dev/null; run"
        );
        // clean-shell escape hatch, a local placement, and no placement ⇒ unchanged.
        assert_eq!(
            with_workdir_cd("clean-shell", Some(&provider), "", "run".into()),
            "run"
        );
        assert_eq!(
            with_workdir_cd("shell", Some(&Placement::Local), "", "run".into()),
            "run"
        );
        assert_eq!(with_workdir_cd("shell", None, "", "run".into()), "run");
    }

    #[test]
    fn with_workdir_cd_without_cache_falls_back_to_remote_home_workspace() {
        let _state = crate::testenv::IsolatedState::new();
        let provider = provider_placement("tg-never-cached");
        // `$HOME` stays literal: the provider's remote shell expands it.
        assert_eq!(
            with_workdir_cd("shell", Some(&provider), "", "run".into()),
            "cd \"$HOME/workspace\" 2>/dev/null || cd /workspace 2>/dev/null; run"
        );
        // clean-shell is still untouched.
        assert_eq!(
            with_workdir_cd("clean-shell", Some(&provider), "", "run".into()),
            "run"
        );
    }

    #[test]
    fn with_workdir_cd_explicit_workdir_wins_over_cached_home() {
        let _state = crate::testenv::IsolatedState::new();
        let id = "tg-explicit-wd";
        let provider = provider_placement(id);
        // Cold: the explicit workdir beats the `$HOME/workspace` fallback.
        assert_eq!(
            with_workdir_cd("shell", Some(&provider), "/srv/code", "run".into()),
            "cd /srv/code 2>/dev/null; run"
        );
        // Warm: it also beats the cached-home default, and agrees with `resolve`
        // (where provisioning cloned and the persisted location points).
        cache_home(id, "/home/nix");
        assert_eq!(
            with_workdir_cd("shell", Some(&provider), " /srv/code ", "run".into()),
            "cd /srv/code 2>/dev/null; run"
        );
        assert_eq!(resolve(&pc("machine0", "/srv/code"), id), "/srv/code");
        // A path needing quoting is shell-quoted; clean-shell stays untouched.
        assert_eq!(
            with_workdir_cd("shell", Some(&provider), "/srv/my code", "run".into()),
            "cd '/srv/my code' 2>/dev/null; run"
        );
        assert_eq!(
            with_workdir_cd("clean-shell", Some(&provider), "/srv/code", "run".into()),
            "run"
        );
    }

    #[test]
    fn provisioned_marker_roundtrips() {
        let state = crate::testenv::IsolatedState::new();
        let id = "thegn-tg-clever-falcon-rmuy88";
        assert!(!is_provisioned_locally(id), "absent before mark");
        mark_provisioned(id);
        assert!(is_provisioned_locally(id), "present after mark");
        assert!(
            provisioned_dir().starts_with(state.state_home()),
            "marker lives under the XDG state home"
        );
        assert!(provisioned_dir().join(id).is_file());
        clear_provisioned(id);
        assert!(!is_provisioned_locally(id), "absent after clear");
        // Clearing a never-marked id is a no-op (no panic).
        clear_provisioned("never-marked");
    }

    #[test]
    fn markers_written_under_one_home_are_seen_from_another_home() {
        let state = crate::testenv::IsolatedState::new();
        let id = "thegn-tg-shared-sprite";
        // "Process" A: the daemon under the real HOME provisions the sandbox.
        mark_provisioned(id);
        cache_home(id, "/home/sprite");
        // "Process" B: a Claude profile shell with a different HOME/THEGN_DIR but
        // the same instance state home.
        // A profile shell differs only in HOME/THEGN_DIR; no marker may live
        // under the HOME-relative thegn_dir(), and wiping it changes nothing.
        let thegn_dir = thegn_core::util::thegn_dir();
        assert_eq!(thegn_dir, state.thegn_dir());
        assert!(!provisioned_dir().starts_with(&thegn_dir));
        assert!(!super::cache_file(id).starts_with(&thegn_dir));
        let _ = std::fs::remove_dir_all(&thegn_dir); // best-effort: cleanup: the dir may not exist; the asserts below are the check
        assert!(is_provisioned_locally(id), "marker visible across HOMEs");
        assert_eq!(cached_home(id).as_deref(), Some("/home/sprite"));
        assert_eq!(resolve(&pc("sprites", ""), id), "/home/sprite/workspace");
        assert_eq!(
            with_workdir_cd("shell", Some(&provider_placement(id)), "", "run".into()),
            "cd /home/sprite/workspace 2>/dev/null; run"
        );
    }

    #[test]
    fn legacy_markers_are_honoured_and_promoted() {
        let _state = crate::testenv::IsolatedState::new();
        let id = "thegn-tg-legacy-box";
        // An older build wrote both under thegn_dir().
        std::fs::create_dir_all(legacy_provisioned_dir()).unwrap();
        std::fs::write(legacy_provisioned_dir().join(id), b"1").unwrap();
        std::fs::create_dir_all(legacy_cache_dir()).unwrap();
        std::fs::write(legacy_cache_dir().join(id), "/home/nix\n").unwrap();
        assert!(!provisioned_dir().join(id).exists());

        assert!(is_provisioned_locally_read_only(id));
        assert!(
            !provisioned_dir().join(id).exists(),
            "read-only marker lookup does not promote legacy state"
        );

        assert!(is_provisioned_locally(id), "legacy marker counts");
        assert!(
            provisioned_dir().join(id).is_file(),
            "legacy marker promoted"
        );
        assert_eq!(cached_home(id).as_deref(), Some("/home/nix"));
        assert!(
            !super::cache_file(id).exists(),
            "legacy home lookup does not promote"
        );
        // A poisoned legacy home is neither returned nor promoted.
        let bad = "thegn-tg-legacy-poisoned";
        std::fs::write(legacy_cache_dir().join(bad), "/home/nix ControlSocket").unwrap();
        assert_eq!(cached_home(bad), None);
        assert!(!super::cache_file(bad).exists());
    }

    #[test]
    fn clear_provisioned_removes_new_and_legacy_markers() {
        let _state = crate::testenv::IsolatedState::new();
        let id = "thegn-tg-both";
        mark_provisioned(id);
        std::fs::create_dir_all(legacy_provisioned_dir()).unwrap();
        std::fs::write(legacy_provisioned_dir().join(id), b"1").unwrap();
        clear_provisioned(id);
        assert!(!provisioned_dir().join(id).exists());
        assert!(!legacy_provisioned_dir().join(id).exists());
        assert!(!is_provisioned_locally(id), "no legacy re-promotion");
    }

    #[test]
    fn clear_provisioned_forgets_cached_home_new_and_legacy() {
        let _state = crate::testenv::IsolatedState::new();
        let id = "thegn-tg-recycled";
        // Provisioned once on an ubuntu image (home cached in both locations).
        mark_provisioned(id);
        cache_home(id, "/home/ubuntu");
        std::fs::create_dir_all(legacy_cache_dir()).unwrap();
        std::fs::write(legacy_cache_dir().join(id), "/home/ubuntu\n").unwrap();
        clear_provisioned(id);
        assert!(!super::cache_file(id).exists(), "shared-state home removed");
        assert!(!legacy_cache_dir().join(id).exists(), "legacy home removed");
        // A sandbox recreated under the same id (maybe a different image) must
        // not resolve against the stale `/home/ubuntu`.
        assert_eq!(cached_home(id), None);
        assert_eq!(resolve(&pc("machine0", ""), id), "/workspace");
        assert_eq!(
            with_workdir_cd("shell", Some(&provider_placement(id)), "", "run".into()),
            "cd \"$HOME/workspace\" 2>/dev/null || cd /workspace 2>/dev/null; run"
        );
    }

    #[test]
    fn cache_roundtrip_and_resolution() {
        // Isolate the state dir so the test never touches a live cache.
        let _state = crate::testenv::IsolatedState::new();
        let id = "sandbox-abc";
        // Cold: no cache ⇒ the bare `/workspace` fallback.
        assert_eq!(resolve(&pc("machine0", ""), id), "/workspace");
        // A non-absolute or empty home is rejected (never poisons the cache).
        cache_home(id, "relative/home");
        assert_eq!(cached_home(id), None);
        // Warm: a probed `$HOME` drives the home-relative default.
        cache_home(id, "/home/nix");
        assert_eq!(cached_home(id).as_deref(), Some("/home/nix"));
        assert_eq!(resolve(&pc("machine0", ""), id), "/home/nix/workspace");
        // A re-probe overwrites the cached value.
        cache_home(id, "/home/ubuntu");
        assert_eq!(cached_home(id).as_deref(), Some("/home/ubuntu"));
    }

    #[test]
    fn provisioned_cached_home_skips_probe_without_a_provider() {
        let _state = crate::testenv::IsolatedState::new();
        let id = "thegn-tg-cached-probe";
        cache_home(id, "/home/sprite");
        mark_provisioned(id);
        let (home, workdir) = probe_and_resolve_with(
            || panic!("a provisioned cached home must not probe"),
            id,
            &pc("machine0", ""),
        );
        assert_eq!(home, "/home/sprite");
        assert_eq!(workdir, "/home/sprite/workspace");
    }

    #[test]
    fn probe_and_resolve_with_uses_injected_probe_when_uncached() {
        let _state = crate::testenv::IsolatedState::new();
        let (home, workdir) = probe_and_resolve_with(
            || "/home/injected".to_string(),
            "thegn-tg-injected-probe",
            &pc("machine0", ""),
        );
        assert_eq!(home, "/home/injected");
        assert_eq!(workdir, "/home/injected/workspace");
    }
}
