//! `thegn sandbox` — on-demand container-estate maintenance.
//!
//! `gc` is the startup orphan sweep runnable any time; `prune` reclaims
//! thegn-owned stopped containers and `thegn.managed` images/volumes (locally or
//! on a provisioned `--host`). Both are owned-only by construction — the removal
//! argv is built from `sandbox_manage` ownership witnesses / label-filtered
//! listings, so a foreign resource is never a candidate — and cleanup only ever
//! runs when explicitly invoked (never on a schedule).

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::outln;
use thegn_core::sandbox::{self, Backend, PruneKinds, PruneReport};
use thegn_core::sandbox_manage::{self as manage, human_bytes};
use thegn_core::store::WorkspaceStore;
use thegn_proc::{Limits, Stream};

/// Bounded per-command deadline for host-side prune (over the control channel).
const HOST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Inspect or change a worktree's sandbox isolation profile.
    Profile {
        #[command(subcommand)]
        action: super::sandbox_profile::Action,
    },
    /// Evaluate this repo's flake devShell once (`nix print-dev-env --json`, runs the
    /// flake as you) and cache its PATH for panes with `inject_devshell = true`.
    WarmDevshell {
        #[arg(long)]
        json: bool,
    },
    /// Remove thegn containers whose worktree no longer exists in the registry
    /// (the startup orphan sweep, on demand). Reports what it removed per
    /// backend; exit 0 even when there is nothing to do.
    Gc,
    /// Remove thegn-owned stopped containers and `thegn.managed` images/volumes.
    /// Owned-only; persistent-role volumes are always kept and named. Lists +
    /// confirms on a TTY; `--yes` executes non-interactively; `--dry-run` never
    /// removes. With `--host <name>`, prunes on that provisioned host over its
    /// control channel. With no kind flag, all three kinds are pruned.
    Prune {
        /// Prune on a provisioned `[host.<name>]` instead of locally.
        #[arg(long)]
        host: Option<String>,
        /// Execute without the interactive confirm (for scripts).
        #[arg(long)]
        yes: bool,
        /// List what would be removed and stop.
        #[arg(long)]
        dry_run: bool,
        /// Restrict to stopped containers.
        #[arg(long)]
        containers: bool,
        /// Restrict to `thegn.managed` images.
        #[arg(long)]
        images: bool,
        /// Restrict to `thegn.managed` volumes (persistent roles always kept).
        #[arg(long)]
        volumes: bool,
    },
    /// List running containers, with thegn-owned rows first.
    #[command(name = "ls")]
    List {
        /// Emit a stable JSON array instead of a human-readable table.
        #[arg(long)]
        json: bool,
        /// Include one bounded, non-streaming stats sample.
        #[arg(long)]
        stats: bool,
    },
    /// Stop, start, or restart an owned container.
    Ctl {
        #[arg(value_enum)]
        op: super::sandbox_containers::Control,
        /// Exact container name.
        name: String,
        /// Skip the interactive confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Print a bounded, non-following log tail for an owned container.
    Logs {
        /// Exact container name.
        name: String,
        /// Number of log lines to request (1–10,000).
        #[arg(long, default_value_t = 500, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        tail: u32,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Profile { action } => super::sandbox_profile::run(cfg, action),
        Action::WarmDevshell { json } => warm_devshell(json),
        Action::Gc => gc(),
        Action::Prune {
            host,
            yes,
            dry_run,
            containers,
            images,
            volumes,
        } => {
            let kinds = resolve_kinds(containers, images, volumes);
            match host {
                Some(name) => prune_host(cfg, &name, kinds, yes, dry_run),
                None => prune_local(kinds, yes, dry_run),
            }
        }
        Action::List { json, stats } => super::sandbox_containers::list(json, stats),
        Action::Ctl { op, name, yes } => super::sandbox_containers::ctl(op, &name, yes),
        Action::Logs { name, tail } => super::sandbox_containers::logs(&name, tail),
    }
}

fn warm_devshell(json: bool) -> Result<()> {
    let cwd = std::env::current_dir()?;
    warm_devshell_at(&cwd, json)
}

