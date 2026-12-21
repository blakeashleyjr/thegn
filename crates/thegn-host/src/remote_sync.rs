//! Materialize a local git worktree onto a remote ssh host as a self-contained
//! git clone, so an OCI container on that host can bind-mount it.
//!
//! The default sandbox mounts are path-preserving (`-v <local>:<local>`) and the
//! worktree's `.git` points at the local object store — none of which exist on a
//! remote box. So for a remote-placement OCI env we build a self-contained
//! clone on the remote: a `git bundle` of `HEAD`'s history (committed objects
//! only — inherently excludes `target/` etc.), streamed over the placement's ssh
//! control transport (which carries the configured `ProxyCommand`), `git clone`d
//! there, then the working state (tracked diff + `.gitignore`-filtered untracked
//! files) applied on top. New destinations are built in a sibling staging
//! directory and promoted only after every materialization step succeeds.
//! Existing remote destinations are retained for explicit recovery. Completed
//! destinations are refreshed from the current local state once per process,
//! and a path is returned only after every materialization step succeeds.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use thegn_svc::host::{OciRunner, PipeError};

/// Container-internal mountpoint for a worktree materialized on a remote host.
/// The base sandbox image creates `/workspace`, so the container path is fixed
/// and decoupled from the (remote, `$HOME`-relative) host path.
const REMOTE_WORKTREE_DEST: &str = "/workspace";

/// Successful remote worktrees for this process. Per-key locks serialize the
/// first materialization so concurrent pane preparation shares its result.
#[derive(Default)]
struct SyncCache {
    synced: Mutex<HashMap<String, String>>,
    in_flight: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

static SYNCED: LazyLock<SyncCache> = LazyLock::new(SyncCache::default);

fn sync_once(
    cache: &SyncCache,
    key: &str,
    sync: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    if let Some(path) = cache
        .synced
        .lock()
        .map_err(|_| "remote worktree sync cache is poisoned".to_string())?
        .get(key)
        .cloned()
    {
        return Ok(path);
    }

    let key_lock = cache
        .in_flight
        .lock()
        .map_err(|_| "remote worktree sync lock map is poisoned".to_string())?
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _guard = key_lock
        .lock()
        .map_err(|_| "remote worktree sync lock is poisoned".to_string())?;

    if let Some(path) = cache
        .synced
        .lock()
        .map_err(|_| "remote worktree sync cache is poisoned".to_string())?
        .get(key)
        .cloned()
    {
        return Ok(path);
    }

    let path = sync()?;
    cache
        .synced
        .lock()
        .map_err(|_| "remote worktree sync cache is poisoned".to_string())?
        .insert(key.to_string(), path.clone());
    Ok(path)
}

fn sync_key(canonical_worktree: &str, authority: &str, slug: &str, head: &str) -> String {
    [canonical_worktree, authority, slug, head].join("\0")
}

/// Leading words of the halt reason when an ssh env's host has no container runtime.
pub(crate) const SSH_NO_RUNTIME_MARKER: &str = "no container runtime found on the remote host";

/// Guard a REMOTE placement that resolved to a bare `Backend::None`. A remote
/// SSH placement has no container to hold the synced worktree, so degrading to
/// `none` would ship a `cd <local-worktree>` to a bare remote shell (the
/// "cd: can't cd to …" fallback). Bail with a [`SandboxHalt`] — unless the user
/// asked for `none` explicitly (config, or the session `[h]` pin the caller maps
/// to `configured = None`), or opted into `failover`. K8s/Provider `none` is
/// legitimate (the placement itself is the boundary); an SSH env with a
/// projection runs locally (`Local`) and never reaches here.
///
/// [`SandboxHalt`]: crate::agent::SandboxHalt
pub(crate) fn ssh_none_guard(
    spec: &thegn_core::sandbox::SandboxSpec,
    configured: thegn_core::config::SandboxBackend,
    degrade_allowed: bool,
    ask: bool,
    env_name: &str,
    placement_label: &str,
    hardening: thegn_core::config::SandboxProfile,
) -> anyhow::Result<()> {
    let ssh = matches!(spec.placement, thegn_core::placement::Placement::Ssh(_));
    let explicit_none = configured == thegn_core::config::SandboxBackend::None;
    if ssh && hardening.hides_home() {
        return Err(crate::agent::SandboxHalt {
            env_name: env_name.to_string(),
            placement: placement_label.to_string(),
            reason: format!(
                "sealed profile `{}` needs a remote container runtime; refusing a bare SSH shell",
                hardening.as_str()
            ),
            ask,
            dormant: None,
            sealed_home: true,
        }
        .into());
    }
    if ssh && !explicit_none && !degrade_allowed {
        return Err(crate::agent::SandboxHalt {
            env_name: env_name.to_string(),
            placement: placement_label.to_string(),
            reason: format!(
                "{SSH_NO_RUNTIME_MARKER} (podman not detected over ssh); install a \
                 container runtime there, or set [env.{env_name}.sandbox] backend = \"none\" \
                 to run bare on that host with NO sandbox (the pane can read and write \
                 everything that ssh user can)"
            ),
            ask,
            dormant: None,
            sealed_home: hardening.hides_home(),
        }
        .into());
    }
    Ok(())
}

/// Halt reason when a non-local env's failover-off bring-up produced no runnable
/// sandbox: distinguish an *unreachable* host (ssh transport failed) from a
/// reachable host that simply has no container runtime, so the message never
/// reads "podman missing" when we never actually reached the box.
pub(crate) fn no_backend_reason(reachable: bool, warnings: &[String]) -> String {
    if !reachable {
        "couldn't reach the host to detect a container runtime (ssh transport \
         failed, retried 3×) — check connectivity; thegn keeps retrying in \
         the background"
            .to_string()
    } else if warnings.is_empty() {
        "no usable backend produced a runnable sandbox".to_string()
    } else {
        warnings.join("; ")
    }
}

/// Most untracked files one remote sync streams; past this the sync refuses.
const MAX_SYNC_FILES: u64 = 50_000;
/// Most bytes of untracked files, and separately of tracked diff, one remote
/// sync streams.
const MAX_SYNC_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Tar framing allowance per file (header, long-name extension, padding).
const TAR_OVERHEAD_PER_FILE: u64 = 4096;
/// Byte cap on the untracked-file tar stream: the scanned budget plus framing.
/// The pre-stream scan is the refusal users see; this backstop catches files
/// that grow between the scan and the stream.
const UNTRACKED_STREAM_LIMIT: u64 =
    MAX_SYNC_BYTES + MAX_SYNC_FILES * TAR_OVERHEAD_PER_FILE + 1024 * 1024;

/// Untracked (not ignored) files in a local worktree and their total size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct UntrackedSize {
    files: u64,
    bytes: u64,
}

/// Refuse an untracked set over `MAX_SYNC_FILES` or `MAX_SYNC_BYTES`,
/// naming the counts and the fix.
fn untracked_budget(size: UntrackedSize) -> Result<(), String> {
    if size.files <= MAX_SYNC_FILES && size.bytes <= MAX_SYNC_BYTES {
        return Ok(());
    }
    Err(format!(
        "remote sync refused: {} untracked files totalling {} bytes exceed the limit of {MAX_SYNC_FILES} files and {MAX_SYNC_BYTES} bytes; add build outputs and other large untracked paths to .gitignore",
        size.files, size.bytes
    ))
}

/// Count the worktree's untracked, non-ignored files and sum their sizes
/// without following symlinks. Entries that vanish (or whose names are not
/// UTF-8) count as files of size zero; the stream cap still bounds them.
fn untracked_size(worktree: &str) -> Result<UntrackedSize, String> {
    // off-loop: the sandbox-prepare path runs on spawn_blocking, never the loop.
    #[expect(
        clippy::disallowed_methods,
        reason = "list the local untracked files before streaming them"
    )]
    let out = thegn_core::util::git_cmd(std::path::Path::new(worktree))
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "could not list local untracked files: `git` is missing; install Git and retry"
                    .to_string()
            } else {
                format!("could not list local untracked files: {e}")
            }
        })?;
    if !out.status.success() {
        return Err(format!(
            "could not list local untracked files: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let root = std::path::Path::new(worktree);
    let mut size = UntrackedSize::default();
    for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Ok(path) = crate::platform::path_from_git_bytes(entry) else {
            size.files = size.files.saturating_add(1);
            continue;
        };
        // A nested repository is listed as one `dir/` entry, yet the tar
        // stream archives everything under it: count that whole tree.
        add_tree_size(&root.join(path), &mut size);
        if size.files > MAX_SYNC_FILES {
            break;
        }
    }
    Ok(size)
}

/// Add `path` and its descendants without following symlinks. Directories
/// count as archive entries too, and enumeration stops as soon as the limit is
/// exceeded so a wide directory cannot allocate an unbounded path list.
fn add_tree_size(path: &std::path::Path, size: &mut UntrackedSize) {
    if size.files >= MAX_SYNC_FILES {
        size.files = MAX_SYNC_FILES.saturating_add(1);
        return;
    }
    size.files = size.files.saturating_add(1);
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        size.bytes = size.bytes.saturating_add(meta.len());
        return;
    }
    let Ok(root) = std::fs::read_dir(path) else {
        size.files = MAX_SYNC_FILES.saturating_add(1);
        return;
    };
    let mut pending = vec![root];
    while !pending.is_empty() {
        let entry = pending.last_mut().and_then(|entries| entries.next());
        let Some(entry) = entry else {
            pending.pop();
            continue;
        };
        let Ok(entry) = entry else {
            size.files = MAX_SYNC_FILES.saturating_add(1);
            return;
        };
        if size.files >= MAX_SYNC_FILES {
            size.files = MAX_SYNC_FILES.saturating_add(1);
            return;
        }
        let child = entry.path();
        size.files = size.files.saturating_add(1);
        let Ok(meta) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        if meta.is_dir() {
            match std::fs::read_dir(child) {
                Ok(children) => pending.push(children),
                Err(_) => {
                    size.files = MAX_SYNC_FILES.saturating_add(1);
                    return;
                }
            }
        } else {
            size.bytes = size.bytes.saturating_add(meta.len());
        }
    }
}

/// Describe a failed working-state stream; a budget overflow names the cap
/// and the fix.
fn pipe_step_error(step: &str, fix: &str, error: PipeError) -> String {
    match error {
        PipeError::Budget { limit } => format!(
            "{step} exceeded the remote sync budget of {limit} bytes and was aborted; {fix}"
        ),
        PipeError::Timeout { secs } => {
            format!("{step}: timed out after {secs}s")
        }
        PipeError::SshTimeout { secs } => {
            let class = thegn_core::transport_error::classify_exec(None, true, "");
            let retry = if class == thegn_core::transport_error::ErrorClass::Transient {
                "retryable"
            } else {
                "not retryable"
            };
            format!("{step}: SSH transfer timed out after {secs}s ({retry})")
        }
        PipeError::ExecFailure { kind, class } => {
            use thegn_core::transport_error::{ErrorClass, ExecFailureKind};
            let retry = if class == ErrorClass::Transient {
                "retryable"
            } else {
                "not retryable"
            };
            match kind {
                ExecFailureKind::Unreachable => {
                    format!("environment degraded: {step}: remote host unreachable ({retry})")
                }
                ExecFailureKind::Authentication => {
                    format!("{step}: SSH authentication rejected ({retry})")
                }
                ExecFailureKind::Refused => {
                    format!("{step}: SSH host key refused ({retry})")
                }
                ExecFailureKind::Timeout => format!("{step}: SSH timed out ({retry})"),
                ExecFailureKind::Interrupted => {
                    format!("{step}: SSH transfer interrupted ({retry})")
                }
                ExecFailureKind::Other => format!("{step}: SSH command failed ({retry})"),
            }
        }
        other => format!("{step}: {other}"),
    }
}

fn sync_host_exec(
    runner: &OciRunner,
    placement: &thegn_core::placement::Placement,
    step: &str,
    command: &str,
    timeout: Duration,
    retry_class: &mut thegn_svc::sync_journal::SshRetryClass,
) -> Result<(bool, String, String), String> {
    runner
        .host_exec_classified(command, timeout)
        .map_err(|error| {
            *retry_class = ssh_retry_class_for_pipe_error(&error);
            remote_sync_pipe_error(placement, step, "retry the remote sync", error)
        })
}

fn ssh_retry_class_for_pipe_error(error: &PipeError) -> thegn_svc::sync_journal::SshRetryClass {
    use thegn_core::transport_error::ErrorClass;
    match error {
        PipeError::Timeout { .. } | PipeError::SshTimeout { .. } => {
            thegn_svc::sync_journal::SshRetryClass::Retryable
        }
        PipeError::ExecFailure {
            class: ErrorClass::Transient,
            ..
        } => thegn_svc::sync_journal::SshRetryClass::Retryable,
        _ => thegn_svc::sync_journal::SshRetryClass::Fatal,
    }
}

fn remote_sync_pipe_error_classified(
    placement: &thegn_core::placement::Placement,
    step: &str,
    fix: &str,
    error: PipeError,
    retry_class: &mut thegn_svc::sync_journal::SshRetryClass,
) -> String {
    *retry_class = ssh_retry_class_for_pipe_error(&error);
    remote_sync_pipe_error(placement, step, fix, error)
}