fn warm_devshell_at(cwd: &Path, json: bool) -> Result<()> {
    let cwd_text = cwd.to_string_lossy();
    let root: PathBuf = Db::open()
        .ok()
        .and_then(|db| db.repo_root_for(cwd_text.as_ref()).ok().flatten())
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(cwd))
        .unwrap_or_else(|| cwd.to_path_buf());
    let Some(key_before) = thegn_core::devenv::cache_key(&root) else {
        anyhow::bail!("no flake.nix here: {}", root.display());
    };

    let mut command = Command::new("nix");
    command.args(["print-dev-env", "--json"]).current_dir(&root);
    let limits = Limits {
        stdout: Stream::HeadOrFail {
            cap: 8 * 1024 * 1024,
        },
        stderr: Stream::Tail { cap: 16 * 1024 },
        ..Limits::silent(Duration::from_secs(600))
    };
    let cancel = AtomicBool::new(false);
    let run = thegn_proc::run(&mut command, &limits, &cancel);
    if !run.success() {
        let stderr = stderr_tail(&run.stderr.bytes);
        if stderr.is_empty() {
            anyhow::bail!("nix print-dev-env --json failed");
        }
        anyhow::bail!("nix print-dev-env --json failed: {stderr}");
    }
    let output = std::str::from_utf8(&run.stdout.bytes)?;
    let dev = thegn_core::devenv::parse_print_dev_env(output);
    if thegn_core::devenv::cache_key(&root).as_deref() != Some(key_before.as_str()) {
        anyhow::bail!(
            "flake.nix or flake.lock changed during evaluation; run `thegn sandbox warm-devshell` again"
        );
    }
    let path = thegn_core::devenv::store(&root, &dev).map_err(anyhow::Error::msg)?;
    let vars = dev.vars.len();
    let has_path = dev.path.is_some();
    if json {
        return super::emit_json(&serde_json::json!({
            "root": root.display().to_string(),
            "path": path.display().to_string(),
            "vars": vars,
            "has_path": has_path,
        }));
    }
    outln!(
        "devShell cached for {} ({} vars, PATH set: {}) at {}; takes effect in new panes whose env sets [sandbox] inject_devshell = true",
        root.display(),
        vars,
        if has_path { "yes" } else { "no" },
        path.display()
    );
    Ok(())
}

fn stderr_tail(bytes: &[u8]) -> String {
    let mut chars: Vec<_> = String::from_utf8_lossy(bytes)
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    if chars.len() > 400 {
        chars.drain(..chars.len() - 400);
    }
    chars.into_iter().collect()
}

fn resolve_kinds(containers: bool, images: bool, volumes: bool) -> PruneKinds {
    if !containers && !images && !volumes {
        PruneKinds::all()
    } else {
        PruneKinds {
            containers,
            images,
            volumes,
        }
    }
}

fn gc() -> Result<()> {
    let db = Db::open()?;
    // A FAILED worktrees query must NOT read as "no worktrees" — that would make
    // every thegn container look orphaned. Bail instead (same rule as the
    // startup sweep in run.rs).
    let rows = db
        .worktrees()
        .map_err(|e| anyhow::anyhow!("worktrees query failed, refusing to sweep: {e}"))?;
    let worktrees: Vec<String> = rows.into_iter().map(|r| r.worktree).collect();
    let report = sandbox::run_gc_detailed(&worktrees);
    if report.removed.is_empty() && report.unverified.is_empty() {
        outln!("sandbox gc: no orphan containers to remove");
        return Ok(());
    }
    let mut total = 0;
    for (backend, removed) in &report.removed {
        total += removed.len();
        outln!("  {backend}: {} — {}", removed.len(), removed.join(", "));
    }
    outln!("sandbox gc: removed {total} orphan container(s)");
    if !report.unverified.is_empty() {
        for (backend, names) in &report.unverified {
            outln!(
                "  {backend}: kept {} unverified — {}",
                names.len(),
                names.join(", ")
            );
        }
        outln!(concat!(
            "not removed: no thegn owner label for this profile ",
            "(older thegn, another profile/user, or a remote or pre-label compose service). ",
            "If one is yours and unused, remove it with your runtime's `rm -f <name>`."
        ));
    }
    Ok(())
}