fn remote_sync_pipe_error(
    placement: &thegn_core::placement::Placement,
    step: &str,
    fix: &str,
    error: PipeError,
) -> String {
    if matches!(
        &error,
        PipeError::ExecFailure {
            kind: thegn_core::transport_error::ExecFailureKind::Unreachable,
            ..
        }
    ) && let thegn_core::placement::Placement::Ssh(ssh) = placement
    {
        crate::ssh_probe::mark_unreachable(ssh);
    }
    pipe_step_error(step, fix, error)
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn q(s: &str) -> String {
    thegn_core::util::sh_quote(s)
}

fn attempt_identity(
    canonical_worktree: &str,
    authority: &str,
    slug: &str,
    generation: &str,
) -> String {
    let mut hash = Sha256::new();
    for part in [canonical_worktree, authority, slug, generation] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    thegn_core::util::hex_lower(hash.finalize())
}

fn claim_command(slug: &str, identity: &str) -> String {
    format!(
        "set -e; d=\"$HOME/thegn-worktrees\"/{slug}; s=\"$d.thegn-staging\"; stage_owner=\"$s.thegn-owner\"; marker=\"$d.thegn-incomplete\"; bundle=\"$d.bundle\"; owner=\"$bundle.thegn-owner\"; lock=\"$d.thegn-lock\"; identity={identity}; \
         if [ -L \"$(dirname \"$d\")\" ]; then printf '%s' 'remote worktree root is not a real directory' >&2; exit 1; fi; \
         mkdir -p \"$(dirname \"$d\")\"; \
         if [ ! -d \"$(dirname \"$d\")\" ]; then printf '%s' 'remote worktree root is not a real directory' >&2; exit 1; fi; \
         set -C; \
         if [ ! -e \"$d\" ] && [ ! -L \"$d\" ] && [ ! -e \"$s\" ] && [ ! -L \"$s\" ] && [ ! -e \"$stage_owner\" ] && [ ! -L \"$stage_owner\" ] && [ ! -e \"$marker\" ] && [ ! -L \"$marker\" ] && [ ! -e \"$bundle\" ] && [ ! -L \"$bundle\" ] && [ ! -e \"$owner\" ] && [ ! -L \"$owner\" ] && mkdir \"$lock\"; then \
              if mkdir \"$s\"; then \
                   printf '%s' \"$identity\" > \"$stage_owner\"; printf '%s' \"$identity\" > \"$owner\"; \
                   if printf '%s' \"$identity\" > \"$marker\" 2>/dev/null; then printf 'NEW:%s' \"$d\"; \
                   else rm -rf \"$s\"; rm -f \"$stage_owner\" \"$owner\"; rmdir \"$lock\"; exit 1; fi; \
              else rmdir \"$lock\"; printf '%s' 'remote staging appeared and was retained' >&2; exit 1; fi; \
         elif [ ! -e \"$d\" ] && [ ! -L \"$d\" ] && [ -f \"$marker\" ] && [ ! -L \"$marker\" ] && \
              [ \"$(cat \"$marker\")\" = \"$identity\" ] && [ -d \"$s\" ] && [ ! -L \"$s\" ] && \
              [ -f \"$stage_owner\" ] && [ ! -L \"$stage_owner\" ] && [ \"$(cat \"$stage_owner\")\" = \"$identity\" ] && \
              [ -f \"$owner\" ] && [ ! -L \"$owner\" ] && [ \"$(cat \"$owner\")\" = \"$identity\" ] && mkdir \"$lock\"; then \
              rm -rf \"$s\"; rm -f \"$bundle\"; mkdir \"$s\"; printf 'RESUME:%s' \"$d\"; \
         elif [ -d \"$d\" ] && [ ! -L \"$d\" ] && [ ! -e \"$marker\" ] && \
              [ -e \"$d/.git\" ] && top=$(git -C \"$d\" rev-parse --show-cdup 2>/dev/null) && [ -z \"$top\" ] && \
              mkdir \"$lock\" && printf '%s' \"$identity\" > \"$marker\" 2>/dev/null; then \
              printf 'REUSED:%s' \"$d\"; \
         else printf '%s' 'remote destination exists but is incomplete or not a Git checkout; retained for reconciliation' >&2; exit 1; fi",
        slug = q(slug),
    )
}

fn should_apply_tracked_diff(worktree: &str, generation: &str) -> Result<bool, String> {
    // `git diff --quiet <generation>` returns 1 for changes and >1 for an error.
    #[expect(
        clippy::disallowed_methods,
        reason = "inspect the local worktree diff status"
    )]
    let status = thegn_core::util::git_cmd(std::path::Path::new(worktree))
        .args(["diff", "--no-ext-diff", "--quiet", generation])
        .status()
        .map_err(|e| format!("could not inspect local tracked changes: {e}"))?;
    match status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(format!("could not inspect local tracked changes: {status}")),
    }
}

fn generation_is_current(worktree: &str, generation: &str) -> bool {
    local_git(worktree, &["rev-parse", "HEAD"]).as_deref() == Some(generation)
}

fn ssh_authority(placement: &thegn_core::placement::Placement) -> String {
    match placement {
        thegn_core::placement::Placement::Ssh(ssh) => {
            let mut argv = ssh.ssh_base(true);
            argv.push(ssh.host.clone());
            argv.push(format!("transport={:?}", ssh.kind));
            argv.join("\0")
        }
        _ => placement.label(),
    }
}

fn restore_command(dir: &str, bundle: &str, branch: &str, recursive_submodules: bool) -> String {
    let restore = if branch.is_empty() || branch == "HEAD" {
        String::new()
    } else {
        format!("git -C {d} checkout -qB {b}; ", d = q(dir), b = q(branch))
    };
    let init = if recursive_submodules {
        format!(
            "git -c submodule.recurse=false -C {d} submodule update --init; ",
            d = q(dir)
        )
    } else {
        String::new()
    };
    format!("set -e; {restore}{init}rm -f {bundle}", bundle = q(bundle))
}

fn promote_command(staging: &str, dir: &str) -> String {
    format!(
        "set -e; s={s}; d={d}; p=$(dirname \"$d\"); \
         if [ -L \"$p\" ] || [ ! -d \"$p\" ] || \
            [ -L \"$s\" ] || [ ! -d \"$s\" ] || \
            [ -L \"$d\" ] || \
            [ -L \"$s.thegn-owner\" ] || [ -L \"$s/.git\" ]; then \
              printf '%s' 'remote staging or destination identity changed; staging retained for reconciliation' >&2; exit 1; \
         fi; \
         if [ -e \"$d\" ] || [ -L \"$d\" ] || [ -L \"$s\" ] || [ ! -d \"$s\" ]; then \
              printf '%s' 'remote destination appeared during sync; staging retained for reconciliation' >&2; exit 1; \
         fi; \
         n=$(basename \"$s\"); \
         mv -- \"$s\" \"$d\"; \
         if [ -e \"$d/$n\" ] || [ -L \"$d/$n\" ]; then \
              if mv -- \"$d/$n\" \"$s\"; then rmdir \"$d\" 2>/dev/null || :; fi; \
              printf '%s' 'remote destination appeared during sync; staging retained for reconciliation' >&2; exit 1; \
         fi",
        s = q(staging),
        d = q(dir),
    )
}