fn prune_local(kinds: PruneKinds, yes: bool, dry_run: bool) -> Result<()> {
    // Plan first (list only), then confirm, then execute — two listings, so the
    // human sees exactly what a `--yes` run would remove.
    let plan = sandbox::prune_local(kinds, false);
    print_plan("local", &plan);
    if dry_run {
        outln!("dry run — nothing removed");
        return Ok(());
    }
    if plan.is_empty() {
        return Ok(());
    }
    if !confirm_or_bail(yes)? {
        outln!("aborted");
        return Ok(());
    }
    let done = sandbox::prune_local(kinds, true);
    print_removed("local", &done);
    Ok(())
}

fn confirm_or_bail(yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("refusing to prune without a TTY — pass --yes to confirm");
    }
    Ok(super::confirm("Remove the above thegn-owned resources?"))
}

fn print_plan(location: &str, plan: &PruneReport) {
    if plan.is_empty() && plan.kept_volumes.is_empty() {
        outln!("sandbox prune ({location}): nothing to remove");
        return;
    }
    outln!("sandbox prune ({location}) — would remove:");
    for c in &plan.containers {
        outln!("  container  {c}");
    }
    for i in &plan.images {
        outln!("  image      {i}");
    }
    for v in &plan.volumes {
        outln!("  volume     {v}");
    }
    if plan.bytes > 0 {
        outln!("  (~{} reclaimable)", human_bytes(plan.bytes));
    }
    for k in &plan.kept_volumes {
        outln!("  kept       {k}  (persistent role — user state, skipped)");
    }
}

fn print_removed(location: &str, done: &PruneReport) {
    outln!(
        "sandbox prune ({location}): removed {} container(s), {} image(s), {} volume(s){}",
        done.containers.len(),
        done.images.len(),
        done.volumes.len(),
        if done.bytes > 0 {
            format!(" (~{} reclaimed)", human_bytes(done.bytes))
        } else {
            String::new()
        },
    );
}

// --- host-side prune --------------------------------------------------------

fn prune_host(cfg: &Config, name: &str, kinds: PruneKinds, yes: bool, dry_run: bool) -> Result<()> {
    let binding = cfg.host_binding(name).ok_or_else(|| {
        anyhow::anyhow!("no usable [host.{name}] in the global config (see `thegn config path`)")
    })?;
    let runner = thegn_svc::host::oci_runner_for(&binding.reach)
        .map_err(|e| anyhow::anyhow!("cannot reach host {name}: {e}"))?;
    let Some(backend) = detect_host_backend(&runner)? else {
        anyhow::bail!("no podman/docker runtime found on host {name}");
    };

    // Plan from ownership-filtered listings run on the host.
    let plan = host_plan(&runner, backend, kinds)?;
    print_plan(name, &plan);
    if dry_run {
        outln!("dry run — nothing removed on {name}");
        return Ok(());
    }
    if plan.is_empty() {
        return Ok(());
    }
    if !confirm_or_bail(yes)? {
        outln!("aborted");
        return Ok(());
    }
    let (done, failed) = host_execute(backend, &plan, |cmd| runner.host_exec(cmd, HOST_TIMEOUT));
    print_removed(name, &done);
    if !failed.is_empty() {
        for failure in &failed {
            eprintln!("  failed     {}", terminal_safe_diagnostic(failure));
        }
        anyhow::bail!(
            "sandbox prune ({name}): {} resource(s) could not be removed",
            failed.len()
        );
    }
    Ok(())
}

/// Which container runtime the host has, as a [`Backend`] whose `sandbox_manage`
/// argv dialect matches. Podman preferred (the provisioning default).
fn detect_host_backend(runner: &thegn_svc::host::OciRunner) -> Result<Option<Backend>> {
    let (_ok, out, _err) = runner
        .host_exec(
            "command -v podman >/dev/null 2>&1 && echo podman || \
             (command -v docker >/dev/null 2>&1 && echo docker || echo none)",
            HOST_TIMEOUT,
        )
        .map_err(|e| anyhow::anyhow!("host runtime probe failed: {e}"))?;
    Ok(match out.trim() {
        "podman" => Some(Backend::Podman),
        "docker" => Some(Backend::Docker),
        _ => None,
    })
}

/// The host `bin` for `backend` (no `sudo` wrap over the control channel).
fn host_bin(backend: Backend) -> &'static str {
    if backend == Backend::Docker {
        "docker"
    } else {
        "podman"
    }
}