/// The local `git diff` producing the tracked-change patch that
/// `apply_diff_command` applies. Pinned against user/repo diff config that
/// would make the output unappliable: `diff.noprefix` (wrong `-p1` paths),
/// `color.diff=always` (escape codes), `diff.external` and textconv drivers
/// (non-patch output).
fn tracked_diff_argv(worktree: &str, generation: &str) -> Vec<String> {
    [
        "git",
        "-C",
        worktree,
        "-c",
        "core.fsmonitor=false",
        "diff",
        "--binary",
        "--unified=3",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        generation,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn apply_diff_command(dir: &str) -> String {
    format!("cd {d} && git apply --whitespace=nowarn -", d = q(dir))
}

fn refresh_command(dir: &str, branch: &str, recursive_submodules: bool) -> String {
    let checkout = if branch.is_empty() || branch == "HEAD" {
        format!(
            "git -C {d} checkout -q -f --detach FETCH_HEAD; ",
            d = q(dir)
        )
    } else {
        format!(
            "git -C {d} checkout -q -f -B {b} FETCH_HEAD; ",
            d = q(dir),
            b = q(branch)
        )
    };
    let init = if recursive_submodules {
        format!(
            "git -c submodule.recurse=false -C {d} submodule update --init; ",
            d = q(dir)
        )
    } else {
        String::new()
    };
    format!(
        "set -e; d={d}; record={record}; \\
if [ -e \"$record\" ] || [ -L \"$record\" ]; then \\
if [ -L \"$record\" ] || [ ! -f \"$record\" ]; then printf '%s\\n' 'remote synced-state identity changed; checkout retained for reconciliation' >&2; exit 3; fi; \\
fi; \\
git -C \"$d\" fetch -q {bundle} HEAD; \\
if [ -e \"$record\" ]; then \\
expected_head=$(sed -n '2p' \"$record\"); expected_tree=$(sed -n '1p' \"$record\"); \\
current_head=$(git -C \"$d\" rev-parse HEAD) || {{ printf '%s\\n' 'could not compute remote worktree state; checkout retained for reconciliation' >&2; exit 3; }}; \\
current_tree=$({state_tree_command}) || {{ printf '%s\\n' 'could not compute remote worktree state; checkout retained for reconciliation' >&2; exit 3; }}; \\
if [ -z \"$expected_head\" ] || [ -z \"$expected_tree\" ] || [ \"$current_head\" != \"$expected_head\" ] || [ \"$current_tree\" != \"$expected_tree\" ]; then \\
printf '%s\\n' 'remote worktree changes differ from last sync; checkout retained for reconciliation' >&2; exit 3; \\
fi; \\
else \\
if ! git -C \"$d\" merge-base --is-ancestor HEAD FETCH_HEAD; then \\
printf '%s\\n' 'remote-only commit; checkout retained for reconciliation' >&2; exit 3; \\
fi; \\
status=$(git -C \"$d\" status --porcelain --untracked-files=all) || {{ printf '%s\\n' 'could not inspect remote worktree; checkout retained for reconciliation' >&2; exit 3; }}; \\
if [ -n \"$status\" ]; then printf '%s\\n' 'unrecorded remote worktree changes; checkout retained for reconciliation' >&2; exit 3; fi; \\
fi; \\
git -C \"$d\" reset -q --hard; git -C \"$d\" clean -ffdq; {checkout}{init}rm -f {bundle}",
        d = q(dir),
        bundle = q(&format!("{dir}.bundle")),
        record = q(&format!("{dir}.thegn-synced")),
        state_tree_command = state_tree_command("\"$d\""),
    )
}

fn state_tree_command(dir: &str) -> String {
    format!(
        "t=$(mktemp) || exit 1; trap 'rm -f \"$t\"' EXIT; GIT_INDEX_FILE=\"$t\" git -C {dir} read-tree HEAD && GIT_INDEX_FILE=\"$t\" git -C {dir} add -A && GIT_INDEX_FILE=\"$t\" git -C {dir} write-tree",
        dir = dir,
    )
}

fn record_command(dir: &str) -> String {
    format!(
        "set -e; d={d}; record={record}; tree=$({tree}); head=$(git -C \"$d\" rev-parse HEAD); \\\n         printf '%s\\n%s\\n' \"$tree\" \"$head\" > \"$record.tmp\"; mv -f \"$record.tmp\" \"$record\"",
        d = q(dir),
        record = q(&format!("{dir}.thegn-synced")),
        tree = state_tree_command("\"$d\""),
    )
}

fn cleanup_attempt_command(dir: &str, identity: &str, reused: bool) -> String {
    format!(
        "set -e; root=$(dirname {marker}); reused={reused}; \\
         if [ -L \"$root\" ] || [ ! -d \"$root\" ]; then printf '%s\\n' 'remote worktree root identity changed; cleanup refused' >&2; exit 1; fi; \\
         if [ -L {marker} ] || [ ! -f {marker} ] || [ \"$(cat {marker} 2>/dev/null)\" != {identity} ]; then printf '%s\\n' 'remote incomplete marker identity changed; cleanup refused' >&2; exit 1; fi; \\
         for f in {stage_owner} {bundle_owner}; do \\
           if [ \"$reused\" = false ] && [ ! -e \"$f\" ] && [ ! -L \"$f\" ]; then printf '%s\\n' 'required remote ownership path is missing; cleanup refused' >&2; exit 1; fi; \\
           if [ -e \"$f\" ] || [ -L \"$f\" ]; then \\
             if [ -L \"$f\" ] || [ ! -f \"$f\" ] || [ \"$(cat \"$f\" 2>/dev/null)\" != {identity} ]; then printf '%s\\n' 'remote ownership path identity changed; cleanup refused' >&2; exit 1; fi; \\
           fi; \\
         done; \\
         rm -f {stage_owner} {bundle_owner}; rm -f {marker}",
        marker = q(&format!("{dir}.thegn-incomplete")),
        stage_owner = q(&format!("{dir}.thegn-staging.thegn-owner")),
        bundle_owner = q(&format!("{dir}.bundle.thegn-owner")),
        identity = q(identity),
        reused = q(if reused { "true" } else { "false" }),
    )
}

/// Run a local `git -C <worktree> <args>` and return trimmed stdout on success.
/// Goes through `util::git_cmd` for the GIT_* env scrub (never a raw git spawn).
fn local_git(worktree: &str, args: &[&str]) -> Option<String> {
    // off-loop: the sandbox-prepare path runs on spawn_blocking, never the loop.
    #[expect(clippy::disallowed_methods)]
    let out = thegn_core::util::git_cmd(std::path::Path::new(worktree))
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

struct SyncClaimLock<'a> {
    runner: &'a OciRunner,
    destination: String,
}

impl Drop for SyncClaimLock<'_> {
    fn drop(&mut self) {
        let command = format!(
            "rmdir {lock} 2>/dev/null || true",
            lock = q(&format!("{}.thegn-lock", self.destination))
        );
        match self.runner.host_exec(&command, secs(30)) {
            Ok(_) | Err(_) => {}
        }
    }
}

/// A remote-OCI worktree materialization that admission has not yet approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteSyncPlan {
    pub(crate) authority: String,
    pub(crate) slug: String,
    pub(crate) recursive_submodules: bool,
}

/// Degrade an unavailable strong OCI runtime and plan remote-OCI worktree
/// materialization without contacting the remote host or changing mounts. The
/// probe only runs for a local Linux placement (see `probes_apply`); a remote
/// or macOS-local engine keeps the requested runtime. Runtime degradation must
/// happen before sandbox gates because those gates inspect the effective runtime
/// and capabilities.
pub(crate) fn plan_spec_before_ensure(
    spec: &mut thegn_core::sandbox::SandboxSpec,
    worktree: &str,
    recursive_submodules: bool,
    warnings: &mut Vec<String>,
) -> Option<RemoteSyncPlan> {
    plan_spec_before_ensure_with_host(
        spec,
        worktree,
        recursive_submodules,
        warnings,
        thegn_core::sandbox_backend::host_os(),
        &|binary| thegn_core::util::which_path(binary).is_some(),
        &thegn_core::util::kvm_accessible,
    )
}

/// `plan_spec_before_ensure` with the host OS and the runtime probes injected,
/// so the "probe only the machine that runs the engine" rule is testable from
/// any machine.
fn plan_spec_before_ensure_with_host(
    spec: &mut thegn_core::sandbox::SandboxSpec,
    worktree: &str,
    recursive_submodules: bool,
    warnings: &mut Vec<String>,
    os: thegn_core::sandbox_backend::HostOs,
    binary_present: &dyn Fn(&str) -> bool,
    kvm: &dyn Fn() -> bool,
) -> Option<RemoteSyncPlan> {
    if probes_apply(spec.placement.is_local(), os)
        && let Some(w) = degrade_oci_runtime_with(spec, binary_present, kvm)
    {
        thegn_core::msg::warn(&format!("{w} for {worktree}"));
        warnings.push(w);
    }
    (spec.backend.is_oci() && !spec.placement.is_local()).then(|| RemoteSyncPlan {
        authority: format!(
            "{}|{}",
            spec.backend.label(),
            ssh_authority(&spec.placement)
        ),
        slug: spec.name.clone(),
        recursive_submodules,
    })
}

/// Apply a previously admitted remote-OCI worktree plan and repoint the
/// container bind at `/workspace`. Successful materialization replaces the
/// local path-preserving mounts with a self-contained remote clone. A sync
/// failure warns and retains the existing mounts for manual recovery.
pub(crate) fn apply_remote_sync(
    spec: &mut thegn_core::sandbox::SandboxSpec,
    plan: &RemoteSyncPlan,
    worktree: &str,
    warnings: &mut Vec<String>,
) {
    let runner = OciRunner::new(spec.placement.clone());
    apply_remote_sync_with(spec, plan, worktree, warnings, |plan, warnings| {
        sync_worktree(
            &runner,
            worktree,
            &plan.authority,
            &plan.slug,
            plan.recursive_submodules,
            warnings,
        )
    });
}

/// Apply a plan through the supplied sync operation. This seam keeps admission
/// ordering testable without starting a runner or performing remote I/O.
pub(crate) fn apply_remote_sync_with(
    spec: &mut thegn_core::sandbox::SandboxSpec,
    plan: &RemoteSyncPlan,
    worktree: &str,
    warnings: &mut Vec<String>,
    sync: impl FnOnce(&RemoteSyncPlan, &mut Vec<String>) -> Result<String, String>,
) {
    match sync(plan, warnings) {
        Ok(remote_path) => {
            thegn_core::host::mount_remote_worktree(spec, &remote_path, REMOTE_WORKTREE_DEST)
        }
        Err(e) => {
            let warning = format!(
                "remote worktree sync failed: {e}; after saving any work in it, manual recovery on the remote host: run `rm -rf \"$HOME/thegn-worktrees/{0}.thegn-staging\" \"$HOME/thegn-worktrees/{0}.thegn-staging.thegn-owner\" \"$HOME/thegn-worktrees/{0}\" \"$HOME/thegn-worktrees/{0}.thegn-incomplete\" \"$HOME/thegn-worktrees/{0}.thegn-synced\" \"$HOME/thegn-worktrees/{0}.bundle\" \"$HOME/thegn-worktrees/{0}.bundle.thegn-owner\" \"$HOME/thegn-worktrees/{0}.thegn-lock\"`, then retry",
                spec.name
            );
            warnings.push(warning.clone());
            thegn_core::msg::warn(&format!("{warning} (worktree {worktree})"));
        }
    }
}

/// Runtime probes describe the machine that runs the engine: only a local
/// placement on a Linux host may use them. A remote placement and a macOS-local
/// engine (whose runtime lives in the podman machine) keep the requested runtime.
pub(crate) fn probes_apply(
    placement_is_local: bool,
    os: thegn_core::sandbox_backend::HostOs,
) -> bool {
    placement_is_local && os == thegn_core::sandbox_backend::HostOs::Linux
}

/// The keep-or-degrade probe half of `plan_spec_before_ensure`: when `spec`
/// requests a strong OCI runtime (`runsc`/`krun`) that cannot run here — the
/// runtime binary is absent, or (for libkrun) `/dev/kvm` cannot be opened
/// read-write — clear it so the container falls back to the daemon default
/// instead of failing `create --runtime …`. Returns the user-facing reason when
/// it degraded, else `None`. The rule itself is the unit-tested pure
/// [`thegn_core::sandbox_runtime::decide`]; the probes are injected so tests need
/// neither `/dev/kvm` nor the runtime binary.
pub(crate) fn degrade_oci_runtime_with(
    spec: &mut thegn_core::sandbox::SandboxSpec,
    binary_present: &dyn Fn(&str) -> bool,
    kvm: &dyn Fn() -> bool,
) -> Option<String> {
    use thegn_core::sandbox_runtime::{RuntimeDecision, decide, runtime_req};
    // Engines without a `--runtime` flag never honor the value, so there is
    // nothing to probe and nothing to degrade: keep the spec exactly as the
    // user configured it and let the resolver warn.
    if !spec.backend.accepts_runtime_flag() {
        return None;
    }
    let requested = spec.oci_runtime.clone();
    let requested = requested.as_deref()?;
    let req = runtime_req(requested.trim())?;
    let binary_present = binary_present(req.binary);
    let kvm_present = !req.needs_kvm || kvm();
    match decide(Some(requested), binary_present, kvm_present) {
        RuntimeDecision::Keep => None,
        RuntimeDecision::Degrade(reason) => {
            spec.oci_runtime = None;
            Some(reason)
        }
    }
}

/// Sync `worktree` to `runner`'s remote host under `~/thegn-worktrees/<slug>`
/// and return the resolved absolute remote path. `slug` should be the sandbox
/// container name (deterministic + unique per worktree), so the materialized
/// tree maps 1:1 to the container that binds it. A successful sync is cached
/// by worktree for this process; a later process refreshes the destination.
/// Existing destinations and failed attempts are retained.
pub(crate) fn sync_worktree(
    runner: &OciRunner,
    worktree: &str,
    authority: &str,
    slug: &str,
    recursive_submodules: bool,
    warnings: &mut Vec<String>,
) -> Result<String, String> {
    let canonical = std::fs::canonicalize(worktree)
        .map_err(|error| format!("could not resolve local worktree for remote sync: {error}"))?;
    let canonical = canonical
        .to_str()
        .ok_or_else(|| "local worktree path is not valid UTF-8".to_string())?;
    let head = local_git(worktree, &["rev-parse", "HEAD"])
        .ok_or_else(|| "could not determine local HEAD for remote sync".to_string())?;
    let key = sync_key(canonical, authority, slug, &head);
    let identity = attempt_identity(canonical, authority, slug, &head);
    let is_ssh = matches!(runner.placement(), thegn_core::placement::Placement::Ssh(_));
    let target = ssh_staging_target(runner.placement(), slug);
    sync_once(&SYNCED, &key, || {
        let journal_dir = thegn_svc::sync_journal::dir();
        let mut entry = thegn_svc::sync_journal::SshStagingEntry {
            version: thegn_svc::sync_journal::SSH_STAGING_VERSION,
            transfer_kind: thegn_svc::sync_journal::SshTransferKind::SshStaging,
            worktree: canonical.to_owned(),
            target: target.clone(),
            staging_identity: identity.clone(),
            retry_class: thegn_svc::sync_journal::SshRetryClass::Fatal,
            updated_at_ms: thegn_core::util::now_ms(),
        };
        if is_ssh {
            thegn_svc::sync_journal::claim_ssh_staging_at(&journal_dir, &entry)
                .map_err(|error| format!("could not persist SSH staging attempt: {error}"))?;
        }

        let claim_entry = entry.clone();
        let claim_journal_dir = journal_dir.clone();
        let result = sync_worktree_uncached(
            runner,
            UncachedSync {
                worktree,
                slug,
                identity: &identity,
                generation: &head,
                recursive_submodules,
                warnings,
                on_claim: Box::new(move || {
                    if is_ssh {
                        thegn_svc::sync_journal::record_ssh_staging_after_claim_at(
                            &claim_journal_dir,
                            &claim_entry,
                        )
                        .map_err(|error| {
                            format!("could not persist claimed SSH staging attempt: {error}")
                        })?;
                    }
                    Ok(())
                }),
                retry_class: &mut entry.retry_class,
            },
        );
        match &result {
            Ok(_) => {
                if is_ssh
                    && let Err(error) = thegn_svc::sync_journal::remove_ssh_staging_owned_at(
                        &journal_dir,
                        canonical,
                        &target,
                        &identity,
                    )
                {
                    warnings.push(format!(
                        "could not clear completed SSH staging record: {error}"
                    ));
                }
            }
            Err(error) => {
                entry.updated_at_ms = thegn_core::util::now_ms();
                if is_ssh {
                    thegn_svc::sync_journal::update_ssh_staging_owned_at(&journal_dir, &entry)
                        .map_err(|journal_error| {
                            format!(
                                "{error}; could not persist SSH staging classification: {journal_error}"
                            )
                        })?;
                }
            }
        }
        result
    })
}

fn ssh_staging_target(placement: &thegn_core::placement::Placement, slug: &str) -> String {
    match placement {
        thegn_core::placement::Placement::Ssh(ssh) => {
            let mut hash = Sha256::new();
            for value in [
                ssh.host.as_str(),
                ssh.ssh_config.as_deref().unwrap_or(""),
                ssh.jump_host.as_deref().unwrap_or(""),
                ssh.identity.as_deref().unwrap_or(""),
            ] {
                hash.update((value.len() as u64).to_be_bytes());
                hash.update(value.as_bytes());
            }
            hash.update(ssh.port.to_be_bytes());
            hash.update([u8::from(ssh.forward_agent)]);
            hash.update(format!("{:?}", ssh.kind).as_bytes());
            let id = hash
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            format!("ssh:{id}|{slug}")
        }
        _ => format!("non-ssh|{slug}"),
    }
}

struct UncachedSync<'a> {
    worktree: &'a str,
    slug: &'a str,
    identity: &'a str,
    generation: &'a str,
    recursive_submodules: bool,
    warnings: &'a mut Vec<String>,
    on_claim: Box<dyn FnOnce() -> Result<(), String>>,
    retry_class: &'a mut thegn_svc::sync_journal::SshRetryClass,
}

fn sync_worktree_uncached(runner: &OciRunner, attempt: UncachedSync<'_>) -> Result<String, String> {
    let UncachedSync {
        worktree,
        slug,
        identity,
        generation,
        recursive_submodules,
        warnings,
        on_claim,
        retry_class,
    } = attempt;
    // 0. Refuse an oversized untracked set before touching the remote host.
    untracked_budget(untracked_size(worktree)?)?;

    // 1. Claim the destination atomically. A matching marker resumes that
    //    attempt after its prior transfer has stopped; mismatches are retained.
    let prep = claim_command(slug, identity);
    let placement = runner.placement();
    let (ok, path, err) = sync_host_exec(
        runner,
        placement,
        "destination claim",
        &prep,
        secs(60),
        retry_class,
    )?;
    let claim = path.trim();
    if !ok || claim.is_empty() {
        return Err(format!(
            "remote destination is unavailable or already exists; retained for reconciliation: {}",
            err.trim()
        ));
    }
    let (reused, dir) = if let Some(path) = claim.strip_prefix("REUSED:") {
        (true, path.to_string())
    } else if let Some(path) = claim
        .strip_prefix("NEW:")
        .or_else(|| claim.strip_prefix("RESUME:"))
    {
        (false, path.to_string())
    } else {
        return Err("remote destination claim returned an invalid response".to_string());
    };
    let staging = format!("{dir}.thegn-staging");
    let _claim_lock = SyncClaimLock {
        runner,
        destination: dir.clone(),
    };
    on_claim()?;
    let materialized_dir = if reused { &dir } else { &staging };
    if reused {
        warnings.push(format!(
            "reusing completed remote worktree at {dir} and syncing current local state"
        ));
    }

    // 2. Stream a bundle of the captured generation, then clone it remotely.
    runner
        .pipe_local_to_host_bounded(
            &[
                "git".into(),
                "-C".into(),
                worktree.into(),
                "bundle".into(),
                "create".into(),
                "-".into(),
                // A bundle needs a ref (a bare object ID makes git refuse an
                // empty bundle); promotion re-checks HEAD against `generation`.
                "HEAD".into(),
            ],
            &format!("set -C; cat > {}.bundle", q(&dir)),
            secs(600),
            u64::MAX,
        )
        .map_err(|error| {
            remote_sync_pipe_error_classified(
                placement,
                "git bundle",
                "check the local Git worktree and retry",
                error,
                retry_class,
            )
        })?;
    if !reused {
        let (ok, _o, err) = sync_host_exec(
            runner,
            placement,
            "remote clone",
            &format!(
                "git clone -q {bundle} {staging}",
                bundle = q(&format!("{dir}.bundle")),
                staging = q(&staging),
            ),
            secs(600),
            retry_class,
        )?;
        if !ok {
            // Retain the bundle as part of this interrupted attempt; the incomplete
            // marker identifies the destination as requiring reconciliation.
            return Err(format!("remote clone failed: {}", err.trim()));
        }
    }
    // Restore the branch name (clone lands on detached HEAD), or advance an
    // existing checkout to the newly fetched local HEAD.
    let branch = local_git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok_or_else(|| "could not determine local worktree branch".to_string())?;
    let (ok, _out, err) = sync_host_exec(
        runner,
        placement,
        "remote branch setup",
        &if reused {
            refresh_command(&dir, &branch, recursive_submodules)
        } else {
            restore_command(
                &staging,
                &format!("{dir}.bundle"),
                &branch,
                recursive_submodules,
            )
        },
        secs(600),
        retry_class,
    )?;
    if !ok {
        return Err(format!(
            "remote branch or submodule setup failed: {}",
            err.trim()
        ));
    }

    // 3. Apply working state: tracked diff, then untracked files.
    if should_apply_tracked_diff(worktree, generation)? {
        runner
            .pipe_local_to_host_bounded(
                &tracked_diff_argv(worktree, generation),
                &apply_diff_command(materialized_dir),
                secs(180),
                MAX_SYNC_BYTES,
            )
            .map_err(|e| {
                remote_sync_pipe_error_classified(
                    placement,
                    "tracked diff",
                    "commit or revert large tracked changes, then retry",
                    e,
                    retry_class,
                )
            })?;
    }
    runner
        .pipe_local_to_host_bounded(
            &[
                "bash".into(),
                "-o".into(),
                "pipefail".into(),
                "-c".into(),
                format!(
                    "git -C {wt} ls-files --others --exclude-standard -z | tar -C {wt} --null -T - -cf -",
                    wt = q(worktree),
                ),
            ],
            &format!("tar -C {d} -xf -", d = q(materialized_dir)),
            secs(180),
            UNTRACKED_STREAM_LIMIT,
        )
        .map_err(|e| {
            remote_sync_pipe_error_classified(
                placement,
                "untracked files",
                "add build outputs and other large untracked paths to .gitignore, then retry",
                e,
                retry_class,
            )
        })?;
    if !reused {
        if !generation_is_current(worktree, generation) {
            return Err("local HEAD changed during remote sync; staging retained".to_string());
        }
        let (ok, _out, err) = sync_host_exec(
            runner,
            placement,
            "remote worktree promotion",
            &promote_command(&staging, &dir),
            secs(60),
            retry_class,
        )?;
        if !ok {
            return Err(format!("remote worktree promotion failed: {}", err.trim()));
        }
    }
    runner
        .host_exec_classified(&record_command(&dir), secs(30))
        .map_err(|error| {
            remote_sync_pipe_error_classified(
                placement,
                "remote state record",
                "retry the remote sync",
                error,
                retry_class,
            )
        })
        .and_then(|(ok, _out, err)| {
            if ok {
                Ok(())
            } else {
                Err(format!(
                    "remote worktree state record failed: {}",
                    err.trim()
                ))
            }
        })?;
    runner
        .host_exec_classified(&cleanup_attempt_command(&dir, identity, reused), secs(30))
        .map_err(|error| {
            remote_sync_pipe_error_classified(
                placement,
                "completion marker cleanup",
                "retry the remote sync",
                error,
                retry_class,
            )
        })
        .and_then(|(ok, _out, err)| {
            if ok {
                Ok(())
            } else {
                Err(format!(
                    "remote completion marker cleanup failed: {}",
                    err.trim()
                ))
            }
        })?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_SYNC_BYTES, MAX_SYNC_FILES, SyncCache, UNTRACKED_STREAM_LIMIT, UntrackedSize,
        apply_diff_command, apply_remote_sync_with, attempt_identity, claim_command,
        degrade_oci_runtime_with, pipe_step_error, plan_spec_before_ensure,
        plan_spec_before_ensure_with_host, probes_apply, promote_command, q, record_command,
        refresh_command, restore_command, should_apply_tracked_diff, ssh_none_guard, sync_key,
        sync_once, untracked_budget, untracked_size,
    };
    use std::process::Command;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    fn fake_ssh_runner(
        script: &str,
    ) -> (
        thegn_svc::host::OciRunner,
        tempfile::TempDir,
        thegn_core::testenv::EnvGuard,
    ) {
        let dir = tempfile::tempdir().expect("fake ssh directory");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("create fake bin");
        let ssh = bin.join("ssh");
        std::fs::write(&ssh, format!("#!/bin/sh\n{script}\n")).expect("write fake ssh");
        thegn_core::fsperm::make_executable_for_test(&ssh).expect("make fake ssh executable");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let thegn_dir = dir.path().join("thegn-home");
        std::fs::create_dir_all(thegn_dir.join("run")).expect("create isolated SSH control dir");
        let thegn_dir = thegn_dir.to_str().expect("UTF-8 test home");
        let state_home = dir.path().join("state");
        let state_home = state_home.to_str().expect("UTF-8 test state home");
        let env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("PATH", Some(&path)),
            ("THEGN_DIR", Some(thegn_dir)),
            ("XDG_STATE_HOME", Some(state_home)),
        ]);
        let ssh = thegn_core::placement::SshPlacement::plain(
            "build-host-1".into(),
            22,
            false,
            thegn_core::placement::TransportKind::Ssh,
        );
        (
            thegn_svc::host::OciRunner::new(thegn_core::placement::Placement::Ssh(ssh)),
            dir,
            env,
        )
    }

    #[test]
    fn remote_sync_sealed_ssh_none_refuses_a_bare_remote_shell() {
        let error = ssh_none_guard(
            &sandbox_spec(thegn_core::sandbox::Backend::None, true),
            thegn_core::config::SandboxBackend::None,
            true,
            false,
            "remote",
            "ssh:builder",
            thegn_core::config::SandboxProfile::Sealed,
        )
        .unwrap_err();
        let halt = error.downcast_ref::<crate::agent::SandboxHalt>().unwrap();
        assert!(halt.sealed_home);
        assert!(halt.reason.contains("remote container runtime"));
        assert!(halt.reason.contains("bare SSH shell"));
    }

    #[test]
    fn remote_sync_ssh_no_runtime_halt_names_backend_none() {
        let error = ssh_none_guard(
            &sandbox_spec(thegn_core::sandbox::Backend::None, true),
            thegn_core::config::SandboxBackend::Auto,
            false,
            false,
            "remote",
            "ssh:builder",
            thegn_core::config::SandboxProfile::Hardened,
        )
        .unwrap_err();
        let halt = error.downcast_ref::<crate::agent::SandboxHalt>().unwrap();
        assert!(halt.reason.starts_with(super::SSH_NO_RUNTIME_MARKER));
        assert!(
            halt.reason
                .contains("[env.remote.sandbox] backend = \"none\""),
            "{}",
            halt.reason
        );
        assert!(halt.reason.contains("NO sandbox"));
    }

    fn temp_home(label: &str) -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!(
            "thegn-remote-sync-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "exercise the remote claim shell fixture"
    )]
    fn run_sh(home: &std::path::Path, command: &str) -> std::process::Output {
        Command::new("sh")
            .args(["-c", command])
            .envs(thegn_core::testenv::state_env_all(home))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
    }

    #[expect(clippy::disallowed_methods, reason = "create a local Git fixture")]
    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let output = thegn_core::util::git_cmd(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[expect(clippy::disallowed_methods, reason = "inspect a local Git fixture")]
    fn run_git_output(dir: &std::path::Path, args: &[&str]) -> String {
        let output = thegn_core::util::git_cmd(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn local_sync_source() -> tempfile::TempDir {
        let source = tempfile::tempdir().expect("local sync source");
        run_git(source.path(), &["init", "-q"]);
        run_git(
            source.path(),
            &["config", "user.email", "thegn@example.invalid"],
        );
        run_git(source.path(), &["config", "user.name", "thegn test"]);
        std::fs::write(source.path().join("tracked.txt"), "initial\n").expect("source file");
        run_git(source.path(), &["add", "tracked.txt"]);
        run_git(
            source.path(),
            &["-c", "commit.gpgsign=false", "commit", "-qm", "initial"],
        );
        source
    }

    fn sync_error_with_fake_ssh(
        script: &str,
    ) -> (
        String,
        thegn_svc::host::OciRunner,
        tempfile::TempDir,
        tempfile::TempDir,
        thegn_core::testenv::EnvGuard,
    ) {
        let source = local_sync_source();
        let (runner, fake_dir, env) = fake_ssh_runner(script);
        let worktree = source.path().to_str().expect("UTF-8 source path");
        let error = super::sync_worktree(
            &runner,
            worktree,
            "fake-authority",
            "fake-sandbox",
            false,
            &mut Vec::new(),
        )
        .expect_err("fake SSH sync should fail");
        (error, runner, source, fake_dir, env)
    }

    #[test]
    fn attempt_identity_mismatch_retains_staging_and_marker() {
        let home = temp_home("claim");
        let mut first_spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, true);
        let first_plan =
            plan_spec_before_ensure(&mut first_spec, "/source", false, &mut Vec::new()).unwrap();
        let mut second_spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, true);
        if let thegn_core::placement::Placement::Ssh(ssh) = &mut second_spec.placement {
            ssh.port = 2222;
            ssh.jump_host = Some("jump-host-1".into());
        }
        assert_eq!(first_spec.placement.label(), second_spec.placement.label());
        let second_plan =
            plan_spec_before_ensure(&mut second_spec, "/source", false, &mut Vec::new()).unwrap();
        assert_ne!(first_plan.authority, second_plan.authority);
        let identity = attempt_identity("/source", &first_plan.authority, "sandbox", "head-a");
        assert_ne!(
            identity,
            attempt_identity("/source", &first_plan.authority, "other-sandbox", "head-a")
        );
        let command = claim_command("sandbox", &identity);
        let first = run_sh(&home, &command);
        assert!(first.status.success());
        let marker = home.join("thegn-worktrees/sandbox.thegn-staging/user-data");
        std::fs::write(&marker, b"keep").unwrap();
        let identity = home.join("thegn-worktrees/sandbox.thegn-incomplete");
        let recorded_identity = std::fs::read(&identity).unwrap();

        let changed_generation =
            attempt_identity("/source", &second_plan.authority, "sandbox", "head-a");
        let second = run_sh(&home, &claim_command("sandbox", &changed_generation));
        assert!(!second.status.success());
        assert_eq!(std::fs::read(&marker).unwrap(), b"keep");
        assert_eq!(std::fs::read(identity).unwrap(), recorded_identity);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn matching_attempt_lock_rejects_overlapping_claim() {
        let home = temp_home("claim-overlap");
        let command = claim_command("sandbox", "attempt-a");
        let first = run_sh(&home, &command);
        assert!(first.status.success());
        let staging = home.join("thegn-worktrees/sandbox.thegn-staging");
        let marker = home.join("thegn-worktrees/sandbox.thegn-incomplete");
        let overlapping = run_sh(&home, &command);
        assert!(!overlapping.status.success());
        assert!(staging.is_dir());
        assert_eq!(std::fs::read(marker).unwrap(), b"attempt-a");
        let released = run_sh(&home, "rmdir \"$HOME/thegn-worktrees/sandbox.thegn-lock\"");
        assert!(released.status.success());
        let retry = run_sh(&home, &command);
        assert!(String::from_utf8_lossy(&retry.stdout).starts_with("RESUME:"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ssh_sync_drop_leaves_journal_resumable() {
        use std::os::unix::fs::PermissionsExt;

        let home = temp_home("resume-transfer");
        let bin = home.join("bin");
        let source = home.join("source");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "agent@example.invalid"]);
        run_git(&source, &["config", "user.name", "agent"]);
        std::fs::write(source.join("tracked.txt"), "committed\n").unwrap();
        std::fs::write(source.join("payload"), "streamed contents\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(&source, &["add", "payload"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "initial"],
        );
        let ssh = bin.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nremote=\nfor arg do remote=$arg; done\nexec /bin/sh -c \"$remote\"\n",
        )
        .unwrap();
        let old_path = std::env::var("PATH").unwrap_or_default();
        let path_dirs = std::env::split_paths(&old_path).collect::<Vec<_>>();
        let real_head = path_dirs
            .iter()
            .map(|dir| dir.join("head"))
            .find(|path| path.is_file())
            .expect("resolve real head before installing fake PATH");
        let real_cat = path_dirs
            .iter()
            .map(|dir| dir.join("cat"))
            .find(|path| path.is_file())
            .expect("resolve real cat before installing fake PATH");
        let cat = bin.join("cat");
        std::fs::write(
            &cat,
            format!(
                "#!/bin/sh\nif [ $# -eq 0 ] && [ ! -e \"$HOME/.drop-first-bundle\" ]; then\n  : > \"$HOME/.drop-first-bundle\"\n  {} -c 256\n  exit 255\nfi\nexec {} \"$@\"\n",
                q(&real_head.to_string_lossy()),
                q(&real_cat.to_string_lossy()),
            ),
        )
        .unwrap();
        for shim in [&ssh, &cat] {
            std::fs::set_permissions(shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let path = format!("{}:{old_path}", bin.display());
        let home_string = home.to_string_lossy().into_owned();
        let state_home = home.join("state");
        let state_home_string = state_home.to_string_lossy().into_owned();
        let _env = crate::testenv::EnvVarGuard::set(&[
            ("HOME", &home_string),
            ("PATH", &path),
            ("XDG_STATE_HOME", &state_home_string),
        ]);
        let mut ssh_placement = thegn_core::placement::SshPlacement::plain(
            "build-host-1".into(),
            22,
            false,
            thegn_core::placement::TransportKind::Ssh,
        );
        ssh_placement
            .extra_args
            .push("sentinel-proxy-credential".into());
        let runner =
            thegn_svc::host::OciRunner::new(thegn_core::placement::Placement::Ssh(ssh_placement));
        let canonical = std::fs::canonicalize(&source).unwrap();
        let head = run_git_output(&source, &["rev-parse", "HEAD"]);
        let slug = "resume-transfer-test";
        let target = super::ssh_staging_target(runner.placement(), slug);
        let identity = attempt_identity(
            canonical.to_str().unwrap(),
            "fake-ssh-authority",
            slug,
            &head,
        );
        let destination = home.join("thegn-worktrees").join(slug);
        let marker = home
            .join("thegn-worktrees")
            .join(format!("{slug}.thegn-incomplete"));
        let synced = home
            .join("thegn-worktrees")
            .join(format!("{slug}.thegn-synced"));
        let mut warnings = Vec::new();

        let first = super::sync_worktree(
            &runner,
            source.to_str().unwrap(),
            "fake-ssh-authority",
            slug,
            false,
            &mut warnings,
        );
        assert!(first.is_err());
        assert!(home.join(".drop-first-bundle").exists());
        assert_eq!(std::fs::read(&marker).unwrap(), identity.as_bytes());
        assert!(!destination.exists());
        assert!(!synced.exists());
        let staged = thegn_svc::sync_journal::load_ssh_staging_at(
            &thegn_svc::sync_journal::dir(),
            canonical.to_str().unwrap(),
            &target,
        )
        .unwrap()
        .unwrap();
        assert_eq!(staged.staging_identity, identity);
        assert_eq!(staged.target, target);
        assert_eq!(
            staged.retry_class,
            thegn_svc::sync_journal::SshRetryClass::Retryable
        );

        let journal_bytes = std::fs::read_dir(thegn_svc::sync_journal::dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|file| std::fs::read(file.path()).ok())
            .flatten()
            .collect::<Vec<_>>();
        assert!(!String::from_utf8_lossy(&journal_bytes).contains("sentinel-proxy-credential"));

        run_git(&source, &["config", "user.name", "agent-b"]);
        std::fs::write(source.join("tracked.txt"), "generation b\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "generation b",
            ],
        );
        let generation_b = super::sync_worktree(
            &runner,
            source.to_str().unwrap(),
            "fake-ssh-authority",
            slug,
            false,
            &mut warnings,
        );
        assert!(generation_b.is_err());
        let still_owned = thegn_svc::sync_journal::load_ssh_staging_at(
            &thegn_svc::sync_journal::dir(),
            canonical.to_str().unwrap(),
            &target,
        )
        .unwrap()
        .unwrap();
        assert_eq!(still_owned.staging_identity, identity);
        assert_eq!(
            still_owned.retry_class,
            thegn_svc::sync_journal::SshRetryClass::Retryable
        );
        run_git(&source, &["reset", "--hard", &head]);

        let second = super::sync_worktree(
            &runner,
            source.to_str().unwrap(),
            "fake-ssh-authority",
            slug,
            false,
            &mut warnings,
        );
        assert_eq!(second.unwrap(), destination.to_string_lossy().into_owned());
        assert_eq!(
            std::fs::read_to_string(destination.join("payload")).unwrap(),
            "streamed contents\n"
        );
        assert!(!marker.exists());
        assert!(synced.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn new_destination_claim_creates_staging_not_destination() {
        let home = temp_home("claim-staging");
        let result = run_sh(&home, &claim_command("fresh", "attempt-a"));
        let destination = home.join("thegn-worktrees/fresh");
        let staging = home.join("thegn-worktrees/fresh.thegn-staging");
        assert!(result.status.success());
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            format!("NEW:{}", destination.display())
        );
        assert!(staging.is_dir());
        assert!(!staging.join(".thegn-attempt").exists());
        assert!(
            home.join("thegn-worktrees/fresh.thegn-staging.thegn-owner")
                .exists()
        );
        assert!(!destination.exists());
        assert!(home.join("thegn-worktrees/fresh.thegn-incomplete").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn new_destination_claim_refuses_leftover_staging() {
        let home = temp_home("claim-staging-leftover");
        let staging = home.join("thegn-worktrees/fresh.thegn-staging");
        std::fs::create_dir_all(&staging).unwrap();
        let result = run_sh(&home, &claim_command("fresh", "attempt-a"));
        assert!(!result.status.success());
        assert!(staging.is_dir());
        assert!(!home.join("thegn-worktrees/fresh").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn destination_claim_refuses_symlinked_root() {
        let home = temp_home("claim-symlink-root");
        let target = home.join("redirected-worktrees");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, home.join("thegn-worktrees")).unwrap();

        let result = run_sh(&home, &claim_command("fresh", "attempt-a"));

        assert!(!result.status.success());
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn new_destination_claim_preserves_preexisting_bundle() {
        let home = temp_home("claim-bundle-leftover");
        let bundle = home.join("thegn-worktrees/fresh.bundle");
        std::fs::create_dir_all(bundle.parent().unwrap()).unwrap();
        std::fs::write(&bundle, b"unrelated bundle").unwrap();
        let result = run_sh(&home, &claim_command("fresh", "attempt-a"));
        assert!(!result.status.success());
        assert_eq!(std::fs::read(&bundle).unwrap(), b"unrelated bundle");
        assert!(!home.join("thegn-worktrees/fresh.thegn-staging").exists());
        assert!(!home.join("thegn-worktrees/fresh.thegn-incomplete").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn promote_moves_staging_into_place() {
        // Positive control for the new promotion helper.
        let home = temp_home("promote");
        let staging = home.join("thegn-worktrees/fresh.thegn-staging");
        let destination = home.join("thegn-worktrees/fresh");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("payload"), b"ready").unwrap();
        let result = run_sh(
            &home,
            &promote_command(staging.to_str().unwrap(), destination.to_str().unwrap()),
        );
        assert!(result.status.success());
        assert_eq!(
            std::fs::read(destination.join("payload"))
                .unwrap()
                .as_slice(),
            b"ready"
        );
        assert!(!staging.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn promote_refuses_existing_destination_and_keeps_staging() {
        // Positive control for the new promotion helper's collision refusal.
        let home = temp_home("promote-collision");
        let staging = home.join("thegn-worktrees/fresh.thegn-staging");
        let destination = home.join("thegn-worktrees/fresh");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("payload"), b"staged").unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("existing"), b"keep").unwrap();
        let result = run_sh(
            &home,
            &promote_command(staging.to_str().unwrap(), destination.to_str().unwrap()),
        );
        assert!(!result.status.success());
        assert_eq!(
            std::fs::read(staging.join("payload")).unwrap().as_slice(),
            b"staged"
        );
        assert_eq!(
            std::fs::read(destination.join("existing"))
                .unwrap()
                .as_slice(),
            b"keep"
        );
        assert!(String::from_utf8_lossy(&result.stderr).contains(
            "remote destination appeared during sync; staging retained for reconciliation"
        ));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn promote_refuses_symlinked_parent_and_preserves_staging() {
        let home = temp_home("promote-symlink-parent");
        let actual_root = home.join("remote-worktrees");
        std::fs::create_dir_all(&actual_root).unwrap();
        let staging = actual_root.join("fresh.thegn-staging");
        let destination = home.join("thegn-worktrees/fresh");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("payload"), b"staged").unwrap();
        std::os::unix::fs::symlink(&actual_root, home.join("thegn-worktrees")).unwrap();

        let result = run_sh(
            &home,
            &promote_command(staging.to_str().unwrap(), destination.to_str().unwrap()),
        );

        assert!(!result.status.success());
        assert!(staging.is_dir());
        assert_eq!(std::fs::read(staging.join("payload")).unwrap(), b"staged");
        assert!(!actual_root.join("fresh").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_attempt_preserves_symlinked_marker() {
        let home = temp_home("cleanup-symlink-marker");
        let root = home.join("thegn-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        let external = home.join("external-owner");
        std::fs::write(&external, b"attempt-a").unwrap();
        let marker = root.join("fresh.thegn-incomplete");
        std::os::unix::fs::symlink(&external, &marker).unwrap();

        let result = run_sh(
            &home,
            &super::cleanup_attempt_command(
                root.join("fresh").to_str().unwrap(),
                "attempt-a",
                false,
            ),
        );

        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("incomplete marker identity changed")
        );
        assert!(
            std::fs::symlink_metadata(&marker)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&external).unwrap(), b"attempt-a");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cleanup_attempt_removes_matching_regular_ownership_markers() {
        let home = temp_home("cleanup-matching-markers");
        let root = home.join("thegn-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        let destination = root.join("fresh");
        let marker = root.join("fresh.thegn-incomplete");
        let stage_owner = root.join("fresh.thegn-staging.thegn-owner");
        let bundle_owner = root.join("fresh.bundle.thegn-owner");
        for path in [&marker, &stage_owner, &bundle_owner] {
            std::fs::write(path, "attempt-a").unwrap();
        }

        let result = run_sh(
            &home,
            &super::cleanup_attempt_command(destination.to_str().unwrap(), "attempt-a", false),
        );

        assert!(result.status.success());
        assert!(!marker.exists());
        assert!(!stage_owner.exists());
        assert!(!bundle_owner.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cleanup_attempt_allows_absent_owners_for_reused_destination() {
        let home = temp_home("cleanup-reused-no-owners");
        let root = home.join("thegn-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        let destination = root.join("fresh");
        let marker = root.join("fresh.thegn-incomplete");
        std::fs::write(&marker, "attempt-a").unwrap();

        let result = run_sh(
            &home,
            &super::cleanup_attempt_command(destination.to_str().unwrap(), "attempt-a", true),
        );

        assert!(result.status.success());
        assert!(!marker.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cleanup_attempt_requires_all_owners_for_new_destination() {
        let home = temp_home("cleanup-missing-owner");
        let root = home.join("thegn-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        let destination = root.join("fresh");
        let marker = root.join("fresh.thegn-incomplete");
        let stage_owner = root.join("fresh.thegn-staging.thegn-owner");
        std::fs::write(&marker, "attempt-a").unwrap();
        std::fs::write(&stage_owner, "attempt-a").unwrap();

        let result = run_sh(
            &home,
            &super::cleanup_attempt_command(destination.to_str().unwrap(), "attempt-a", false),
        );

        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("required remote ownership path is missing")
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"attempt-a");
        assert_eq!(std::fs::read(&stage_owner).unwrap(), b"attempt-a");
        assert!(!root.join("fresh.bundle.thegn-owner").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cleanup_attempt_preserves_marker_when_later_owner_is_invalid() {
        let home = temp_home("cleanup-invalid-later-owner");
        let root = home.join("thegn-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        let destination = root.join("fresh");
        let marker = root.join("fresh.thegn-incomplete");
        let stage_owner = root.join("fresh.thegn-staging.thegn-owner");
        let bundle_owner = root.join("fresh.bundle.thegn-owner");
        std::fs::write(&marker, "attempt-a").unwrap();
        std::fs::write(&stage_owner, "attempt-a").unwrap();
        std::fs::write(&bundle_owner, "attempt-b").unwrap();

        let result = run_sh(
            &home,
            &super::cleanup_attempt_command(destination.to_str().unwrap(), "attempt-a", false),
        );

        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("ownership path identity changed")
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"attempt-a");
        assert_eq!(std::fs::read(&stage_owner).unwrap(), b"attempt-a");
        assert_eq!(std::fs::read(&bundle_owner).unwrap(), b"attempt-b");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cleanup_attempt_preserves_marker_for_changed_attempt_identity() {
        let home = temp_home("cleanup-changed-attempt");
        let root = home.join("thegn-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        let destination = root.join("fresh");
        let marker = root.join("fresh.thegn-incomplete");
        let stage_owner = root.join("fresh.thegn-staging.thegn-owner");
        std::fs::write(&marker, "attempt-b").unwrap();
        std::fs::write(&stage_owner, "attempt-a").unwrap();

        let result = run_sh(
            &home,
            &super::cleanup_attempt_command(destination.to_str().unwrap(), "attempt-a", false),
        );

        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("incomplete marker identity changed")
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"attempt-b");
        assert_eq!(std::fs::read(&stage_owner).unwrap(), b"attempt-a");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn promote_detects_destination_created_before_move() {
        let home = temp_home("promote-race");
        let staging = home.join("thegn-worktrees/fresh.thegn-staging");
        let destination = home.join("thegn-worktrees/fresh");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("payload"), b"staged").unwrap();
        let command = format!(
            "mv() {{ mkdir -p {}; printf 'concurrent' > {}/concurrent; command mv \"$@\"; }}; {}",
            destination.display(),
            destination.display(),
            promote_command(staging.to_str().unwrap(), destination.to_str().unwrap()),
        );

        let result = run_sh(&home, &command);
        assert!(!result.status.success());
        assert_eq!(
            std::fs::read(staging.join("payload")).unwrap().as_slice(),
            b"staged"
        );
        assert_eq!(
            std::fs::read(destination.join("concurrent"))
                .unwrap()
                .as_slice(),
            b"concurrent"
        );
        assert!(!destination.join("fresh.thegn-staging").exists());
        assert!(String::from_utf8_lossy(&result.stderr).contains(
            "remote destination appeared during sync; staging retained for reconciliation"
        ));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn apply_diff_command_reports_git_stderr() {
        let home = temp_home("apply-stderr");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        run_git(&checkout, &["init", "-q"]);
        let command = format!(
            "printf 'not a patch' | ({})",
            apply_diff_command(checkout.to_str().unwrap())
        );
        let result = run_sh(&home, &command);
        assert!(!result.status.success());
        assert!(!result.stderr.is_empty());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "run the local diff fixture")]
    fn tracked_diff_applies_despite_noprefix_and_forced_color_config() {
        let home = temp_home("diff-config");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(source.join("dir")).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        std::fs::write(
            source.join("dir/tracked.txt"),
            "first\nmiddle original\nlast\n",
        )
        .unwrap();
        run_git(&source, &["add", "dir/tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "initial"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        // Ordinary user diff preferences that make porcelain output unappliable.
        run_git(&source, &["config", "diff.noprefix", "true"]);
        run_git(&source, &["config", "color.diff", "always"]);
        run_git(&source, &["config", "diff.context", "0"]);
        let fsmonitor_marker = home.join("fsmonitor-ran");
        let fsmonitor = home.join("hostile-fsmonitor");
        std::fs::write(
            &fsmonitor,
            format!(
                "#!/bin/sh\ntouch '{}'\nprintf 'token'\n",
                fsmonitor_marker.display()
            ),
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&fsmonitor).is_err() {
            return;
        }
        run_git(
            &source,
            &["config", "core.fsmonitor", fsmonitor.to_str().unwrap()],
        );
        std::fs::write(
            source.join("dir/tracked.txt"),
            "first\nmiddle changed\nlast\n",
        )
        .unwrap();

        let argv = super::tracked_diff_argv(source.to_str().unwrap(), "HEAD");
        let patch = Command::new(&argv[0])
            .args(&argv[1..])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(patch.status.success());
        assert!(
            !fsmonitor_marker.exists(),
            "the host diff ran configured fsmonitor"
        );
        let patch_path = home.join("tracked.patch");
        std::fs::write(&patch_path, patch.stdout).unwrap();

        let result = run_sh(
            &home,
            &format!(
                "({}) < {}",
                apply_diff_command(checkout.to_str().unwrap()),
                patch_path.display()
            ),
        );
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(checkout.join("dir/tracked.txt")).unwrap(),
            "first\nmiddle changed\nlast\n"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn restore_failures_stop_before_bundle_cleanup() {
        let home = temp_home("restore");
        let checkout_dir = home.join("checkout");
        let checkout_bundle = home.join("checkout.bundle");
        std::fs::write(&checkout_bundle, b"retain").unwrap();
        let checkout = restore_command(
            checkout_dir.to_str().unwrap(),
            checkout_bundle.to_str().unwrap(),
            "main",
            true,
        );
        let checkout = format!("git() {{ return 41; }}; {checkout}");
        let checkout_result = run_sh(&home, &checkout);
        assert!(!checkout_result.status.success());
        assert!(checkout_bundle.exists());

        let submodule_dir = home.join("submodule");
        let submodule_bundle = home.join("submodule.bundle");
        std::fs::write(&submodule_bundle, b"retain").unwrap();
        let submodule = restore_command(
            submodule_dir.to_str().unwrap(),
            submodule_bundle.to_str().unwrap(),
            "",
            true,
        );
        let submodule = format!("git() {{ return 41; }}; {submodule}");
        let submodule_result = run_sh(&home, &submodule);
        assert!(!submodule_result.status.success());
        assert!(submodule_bundle.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn destination_claim_reuses_completed_checkout_and_refuses_incomplete_one() {
        let home = temp_home("reconcile");
        let command = claim_command("complete", "attempt-a");
        let first = run_sh(&home, &command);
        assert!(first.status.success());
        let complete = home.join("thegn-worktrees/complete");
        std::fs::rename(
            home.join("thegn-worktrees/complete.thegn-staging"),
            &complete,
        )
        .unwrap();
        run_git(&complete, &["init", "-q"]);
        std::fs::remove_file(home.join("thegn-worktrees/complete.thegn-incomplete")).unwrap();
        let released = run_sh(&home, "rmdir \"$HOME/thegn-worktrees/complete.thegn-lock\"");
        assert!(released.status.success());
        std::fs::write(home.join("thegn-worktrees/complete.bundle"), b"stale").unwrap();
        let reuse = run_sh(&home, &command);
        assert!(reuse.status.success());
        assert_eq!(
            std::fs::read(home.join("thegn-worktrees/complete.bundle")).unwrap(),
            b"stale"
        );
        assert_eq!(
            String::from_utf8_lossy(&reuse.stdout),
            format!("REUSED:{}", complete.display())
        );

        let incomplete_command = claim_command("incomplete", "attempt-a");
        let incomplete_first = run_sh(&home, &incomplete_command);
        assert!(incomplete_first.status.success());
        let refuse = run_sh(&home, &claim_command("incomplete", "attempt-b"));
        assert!(!refuse.status.success());
        assert!(
            home.join("thegn-worktrees/incomplete.thegn-incomplete")
                .exists()
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn destination_claim_refuses_unmarked_directory_inside_home_repository() {
        let home = temp_home("nested-claim");
        run_git(&home, &["init", "-q"]);
        let destination = home.join("thegn-worktrees/sandbox");
        std::fs::create_dir_all(&destination).unwrap();

        let result = run_sh(&home, &claim_command("sandbox", "attempt-a"));
        assert!(!result.status.success());
        assert!(!destination.join(".git").exists());
        assert!(
            !home
                .join("thegn-worktrees/sandbox.thegn-incomplete")
                .exists()
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn reused_checkout_refreshes_to_new_local_commit() {
        let home = temp_home("refresh");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        let tracked = source.join("tracked.txt");
        std::fs::write(&tracked, "first\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "first"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );

        std::fs::write(&tracked, "second commit\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "second"],
        );
        let bundle = format!("{}.bundle", checkout.display());
        run_git(&source, &["bundle", "create", &bundle, "HEAD"]);
        let branch = run_git_output(&source, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let command = refresh_command(checkout.to_str().unwrap(), &branch, false);
        let result = run_sh(&home, &command);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
            "second commit\n"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    fn reused_checkout_refresh_discards_prior_tracked_diff_before_reapplying_it() {
        let home = temp_home("refresh-dirty");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        let tracked = source.join("tracked.txt");
        std::fs::write(&tracked, "committed\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "initial"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );

        std::fs::write(&tracked, "dirty local state\n").unwrap();
        let patch = thegn_core::util::git_cmd(&source)
            .args(["diff", "--binary", "HEAD"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(patch.status.success());
        let patch_path = home.join("tracked.patch");
        std::fs::write(&patch_path, patch.stdout).unwrap();
        run_git(&checkout, &["apply", patch_path.to_str().unwrap()]);

        let record_result = run_sh(&home, &record_command(checkout.to_str().unwrap()));
        assert!(record_result.status.success());

        let bundle = format!("{}.bundle", checkout.display());
        run_git(&source, &["bundle", "create", &bundle, "HEAD"]);
        let branch = run_git_output(&source, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let result = run_sh(
            &home,
            &refresh_command(checkout.to_str().unwrap(), &branch, false),
        );
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        run_git(&checkout, &["apply", patch_path.to_str().unwrap()]);
        assert_eq!(
            std::fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
            "dirty local state\n"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn tracked_diff_guard_skips_clean_worktree_and_selects_dirty_worktree() {
        let home = temp_home("diff-guard");
        run_git(&home, &["init", "-q"]);
        run_git(&home, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&home, &["config", "user.name", "thegn test"]);
        let tracked = home.join("tracked.txt");
        std::fs::write(&tracked, "original\n").unwrap();
        run_git(&home, &["add", "tracked.txt"]);
        run_git(
            &home,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "initial"],
        );
        let head = run_git_output(&home, &["rev-parse", "HEAD"]);
        assert!(!should_apply_tracked_diff(home.to_str().unwrap(), &head).unwrap());
        std::fs::write(&tracked, "changed\n").unwrap();
        assert!(should_apply_tracked_diff(home.to_str().unwrap(), &head).unwrap());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn source_generation_change_is_detected_before_promotion() {
        let home = temp_home("generation-pin");
        run_git(&home, &["init", "-q"]);
        run_git(&home, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&home, &["config", "user.name", "thegn test"]);
        let tracked = home.join("tracked.txt");
        std::fs::write(&tracked, "first\n").unwrap();
        run_git(&home, &["add", "tracked.txt"]);
        run_git(
            &home,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "first"],
        );
        let generation = run_git_output(&home, &["rev-parse", "HEAD"]);
        std::fs::write(&tracked, "second\n").unwrap();
        run_git(&home, &["add", "tracked.txt"]);
        run_git(
            &home,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "second"],
        );

        assert!(!super::generation_is_current(
            home.to_str().unwrap(),
            &generation
        ));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn untracked_budget_table() {
        let size = |files, bytes| UntrackedSize { files, bytes };
        let cases = [
            (size(0, 0), true),
            (size(MAX_SYNC_FILES, MAX_SYNC_BYTES), true),
            (size(MAX_SYNC_FILES + 1, 0), false),
            (size(1, MAX_SYNC_BYTES + 1), false),
            (size(u64::MAX, u64::MAX), false),
        ];
        for (input, allowed) in cases {
            let result = untracked_budget(input);
            assert_eq!(result.is_ok(), allowed, "{input:?}");
            if let Err(message) = result {
                assert!(message.contains(&input.files.to_string()), "{message}");
                assert!(message.contains(&input.bytes.to_string()), "{message}");
                assert!(message.contains(".gitignore"), "{message}");
            }
        }
        const { assert!(UNTRACKED_STREAM_LIMIT > MAX_SYNC_BYTES) };
    }

    #[test]
    fn untracked_size_counts_unignored_files_without_following_symlinks() {
        let home = temp_home("untracked-size");
        run_git(&home, &["init", "-q"]);
        std::fs::write(home.join(".gitignore"), "ignored.bin\n").unwrap();
        std::fs::write(home.join("ignored.bin"), vec![0u8; 4096]).unwrap();
        std::fs::create_dir_all(home.join("sub")).unwrap();
        std::fs::write(home.join("sub/a.txt"), b"12345").unwrap();
        let big = temp_home("untracked-size-target");
        std::fs::write(big.join("big.bin"), vec![0u8; 8192]).unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "symlink fixture for the no-follow size check"
        )]
        let linked = std::process::Command::new("ln")
            .arg("-s")
            .arg(big.join("big.bin"))
            .arg(home.join("link"))
            .status()
            .unwrap();
        assert!(linked.success());
        let link_len = std::fs::symlink_metadata(home.join("link")).unwrap().len();

        let size = untracked_size(home.to_str().unwrap()).unwrap();

        // .gitignore + sub/a.txt + link; ignored.bin is excluded.
        assert_eq!(size.files, 3, "{size:?}");
        let gitignore_len = "ignored.bin\n".len() as u64;
        assert_eq!(size.bytes, gitignore_len + 5 + link_len, "{size:?}");
        assert!(size.bytes < 8192, "the symlink target must not be counted");
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(big).unwrap();
    }

    #[test]
    fn untracked_size_counts_the_contents_of_a_nested_repository() {
        let home = temp_home("untracked-nested");
        run_git(&home, &["init", "-q"]);
        let inner = home.join("inner");
        std::fs::create_dir_all(inner.join("deep")).unwrap();
        run_git(&inner, &["init", "-q"]);
        std::fs::write(inner.join("deep/big.bin"), vec![0u8; 100_000]).unwrap();

        // `git ls-files --others` names the nested repo as one `inner/` entry,
        // but the untracked tar stream archives all of it.
        let size = untracked_size(home.to_str().unwrap()).unwrap();

        assert!(size.bytes >= 100_000, "{size:?}");
        assert!(size.files > 1, "{size:?}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn untracked_size_counts_non_utf8_nested_repository_paths() {
        let home = temp_home("untracked-nonutf8");
        run_git(&home, &["init", "-q"]);
        let Ok(relative) = crate::platform::path_from_git_bytes(b"inner-\xff") else {
            return;
        };
        let inner = home.join(relative);
        std::fs::create_dir_all(inner.join("nested")).unwrap();
        run_git(&inner, &["init", "-q"]);
        std::fs::write(inner.join("nested/file"), b"x").unwrap();

        let size = untracked_size(home.to_str().unwrap()).unwrap();

        assert!(size.files > 1, "{size:?}");
        assert!(size.bytes > 1, "{size:?}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn untracked_size_stops_at_the_archive_entry_limit() {
        let home = temp_home("untracked-entry-limit");
        run_git(&home, &["init", "-q"]);
        let nested = home.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        run_git(&nested, &["init", "-q"]);
        let wide = nested.join("wide");
        std::fs::create_dir_all(&wide).unwrap();
        for i in 0..=MAX_SYNC_FILES {
            std::fs::write(wide.join(format!("entry-{i}")), b"").unwrap();
        }

        let size = untracked_size(home.to_str().unwrap()).unwrap();

        assert_eq!(size.files, MAX_SYNC_FILES + 1, "{size:?}");
        assert!(untracked_budget(size).is_err());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn pipe_budget_errors_name_the_cap_and_the_fix() {
        let budget = pipe_step_error(
            "tracked diff",
            "commit or revert large tracked changes, then retry",
            thegn_svc::host::PipeError::Budget { limit: 42 },
        );
        assert!(budget.contains("tracked diff"), "{budget}");
        assert!(budget.contains("42 bytes"), "{budget}");
        assert!(budget.contains("commit or revert"), "{budget}");
    }

    #[test]
    fn ssh_timeout_classified() {
        if !cfg!(unix) {
            return;
        }
        let (runner, _dir, _env) = fake_ssh_runner("sleep 2");
        let producer = vec!["sh".to_string(), "-c".to_string(), "printf x".to_string()];
        let pipe_error = runner
            .pipe_local_to_host_bounded(
                &producer,
                "cat >/dev/null",
                std::time::Duration::from_secs(1),
                u64::MAX,
            )
            .expect_err("fake SSH exceeds the transfer deadline");
        let timeout = pipe_step_error("untracked files", "unused", pipe_error);
        assert_eq!(
            timeout,
            "untracked files: SSH transfer timed out after 1s (retryable)"
        );
        assert_eq!(
            pipe_step_error(
                "Kubernetes sync",
                "unused",
                thegn_svc::host::PipeError::Timeout { secs: 7 },
            ),
            "Kubernetes sync: timed out after 7s"
        );
    }

    #[test]
    fn ssh_unreachable_marks_env_degraded() {
        if !cfg!(unix) {
            return;
        }
        let (error, runner, _source, _dir, _env) = sync_error_with_fake_ssh(
            "printf 'Connection timed out: sentinel-ssh-host' >&2; exit 255",
        );
        assert!(error.contains("environment degraded"), "{error}");
        assert!(error.contains("retryable"), "{error}");
        assert!(!error.contains("sentinel-ssh-host"), "{error}");
        let ssh = match runner.placement() {
            thegn_core::placement::Placement::Ssh(ssh) => ssh,
            _ => unreachable!(),
        };
        let status = crate::ssh_probe::probe(ssh, Some("/remote/worktree"));
        assert!(!status.reachable, "{status:?}");
        assert_eq!(
            status.probe_result,
            crate::ssh_probe::SshProbeResult::Unreachable
        );
    }

    #[test]
    fn ssh_auth_failure_at_destination_claim_is_redacted_and_permanent() {
        if !cfg!(unix) {
            return;
        }
        let (error, _runner, source, _dir, _env) =
            sync_error_with_fake_ssh("printf 'Permission denied: sentinel-auth-ssh' >&2; exit 255");
        assert!(error.contains("authentication rejected"), "{error}");
        assert!(error.contains("not retryable"), "{error}");
        assert!(!error.contains("sentinel-auth-ssh"), "{error}");
        let canonical = std::fs::canonicalize(source.path()).unwrap();
        let staged = thegn_svc::sync_journal::load_ssh_staging_at(
            &thegn_svc::sync_journal::dir(),
            canonical.to_str().unwrap(),
            &super::ssh_staging_target(_runner.placement(), "fake-sandbox"),
        )
        .unwrap()
        .unwrap();
        let head =
            super::local_git(source.path().to_str().unwrap(), &["rev-parse", "HEAD"]).unwrap();
        let expected_identity = super::attempt_identity(
            canonical.to_str().unwrap(),
            "fake-authority",
            "fake-sandbox",
            &head,
        );
        assert_eq!(staged.staging_identity, expected_identity);
        assert_eq!(
            staged.target,
            super::ssh_staging_target(_runner.placement(), "fake-sandbox")
        );
        assert_eq!(
            staged.retry_class,
            thegn_svc::sync_journal::SshRetryClass::Fatal
        );
    }

    #[test]
    fn remote_destination_claim_failure_stays_distinct_from_ssh_transport() {
        if !cfg!(unix) {
            return;
        }
        let (error, _runner, _source, _dir, _env) = sync_error_with_fake_ssh(
            "printf 'destination-already-claimed (retryable)' >&2; exit 1",
        );
        assert!(error.contains("already exists"), "{error}");
        assert!(error.contains("destination-already-claimed"), "{error}");
        assert!(!error.contains("environment degraded"), "{error}");
        let canonical = std::fs::canonicalize(_source.path()).unwrap();
        let target = super::ssh_staging_target(_runner.placement(), "fake-sandbox");
        let staged = thegn_svc::sync_journal::load_ssh_staging_at(
            &thegn_svc::sync_journal::dir(),
            canonical.to_str().unwrap(),
            &target,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            staged.retry_class,
            thegn_svc::sync_journal::SshRetryClass::Fatal
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_non_ssh_materialization_leaves_no_ssh_journal_row() {
        use std::os::unix::fs::PermissionsExt;

        let state = tempfile::tempdir().unwrap();
        let state_home = state.path().to_string_lossy().into_owned();
        let _env = crate::testenv::EnvVarGuard::set(&[("XDG_STATE_HOME", &state_home)]);
        let source = local_sync_source();
        let kubectl = state.path().join("kubectl");
        std::fs::write(
            &kubectl,
            "#!/bin/sh\nprintf 'failed k8s exec' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&kubectl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runner = thegn_svc::host::OciRunner::new(thegn_core::placement::Placement::K8s(
            thegn_core::placement::K8sPlacement {
                kubectl: kubectl.to_string_lossy().into_owned(),
                context: None,
                namespace: None,
                pod: "build-pod".into(),
                container: None,
                pod_template: None,
                image: None,
            },
        ));
        let worktree = source.path().to_str().unwrap();
        assert!(
            super::sync_worktree(
                &runner,
                worktree,
                "k8s-authority",
                "k8s-sandbox",
                false,
                &mut Vec::new(),
            )
            .is_err()
        );
        let canonical = std::fs::canonicalize(source.path()).unwrap();
        assert_eq!(
            thegn_svc::sync_journal::load_ssh_staging_at(
                &thegn_svc::sync_journal::dir(),
                canonical.to_str().unwrap(),
                &super::ssh_staging_target(runner.placement(), "k8s-sandbox"),
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn ssh_mid_stream_failure_is_classified_after_destination_claim() {
        if !cfg!(unix) {
            return;
        }
        let dir = tempfile::tempdir().expect("fake SSH state directory");
        let state = dir.path().join("claimed");
        let script = format!(
            "if [ ! -e '{}' ]; then : > '{}'; printf 'NEW:/tmp/thegn-fake-destination\\n'; exit 0; fi; head -c 1 >/dev/null; printf 'Connection reset: sentinel-midstream-ssh' >&2; exit 255",
            state.display(),
            state.display(),
        );
        let (error, _runner, _source, _fake, _env) = sync_error_with_fake_ssh(&script);
        assert!(error.contains("transfer interrupted"), "{error}");
        assert!(error.contains("retryable"), "{error}");
        assert!(!error.contains("sentinel-midstream-ssh"), "{error}");
    }

    #[test]
    fn ssh_failure_during_remote_clone_is_redacted() {
        if !cfg!(unix) {
            return;
        }
        let dir = tempfile::tempdir().expect("fake SSH state directory");
        let state = dir.path().join("calls");
        let script = format!(
            "n=$(cat '{}' 2>/dev/null || printf 0); n=$((n + 1)); printf '%s' \"$n\" > '{}'; case \"$n\" in 1) printf 'NEW:/tmp/thegn-fake-destination\\n' ;; 2) cat >/dev/null ;; 3) printf 'Connection refused: sentinel-clone-ssh' >&2; exit 255 ;; esac",
            state.display(),
            state.display(),
        );
        let (error, _runner, _source, _fake, _env) = sync_error_with_fake_ssh(&script);
        assert!(error.contains("environment degraded"), "{error}");
        assert!(error.contains("retryable"), "{error}");
        assert!(!error.contains("sentinel-clone-ssh"), "{error}");
    }

    #[test]
    fn ssh_auth_failure_is_redacted_and_not_retryable() {
        let error = pipe_step_error(
            "git bundle",
            "unused",
            thegn_svc::host::PipeError::ExecFailure {
                kind: thegn_core::transport_error::ExecFailureKind::Authentication,
                class: thegn_core::transport_error::ErrorClass::Permanent,
            },
        );
        assert!(error.contains("authentication rejected"), "{error}");
        assert!(error.contains("not retryable"), "{error}");
        assert!(!error.contains("Permission denied"), "{error}");
    }

    #[test]
    fn ssh_trust_refusal_is_redacted_and_not_retryable() {
        let error = pipe_step_error(
            "destination claim",
            "unused",
            thegn_svc::host::PipeError::ExecFailure {
                kind: thegn_core::transport_error::ExecFailureKind::Refused,
                class: thegn_core::transport_error::ErrorClass::Permanent,
            },
        );
        assert!(error.contains("host key refused"), "{error}");
        assert!(error.contains("not retryable"), "{error}");
        assert!(!error.contains("Host key verification failed"), "{error}");
    }

    #[test]
    fn ssh_mid_stream_exit_is_reported_as_interrupted() {
        let error = pipe_step_error(
            "tracked diff",
            "unused",
            thegn_svc::host::PipeError::ExecFailure {
                kind: thegn_core::transport_error::ExecFailureKind::Interrupted,
                class: thegn_core::transport_error::ErrorClass::Transient,
            },
        );
        assert!(error.contains("transfer interrupted"), "{error}");
        assert!(error.contains("retryable"), "{error}");
    }

    #[test]
    fn second_sync_for_worktree_uses_cached_path_without_refresh() {
        let cache = SyncCache::default();
        let calls = AtomicUsize::new(0);
        let first = sync_once(&cache, "/repo/worktree", || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("/remote/thegn-worktrees/sandbox".to_string())
        })
        .unwrap();
        let second = sync_once(&cache, "/repo/worktree", || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("unexpected refresh".to_string())
        })
        .unwrap();

        assert_eq!(first, "/remote/thegn-worktrees/sandbox");
        assert_eq!(second, first);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn sync_key_changes_with_authority_slug_and_head() {
        let base = sync_key("/repo", "ssh:host-a", "sandbox-a", "head-a");
        assert_ne!(base, sync_key("/repo", "ssh:host-b", "sandbox-a", "head-a"));
        assert_ne!(base, sync_key("/repo", "ssh:host-a", "sandbox-b", "head-a"));
        assert_ne!(base, sync_key("/repo", "ssh:host-a", "sandbox-a", "head-b"));

        let cache = SyncCache::default();
        let calls = AtomicUsize::new(0);
        for key in [
            base,
            sync_key("/repo", "ssh:host-b", "sandbox-a", "head-a"),
            sync_key("/repo", "ssh:host-a", "sandbox-a", "head-b"),
        ] {
            sync_once(&cache, &key, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok("remote path".to_string())
            })
            .unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn refresh_refuses_remote_only_commit_and_keeps_it() {
        let home = temp_home("remote-commit");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        std::fs::write(source.join("tracked.txt"), "base\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        run_git(
            &checkout,
            &["config", "user.email", "thegn@example.invalid"],
        );
        run_git(&checkout, &["config", "user.name", "thegn test"]);
        std::fs::write(checkout.join("tracked.txt"), "remote commit\n").unwrap();
        run_git(&checkout, &["add", "tracked.txt"]);
        run_git(
            &checkout,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "remote"],
        );
        let remote_head = run_git_output(&checkout, &["rev-parse", "HEAD"]);
        let bundle = format!("{}.bundle", checkout.display());
        run_git(&source, &["bundle", "create", &bundle, "HEAD"]);
        let branch = run_git_output(&source, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let result = run_sh(
            &home,
            &refresh_command(checkout.to_str().unwrap(), &branch, false),
        );
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("remote-only commit"));
        assert_eq!(
            run_git_output(&checkout, &["rev-parse", "HEAD"]),
            remote_head
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refresh_refuses_symlinked_synced_record_before_reset() {
        let home = temp_home("refresh-symlink-record");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        std::fs::write(source.join("tracked.txt"), "tracked state\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        let outside_record = home.join("outside-record");
        let head = run_git_output(&checkout, &["rev-parse", "HEAD"]);
        let tree = run_git_output(&checkout, &["rev-parse", "HEAD^{tree}"]);
        std::fs::write(&outside_record, format!("{tree}\n{head}\n")).unwrap();
        let record = home.join("checkout.thegn-synced");
        std::os::unix::fs::symlink(&outside_record, &record).unwrap();
        let bundle = format!("{}.bundle", checkout.display());
        run_git(&source, &["bundle", "create", &bundle, "HEAD"]);
        let branch = run_git_output(&source, &["rev-parse", "--abbrev-ref", "HEAD"]);

        let result = run_sh(
            &home,
            &refresh_command(checkout.to_str().unwrap(), &branch, false),
        );

        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("synced-state identity changed"));
        assert_eq!(
            std::fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
            "tracked state\n"
        );
        assert!(!checkout.join(".git/FETCH_HEAD").exists());
        assert_eq!(
            std::fs::read_to_string(&outside_record).unwrap(),
            format!("{tree}\n{head}\n")
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refresh_refuses_dangling_synced_record_before_fetch() {
        let home = temp_home("refresh-dangling-record");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        std::fs::write(source.join("tracked.txt"), "tracked state\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        let record = home.join("checkout.thegn-synced");
        let missing_record = home.join("missing-record");
        std::os::unix::fs::symlink(&missing_record, &record).unwrap();
        let bundle = format!("{}.bundle", checkout.display());
        run_git(&source, &["bundle", "create", &bundle, "HEAD"]);
        let branch = run_git_output(&source, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let fetch_head = checkout.join(".git/FETCH_HEAD");

        let result = run_sh(
            &home,
            &refresh_command(checkout.to_str().unwrap(), &branch, false),
        );

        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("synced-state identity changed"));
        assert!(!fetch_head.exists());
        assert!(
            std::fs::symlink_metadata(&record)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!missing_record.exists());
        assert_eq!(
            std::fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
            "tracked state\n"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn refresh_refuses_nonregular_synced_record_before_fetch() {
        let home = temp_home("refresh-directory-record");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        std::fs::write(source.join("tracked.txt"), "tracked state\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        let record = home.join("checkout.thegn-synced");
        std::fs::create_dir(&record).unwrap();
        let bundle = format!("{}.bundle", checkout.display());
        run_git(&source, &["bundle", "create", &bundle, "HEAD"]);
        let branch = run_git_output(&source, &["rev-parse", "--abbrev-ref", "HEAD"]);

        let result = run_sh(
            &home,
            &refresh_command(checkout.to_str().unwrap(), &branch, false),
        );

        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("synced-state identity changed"));
        assert!(!checkout.join(".git/FETCH_HEAD").exists());
        assert!(record.is_dir());
        assert_eq!(
            std::fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
            "tracked state\n"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn refresh_accepts_amended_local_head_when_remote_state_matches_record() {
        let home = temp_home("refresh-amend");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        std::fs::write(source.join("tracked.txt"), "initial\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "initial"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        let record = run_sh(&home, &record_command(checkout.to_str().unwrap()));
        assert!(record.status.success());

        std::fs::write(source.join("tracked.txt"), "amended local commit\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--amend",
                "-qm",
                "amended",
            ],
        );
        let source_head = run_git_output(&source, &["rev-parse", "HEAD"]);
        let bundle = format!("{}.bundle", checkout.display());
        run_git(&source, &["bundle", "create", &bundle, "HEAD"]);
        let branch = run_git_output(&source, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let result = run_sh(
            &home,
            &refresh_command(checkout.to_str().unwrap(), &branch, false),
        );

        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            run_git_output(&checkout, &["rev-parse", "HEAD"]),
            source_head
        );
        assert_eq!(
            std::fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
            "amended local commit\n"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn refresh_refuses_new_remote_edit_and_untracked_file_since_last_sync() {
        let home = temp_home("remote-edits");
        let source = home.join("source");
        let checkout = home.join("checkout");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "thegn@example.invalid"]);
        run_git(&source, &["config", "user.name", "thegn test"]);
        std::fs::write(source.join("tracked.txt"), "base\n").unwrap();
        run_git(&source, &["add", "tracked.txt"]);
        run_git(
            &source,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
        );
        run_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        let bundle = format!("{}.bundle", checkout.display());
        run_git(&source, &["bundle", "create", &bundle, "HEAD"]);
        assert!(
            run_sh(&home, &record_command(checkout.to_str().unwrap()))
                .status
                .success()
        );
        std::fs::write(checkout.join("tracked.txt"), "remote edit\n").unwrap();
        std::fs::write(checkout.join("remote-only.txt"), "keep me\n").unwrap();
        let branch = run_git_output(&source, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let result = run_sh(
            &home,
            &refresh_command(checkout.to_str().unwrap(), &branch, false),
        );
        assert!(!result.status.success());
        assert!(
            std::fs::read_to_string(checkout.join("tracked.txt"))
                .unwrap()
                .contains("remote edit")
        );
        assert_eq!(
            std::fs::read_to_string(checkout.join("remote-only.txt")).unwrap(),
            "keep me\n"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn concurrent_syncs_for_worktree_run_materialization_once() {
        let cache = Arc::new(SyncCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(3));
        let mut threads = Vec::new();
        for _ in 0..2 {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let start = Arc::clone(&start);
            threads.push(std::thread::spawn(move || {
                start.wait();
                sync_once(&cache, "/repo/worktree", || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    Ok("/remote/thegn-worktrees/sandbox".to_string())
                })
                .unwrap()
            }));
        }
        start.wait();
        let paths = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(paths[0], "/remote/thegn-worktrees/sandbox");
        assert_eq!(paths[1], paths[0]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn sandbox_spec(
        backend: thegn_core::sandbox::Backend,
        remote: bool,
    ) -> thegn_core::sandbox::SandboxSpec {
        thegn_core::sandbox::SandboxSpec {
            backend,
            placement: if remote {
                thegn_core::placement::Placement::Ssh(thegn_core::placement::SshPlacement::plain(
                    "user@host".into(),
                    22,
                    false,
                    thegn_core::placement::TransportKind::Ssh,
                ))
            } else {
                thegn_core::placement::Placement::Local
            },
            image: Some("img:latest".into()),
            worktree: std::path::PathBuf::from("/wt/x"),
            mounts: vec![thegn_core::sandbox::Mount {
                host: "/wt/x".into(),
                dest: "/wt/x".into(),
                ro: false,
                cache: false,
            }],
            file_access: thegn_core::config::FileAccess::Worktree,
            name: "tg-wt".into(),
            ..thegn_core::sandbox::SandboxSpec::default()
        }
    }

    #[test]
    fn plan_for_remote_oci_spec_performs_no_upload_and_keeps_mounts() {
        let mut spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, true);
        let mounts = spec.mounts.clone();
        let plan = plan_spec_before_ensure(&mut spec, "/wt/x", false, &mut Vec::new())
            .expect("remote OCI spec needs a plan");

        assert_eq!(plan.slug, spec.name);
        assert_eq!(spec.mounts, mounts);
    }

    #[test]
    fn plan_is_none_for_local_or_non_oci_specs() {
        let mut local = sandbox_spec(thegn_core::sandbox::Backend::Podman, false);
        assert!(plan_spec_before_ensure(&mut local, "/wt/x", false, &mut Vec::new()).is_none());

        let mut non_oci = sandbox_spec(thegn_core::sandbox::Backend::None, true);
        assert!(plan_spec_before_ensure(&mut non_oci, "/wt/x", false, &mut Vec::new()).is_none());
    }

    #[test]
    fn remote_ssh_spec_keeps_runtime_unprobed() {
        let mut spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, true);
        spec.oci_runtime = Some("krun".into());

        // Linux, and both probes would degrade: the remote placement must stop
        // the probe from running at all, because PATH and /dev/kvm describe this
        // machine, not the engine's.
        let plan = plan_spec_before_ensure_with_host(
            &mut spec,
            "/wt/x",
            false,
            &mut Vec::new(),
            thegn_core::sandbox_backend::HostOs::Linux,
            &|_| false,
            &|| false,
        );

        assert!(plan.is_some());
        assert_eq!(spec.oci_runtime.as_deref(), Some("krun"));
    }

    #[test]
    fn macos_local_spec_not_degraded_by_local_path() {
        let mut spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, false);
        spec.oci_runtime = Some("runsc".into());

        // A macOS-local engine runs in the podman machine: this Mac's PATH says
        // nothing about it, so the probe must not run and the request survives.
        plan_spec_before_ensure_with_host(
            &mut spec,
            "/wt/x",
            false,
            &mut Vec::new(),
            thegn_core::sandbox_backend::HostOs::MacOs,
            &|_| false,
            &|| false,
        );

        assert_eq!(spec.oci_runtime.as_deref(), Some("runsc"));
    }

    #[test]
    fn linux_local_spec_degrades_when_probes_fail() {
        let mut spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, false);
        spec.oci_runtime = Some("krun".into());
        let mut warnings = Vec::new();

        let plan = plan_spec_before_ensure_with_host(
            &mut spec,
            "/wt/x",
            false,
            &mut warnings,
            thegn_core::sandbox_backend::HostOs::Linux,
            &|_| true,
            &|| false,
        );

        assert!(plan.is_none());
        assert_eq!(spec.oci_runtime, None);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("/dev/kvm"), "{warnings:?}");
    }

    #[test]
    fn linux_local_krun_without_kvm_access_degrades() {
        let mut spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, false);
        spec.oci_runtime = Some("krun".into());

        let warning = degrade_oci_runtime_with(&mut spec, &|_| true, &|| false);

        assert!(warning.is_some_and(|warning| warning.contains("/dev/kvm")));
        assert_eq!(spec.oci_runtime, None);
    }

    #[test]
    fn degrade_oci_runtime_skips_engines_without_runtime_flag() {
        for backend in [
            thegn_core::sandbox::Backend::Apple,
            thegn_core::sandbox::Backend::Smol,
            thegn_core::sandbox::Backend::Wsl,
        ] {
            let mut spec = sandbox_spec(backend, false);
            spec.oci_runtime = Some("runsc".into());
            let warning = degrade_oci_runtime_with(
                &mut spec,
                &|_| panic!("unsupported engine must not probe PATH"),
                &|| panic!("unsupported engine must not probe KVM"),
            );
            assert_eq!(warning, None, "{backend:?}");
            assert_eq!(spec.oci_runtime.as_deref(), Some("runsc"), "{backend:?}");
        }
    }

    #[test]
    fn probes_apply_table() {
        use thegn_core::sandbox_backend::HostOs;

        for (placement_is_local, os, expected) in [
            (true, HostOs::Linux, true),
            (true, HostOs::MacOs, false),
            (true, HostOs::Windows, false),
            (true, HostOs::Other, false),
            (false, HostOs::Linux, false),
            (false, HostOs::MacOs, false),
        ] {
            assert_eq!(probes_apply(placement_is_local, os), expected);
        }
    }

    #[test]
    fn apply_retargets_mounts_after_one_successful_upload() {
        let mut spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, true);
        let plan = plan_spec_before_ensure(&mut spec, "/wt/x", false, &mut Vec::new())
            .expect("remote OCI spec needs a plan");
        let mut calls = 0;
        apply_remote_sync_with(&mut spec, &plan, "/wt/x", &mut Vec::new(), |_, _| {
            calls += 1;
            Ok("/home/u/thegn-worktrees/x".into())
        });

        assert_eq!(calls, 1);
        assert_eq!(spec.worktree, std::path::PathBuf::from("/workspace"));
        assert_eq!(spec.mounts.len(), 1);
        assert_eq!(spec.mounts[0].host, "/home/u/thegn-worktrees/x");
    }

    #[test]
    fn apply_failure_keeps_mounts_and_pushes_the_recovery_warning() {
        let mut spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, true);
        spec.name = "sandbox".into();
        let mounts = spec.mounts.clone();
        let plan = plan_spec_before_ensure(&mut spec, "/wt/x", false, &mut Vec::new())
            .expect("remote OCI spec needs a plan");
        let mut warnings = Vec::new();
        apply_remote_sync_with(&mut spec, &plan, "/wt/x", &mut warnings, |_, _| {
            Err("boom".into())
        });

        assert_eq!(spec.mounts, mounts);
        assert!(
            warnings
                .first()
                .is_some_and(|warning| warning.starts_with("remote worktree sync failed: boom"))
        );
        assert!(warnings.first().is_some_and(|warning| {
            warning.contains("$HOME/thegn-worktrees/sandbox.thegn-staging")
        }));
        assert!(warnings.first().is_some_and(|warning| {
            warning
                .find("$HOME/thegn-worktrees/sandbox.thegn-staging")
                .zip(warning.find("$HOME/thegn-worktrees/sandbox\""))
                .is_some_and(|(staging, destination)| staging < destination)
        }));
    }

    #[test]
    fn compose_refused_plan_never_reaches_the_uploader() {
        let mut spec = sandbox_spec(thegn_core::sandbox::Backend::Podman, true);
        spec.compose = Some("compose.yml".into());
        spec.read_only_root = true;
        let plan = plan_spec_before_ensure(&mut spec, "/wt/x", false, &mut Vec::new());
        let mut calls = 0;
        if thegn_core::sandbox::compose_policy_refusal(&spec).is_none()
            && let Some(plan) = plan.as_ref()
        {
            apply_remote_sync_with(&mut spec, plan, "/wt/x", &mut Vec::new(), |_, _| {
                calls += 1;
                Ok("/remote/wt".into())
            });
        }

        assert!(thegn_core::sandbox::compose_policy_refusal(&spec).is_some());
        assert_eq!(calls, 0);
    }
}