/// Run a management argv on the host, returning stdout (or `None` on failure).
fn host_run(
    runner: &thegn_svc::host::OciRunner,
    backend: Backend,
    argv: &[String],
) -> Option<String> {
    let cmd = std::iter::once(host_bin(backend).to_string())
        .chain(argv.iter().map(|a| sh_quote(a)))
        .collect::<Vec<_>>()
        .join(" ");
    runner
        .host_exec(&cmd, HOST_TIMEOUT)
        .ok()
        .and_then(|(ok, out, _err)| ok.then_some(out))
}

/// Build the host prune plan (list only) via ownership-filtered listings. Only
/// owned resources are ever parsed (label filter for volumes, managed-repo tag
/// for images, `thegn-` name prefix for containers), so the plan can name
/// nothing foreign.
fn host_plan(
    runner: &thegn_svc::host::OciRunner,
    backend: Backend,
    kinds: PruneKinds,
) -> Result<PruneReport> {
    let mut rep = PruneReport::default();
    if kinds.containers
        && let Some(argv) = manage::mgmt_list_argv(backend)
        && let Some(out) = host_run(runner, backend, &argv)
    {
        let rows = if backend == Backend::Docker {
            thegn_core::sandbox::parse_docker_ps(&out)
        } else {
            thegn_core::sandbox::parse_podman_ps(&out)
        };
        for c in rows
            .iter()
            .filter(|c| c.ours && !manage::container_running(&c.status))
        {
            rep.containers.push(c.name.clone());
        }
    }
    if kinds.images
        && let Some(argv) = manage::mgmt_image_list_argv(backend)
        && let Some(out) = host_run(runner, backend, &argv)
    {
        for img in manage::parse_owned_images(&out) {
            rep.bytes += img.size_bytes.unwrap_or(0);
            rep.images.push(img.reference);
        }
    }
    if kinds.volumes
        && let Some(argv) = manage::mgmt_volume_list_argv(backend)
        && let Some(out) = host_run(runner, backend, &argv)
    {
        for vol in manage::parse_owned_volumes(&out) {
            if vol.is_persistent() {
                rep.kept_volumes.push(vol.name().to_string());
            } else {
                rep.bytes += vol.size_bytes.unwrap_or(0);
                rep.volumes.push(vol.name().to_string());
            }
        }
    }
    Ok(rep)
}

/// Execute the host prune plan (rm each planned resource over the control
/// channel). Every name came from an ownership-filtered listing, so nothing
/// foreign can be targeted. A resource counts as removed only when the remote
/// command ran AND exited zero; the rest come back as `failed` descriptions.
/// Reclaimed bytes are reported only when every planned resource went, since
/// the plan's total cannot be split per resource.
fn host_execute(
    backend: Backend,
    plan: &PruneReport,
    mut exec: impl FnMut(&str) -> Result<(bool, String, String), String>,
) -> (PruneReport, Vec<String>) {
    let bin = host_bin(backend);
    let mut done = PruneReport {
        kept_volumes: plan.kept_volumes.clone(),
        ..Default::default()
    };
    let mut failed = Vec::new();
    let mut remove = |kind: &str, name: &str, cmd: String| -> bool {
        match exec(&cmd) {
            Ok((true, _, _)) => true,
            Ok((false, _, err)) => {
                let err = err.trim();
                failed.push(if err.is_empty() {
                    format!("{kind} {name}: removal command failed")
                } else {
                    format!("{kind} {name}: {err}")
                });
                false
            }
            Err(error) => {
                failed.push(format!("{kind} {name}: {error}"));
                false
            }
        }
    };
    for c in &plan.containers {
        if remove("container", c, format!("{bin} rm {}", sh_quote(c))) {
            done.containers.push(c.clone());
        }
    }
    for i in &plan.images {
        if remove("image", i, format!("{bin} image rm {}", sh_quote(i))) {
            done.images.push(i.clone());
        }
    }
    for v in &plan.volumes {
        if remove("volume", v, format!("{bin} volume rm {}", sh_quote(v))) {
            done.volumes.push(v.clone());
        }
    }
    if failed.is_empty() {
        done.bytes = plan.bytes;
    }
    (done, failed)
}

/// Keep remote failure text on one bounded, terminal-safe stderr line.
fn terminal_safe_diagnostic(message: &str) -> String {
    const MAX_CHARS: usize = 512;
    let mut safe = String::new();
    let mut chars = message.chars();
    for ch in chars.by_ref().take(MAX_CHARS) {
        safe.push(if ch.is_control() { ' ' } else { ch });
    }
    if chars.next().is_some() {
        safe.push('…');
    }
    safe
}

/// Single-quote a shell argument (for the `sh -lc` host exec). Container names,
/// image references and the `{{json .}}` format string all pass through intact.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn clap_parses_warm_devshell_json() {
        let cli =
            crate::Cli::try_parse_from(["thegn", "sandbox", "warm-devshell", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(crate::Command::Sandbox {
                action: Action::WarmDevshell { json: true }
            })
        ));
    }

    #[test]
    fn warm_devshell_refuses_directory_without_flake_before_spawning() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let error = warm_devshell_at(dir.path(), false).unwrap_err();
        assert!(error.to_string().contains("no flake.nix here"), "{error:#}");
    }

    #[test]
    fn host_prune_counts_only_commands_that_exit_zero() {
        let plan = PruneReport {
            containers: vec!["thegn-gone".into()],
            images: vec!["localhost/thegn-managed:busy".into()],
            volumes: vec!["thegn-cache".into()],
            kept_volumes: vec!["thegn-home".into()],
            bytes: 4096,
        };
        let mut seen = Vec::new();
        let (done, failed) = host_execute(Backend::Podman, &plan, |cmd| {
            seen.push(cmd.to_string());
            if cmd.contains("image rm") {
                // The transport worked but podman refused: image in use.
                Ok((
                    false,
                    String::new(),
                    "image is in use by a container\n".into(),
                ))
            } else if cmd.contains("volume rm") {
                Err("control channel closed".into())
            } else {
                Ok((true, String::new(), String::new()))
            }
        });
        assert_eq!(seen.len(), 3);
        assert_eq!(done.containers, ["thegn-gone"]);
        assert!(done.images.is_empty(), "{:?}", done.images);
        assert!(done.volumes.is_empty(), "{:?}", done.volumes);
        assert_eq!(done.kept_volumes, ["thegn-home"]);
        assert_eq!(
            done.bytes, 0,
            "partial prune must not claim the plan's bytes"
        );
        assert_eq!(
            failed,
            [
                "image localhost/thegn-managed:busy: image is in use by a container",
                "volume thegn-cache: control channel closed",
            ]
        );
    }

    #[test]
    fn host_prune_failed_removal_diagnostic_is_bounded_and_terminal_safe() {
        let plan = PruneReport {
            images: vec!["localhost/thegn-managed:bad".into()],
            ..Default::default()
        };
        let (_, failed) = host_execute(Backend::Podman, &plan, |_| {
            Ok((
                false,
                String::new(),
                "image failed\u{1b}[31m\nremoved 999 containers\u{1b}[0m".into(),
            ))
        });
        let shown = format!("  failed     {}", terminal_safe_diagnostic(&failed[0]));
        assert!(!shown.contains('\u{1b}'), "{shown:?}");
        assert!(!shown.contains('\n'), "{shown:?}");
        assert!(shown.contains("removed 999 containers"), "{shown:?}");
        assert!(terminal_safe_diagnostic(&"x".repeat(600)).chars().count() <= 513);
    }

    #[test]
    fn host_prune_does_not_force_remove_a_container_that_started() {
        let plan = PruneReport {
            containers: vec!["thegn-wt".into()],
            ..Default::default()
        };
        let (done, failed) = host_execute(Backend::Podman, &plan, |cmd| {
            assert_eq!(cmd, "podman rm 'thegn-wt'");
            Ok((false, String::new(), "container is running".into()))
        });
        assert!(done.containers.is_empty());
        assert_eq!(failed, ["container thegn-wt: container is running"]);
    }

    #[test]
    fn host_prune_reports_plan_bytes_when_everything_went() {
        let plan = PruneReport {
            images: vec!["localhost/thegn-managed:old".into()],
            bytes: 4096,
            ..Default::default()
        };
        let (done, failed) = host_execute(Backend::Docker, &plan, |cmd| {
            assert!(cmd.starts_with("docker image rm "), "{cmd}");
            Ok((true, String::new(), String::new()))
        });
        assert!(failed.is_empty());
        assert_eq!(done.images, ["localhost/thegn-managed:old"]);
        assert_eq!(done.bytes, 4096);
    }
}
