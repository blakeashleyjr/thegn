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
    if report.removed.is_empty() && report.failed.is_empty() && report.unverified.is_empty() {
        outln!("sandbox gc: no orphan containers to remove");
        return Ok(());
    }
    let mut total = 0;
    for (backend, removed) in &report.removed {
        total += removed.len();
        outln!("  {backend}: {} — {}", removed.len(), removed.join(", "));
    }
    outln!("sandbox gc: removed {total} orphan container(s)");
    if !report.failed.is_empty() {
        for (backend, names) in &report.failed {
            outln!(
                "  {backend}: failed to remove {} — {}",
                names.len(),
                names.join(", ")
            );
        }
    }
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
    if !report.failed.is_empty() {
        anyhow::bail!(
            "sandbox gc could not remove {} orphan container(s)",
            report
                .failed
                .iter()
                .map(|(_, names)| names.len())
                .sum::<usize>()
        );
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
    fail_on_prune_failures("local", &done)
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

/// Name every resource the runtime refused to remove and fail the command, so a
/// partial prune never exits 0.
fn fail_on_prune_failures(location: &str, done: &PruneReport) -> Result<()> {
    if done.failed.is_empty() {
        return Ok(());
    }
    for f in &done.failed {
        outln!("  failed     {f}");
    }
    anyhow::bail!(
        "sandbox prune ({location}): {} resource(s) could not be removed",
        done.failed.len()
    )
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
    let runner = thegn_svc::host::oci_runner_for(&binding.reach).map_err(|_| {
        crate::public_refusal(format!(
            "cannot reach host {name}: host transport setup failed; check the host connection and retry"
        ))
    })?;
    let Some(backend) = detect_host_backend(&runner).map_err(|_| {
        crate::public_refusal(format!(
            "host runtime probe failed for {name}: host transport failed; check the host connection and retry"
        ))
    })? else {
        return Err(crate::public_refusal(format!(
            "no podman/docker runtime found on host {name}"
        )));
    };

    // Plan from ownership-filtered listings run on the host.
    let exec = |cmd: &str| runner.host_exec(cmd, HOST_TIMEOUT);
    let plan = host_plan(&exec, backend, kinds)?;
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
    let done = host_execute(&exec, backend, &plan);
    print_removed(name, &done);
    fail_on_prune_failures(name, &done)
}

/// Which container runtime the host has, as a [`Backend`] whose `sandbox_manage`
/// argv dialect matches. Podman preferred (the provisioning default).
fn detect_host_backend(runner: &thegn_svc::host::OciRunner) -> Result<Option<Backend>> {
    let (ok, out, _err) = runner
        .host_exec(
            "command -v podman >/dev/null 2>&1 && echo podman || \
             (command -v docker >/dev/null 2>&1 && echo docker || echo none)",
            HOST_TIMEOUT,
        )
        .map_err(|_| host_runtime_probe_failure())?;
    if !ok {
        return Err(host_runtime_probe_failure());
    }
    Ok(match out.trim() {
        "podman" => Some(Backend::Podman),
        "docker" => Some(Backend::Docker),
        _ => None,
    })
}

fn host_runtime_probe_failure() -> anyhow::Error {
    crate::public_refusal(
        "host runtime probe failed: host transport or runtime lookup was unsuccessful",
    )
}

/// The host `bin` for `backend` (no `sudo` wrap over the control channel).
fn host_bin(backend: Backend) -> &'static str {
    if backend == Backend::Docker {
        "docker"
    } else {
        "podman"
    }
}

/// One command over the host control channel: `Ok((exit_ok, stdout, stderr))`,
/// or `Err` when the transport itself failed (`OciRunner::host_exec`'s shape).
type HostExecResult = std::result::Result<(bool, String, String), String>;

/// Run a management argv on the host, returning stdout. Failures carry a safe
/// diagnostic and the requested listing kind, never raw remote output.
fn host_run(
    exec: &dyn Fn(&str) -> HostExecResult,
    backend: Backend,
    kind: &str,
    argv: &[String],
) -> Result<String> {
    let cmd = std::iter::once(host_bin(backend).to_string())
        .chain(argv.iter().map(|a| sh_quote(a)))
        .collect::<Vec<_>>()
        .join(" ");
    match exec(&cmd) {
        Ok((true, out, _err)) => Ok(out),
        Ok((false, _out, _err)) => Err(crate::public_refusal(format!(
            "host {kind} listing failed: command exited unsuccessfully on the host"
        ))),
        Err(_e) => Err(crate::public_refusal(format!(
            "host {kind} listing failed: host transport failed; check the host connection and retry"
        ))),
    }
}

/// Build the host prune plan (list only) via ownership-filtered listings. Only
/// owned resources are ever parsed (label filter for volumes, managed-repo tag
/// for images, `thegn-` name prefix for containers), so the plan can name
/// nothing foreign. A failed listing for a requested kind is an error — an
/// unreachable host or broken runtime must not read as "nothing to remove".
fn host_plan(
    exec: &dyn Fn(&str) -> HostExecResult,
    backend: Backend,
    kinds: PruneKinds,
) -> Result<PruneReport> {
    let mut rep = PruneReport::default();
    if kinds.containers
        && let Some(argv) = manage::mgmt_list_argv(backend)
    {
        let out = host_run(exec, backend, "containers", &argv)?;
        let rows = if backend == Backend::Docker {
            thegn_core::sandbox::parse_docker_ps(&out)
        } else {
            thegn_core::sandbox::parse_podman_ps(&out)
        };
        for c in rows.iter().filter(|c| {
            c.ours
                && !manage::container_running(&c.status)
                && manage::container_health(&c.status) != manage::Health::Paused
        }) {
            rep.containers.push(c.name.clone());
        }
    }
    if kinds.images
        && let Some(argv) = manage::mgmt_image_list_argv(backend)
    {
        let out = host_run(exec, backend, "images", &argv)?;
        for img in manage::parse_owned_images(&out) {
            rep.bytes = rep.bytes.saturating_add(img.size_bytes.unwrap_or(0));
            rep.images.push(img.reference);
        }
    }
    if kinds.volumes
        && let Some(argv) = manage::mgmt_volume_list_argv(backend)
    {
        let out = host_run(exec, backend, "volumes", &argv)?;
        for vol in manage::parse_owned_volumes(&out) {
            if vol.is_persistent() {
                rep.kept_volumes.push(vol.name().to_string());
            } else {
                rep.bytes = rep.bytes.saturating_add(vol.size_bytes.unwrap_or(0));
                rep.volumes.push(vol.name().to_string());
            }
        }
    }
    Ok(rep)
}

/// Execute the host prune plan (rm each planned resource over the control
/// channel). Every name came from an ownership-filtered listing, so nothing
/// foreign can be targeted. A resource counts as removed only when its `rm`
/// ran and exited zero; anything else lands in `failed`. `bytes` keeps the
/// plan's estimate only when every removal succeeded (per-resource sizes are
/// not carried in the plan), else it is zero rather than overstated.
fn host_execute(
    exec: &dyn Fn(&str) -> HostExecResult,
    backend: Backend,
    plan: &PruneReport,
) -> PruneReport {
    let bin = host_bin(backend);
    let mut done = PruneReport {
        kept_volumes: plan.kept_volumes.clone(),
        ..Default::default()
    };
    let removed = |cmd: String| matches!(exec(&cmd), Ok((true, _, _)));
    for c in &plan.containers {
        // No `-f`: the plan only holds stopped containers, and a container
        // that started after the listing must be refused, not killed.
        if removed(format!("{bin} rm {}", sh_quote(c))) {
            done.containers.push(c.clone());
        } else {
            done.failed.push(format!("container {c}"));
        }
    }
    for i in &plan.images {
        if removed(format!("{bin} image rm {}", sh_quote(i))) {
            done.images.push(i.clone());
        } else {
            done.failed.push(format!("image {i}"));
        }
    }
    for v in &plan.volumes {
        if removed(format!("{bin} volume rm {}", sh_quote(v))) {
            done.volumes.push(v.clone());
        } else {
            done.failed.push(format!("volume {v}"));
        }
    }
    if done.failed.is_empty() {
        done.bytes = plan.bytes;
    }
    done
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

    fn podman_listing(cmd: &str) -> HostExecResult {
        if cmd.starts_with("podman 'ps'") {
            Ok((
                true,
                r#"[{"Names":["thegn-wt-gone"],"Status":"Exited (0)"}]"#.into(),
                String::new(),
            ))
        } else if cmd.starts_with("podman 'images'") {
            Ok((
                true,
                r#"[{"Id":"aaa","Names":["localhost/thegn/base:one"],"Size":100}]"#.into(),
                String::new(),
            ))
        } else {
            Ok((true, "[]".into(), String::new()))
        }
    }

    #[test]
    fn host_plan_fails_when_a_requested_listing_fails() {
        // Non-zero listing exit identifies its kind without exposing raw host output.
        let broken = |cmd: &str| -> HostExecResult {
            if cmd.starts_with("podman 'images'") {
                Ok((false, String::new(), "Error: database is locked".into()))
            } else {
                podman_listing(cmd)
            }
        };
        let err = host_plan(&broken, Backend::Podman, PruneKinds::all()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("host images listing failed"), "{msg}");
        assert!(!msg.contains("database is locked"), "{msg}");
        let rendered = crate::user_error_message(&err);
        assert!(
            rendered.contains("host images listing failed"),
            "{rendered}"
        );
        assert!(!rendered.contains("database is locked"), "{rendered}");

        // Transport failure is an error too.
        let unreachable = |_cmd: &str| -> HostExecResult { Err("ssh: connect refused".into()) };
        let err = host_plan(&unreachable, Backend::Podman, PruneKinds::all()).unwrap_err();
        assert!(
            format!("{err:#}").contains("host transport failed"),
            "{err:#}"
        );
        let rendered = crate::user_error_message(&err);
        assert!(rendered.contains("host transport failed"), "{rendered}");
    }

    #[test]
    fn runtime_probe_failure_is_rendered_safely() {
        let error = host_runtime_probe_failure();
        let rendered = crate::user_error_message(&error);
        assert!(rendered.contains("runtime probe failed"), "{rendered}");
        assert!(!rendered.contains("ssh:"), "{rendered}");
    }

    #[test]
    fn host_plan_ignores_listings_for_unrequested_kinds() {
        let images_broken = |cmd: &str| -> HostExecResult {
            if cmd.starts_with("podman 'images'") {
                Ok((false, String::new(), "boom".into()))
            } else {
                podman_listing(cmd)
            }
        };
        let kinds = PruneKinds {
            containers: true,
            images: false,
            volumes: true,
        };
        let plan = host_plan(&images_broken, Backend::Podman, kinds).unwrap();
        assert_eq!(plan.containers, vec!["thegn-wt-gone"]);
    }

    #[test]
    fn host_execute_reports_only_zero_exit_removals() {
        let plan = host_plan(&podman_listing, Backend::Podman, PruneKinds::all()).unwrap();
        assert_eq!(plan.images.len(), 1);
        // The image rm exits non-zero (image in use); the container rm succeeds.
        let exec = |cmd: &str| -> HostExecResult {
            Ok((!cmd.contains("image rm"), String::new(), String::new()))
        };
        let done = host_execute(&exec, Backend::Podman, &plan);
        assert_eq!(done.containers, vec!["thegn-wt-gone"]);
        assert!(done.images.is_empty());
        assert_eq!(done.failed, vec!["image localhost/thegn/base:one"]);
        assert_eq!(
            done.bytes, 0,
            "a partial prune never claims the plan's bytes"
        );
        assert!(fail_on_prune_failures("build-host-1", &done).is_err());
    }

    #[test]
    fn host_prune_skips_paused_and_removes_stopped_container_and_each_owned_tag() {
        use std::cell::RefCell;

        let docker_listing = |cmd: &str| -> HostExecResult {
            if cmd.starts_with("docker 'ps'") {
                Ok((
                    true,
                    concat!(
                        "{\"Names\":\"thegn-stopped\",\"Status\":\"Exited (0)\"}\n",
                        "{\"Names\":\"thegn-paused\",\"Status\":\"Up 2 hours (Paused)\"}"
                    )
                    .into(),
                    String::new(),
                ))
            } else if cmd.starts_with("docker 'images'") {
                Ok((
                    true,
                    concat!(
                        "{\"ID\":\"shared\",\"Repository\":\"localhost/thegn/base\",\"Tag\":\"a\",\"Size\":\"120MB\"}\n",
                        "{\"ID\":\"shared\",\"Repository\":\"localhost/thegn/base\",\"Tag\":\"b\",\"Size\":\"120MB\"}\n",
                        "{\"ID\":\"shared\",\"Repository\":\"foreign/base\",\"Tag\":\"stable\",\"Size\":\"120MB\"}"
                    )
                    .into(),
                    String::new(),
                ))
            } else {
                Ok((true, "[]".into(), String::new()))
            }
        };
        let plan = host_plan(
            &docker_listing,
            Backend::Docker,
            PruneKinds {
                containers: true,
                images: true,
                volumes: false,
            },
        )
        .unwrap();
        assert_eq!(plan.containers, vec!["thegn-stopped"]);
        assert_eq!(
            plan.images,
            vec!["localhost/thegn/base:a", "localhost/thegn/base:b"]
        );
        assert_eq!(plan.bytes, 120_000_000);

        let removals = RefCell::new(Vec::<String>::new());
        let execute = |cmd: &str| -> HostExecResult {
            removals.borrow_mut().push(cmd.to_string());
            Ok((true, String::new(), String::new()))
        };
        let done = host_execute(&execute, Backend::Docker, &plan);
        assert_eq!(done.containers, vec!["thegn-stopped"]);
        assert_eq!(done.images, plan.images);
        assert_eq!(done.bytes, 120_000_000);
        assert_eq!(
            removals.into_inner(),
            vec![
                String::from("docker rm 'thegn-stopped'"),
                String::from("docker image rm 'localhost/thegn/base:a'"),
                String::from("docker image rm 'localhost/thegn/base:b'"),
            ]
        );
    }

    #[test]
    fn host_prune_does_not_force_remove_a_container_that_started() {
        let plan = PruneReport {
            containers: vec!["thegn-wt".into()],
            ..Default::default()
        };
        let execute = |cmd: &str| -> HostExecResult {
            assert_eq!(cmd, "podman rm 'thegn-wt'");
            Ok((false, String::new(), "container is running".into()))
        };
        let done = host_execute(&execute, Backend::Podman, &plan);
        assert!(done.containers.is_empty());
        assert_eq!(done.failed, vec!["container thegn-wt"]);
    }

    #[test]
    fn host_prune_never_forces_a_started_container() {
        let plan = PruneReport {
            containers: vec!["thegn-wt".into()],
            ..Default::default()
        };
        let execute = |cmd: &str| -> HostExecResult {
            assert_eq!(cmd, "podman rm 'thegn-wt'");
            Ok((false, String::new(), "container is running".into()))
        };
        let done = host_execute(&execute, Backend::Podman, &plan);
        assert!(done.containers.is_empty());
        assert_eq!(done.failed, vec!["container thegn-wt".to_string()]);
    }

    #[test]
    fn host_plan_saturates_absurd_resource_sizes() {
        let listing = |cmd: &str| -> HostExecResult {
            if cmd.starts_with("podman 'images'") {
                Ok((
                    true,
                    concat!(
                        r#"[{"Names":["localhost/thegn/base:a"],"Size":18446744073709551615},"#,
                        r#"{"Names":["localhost/thegn/base:b"],"Size":1}]"#
                    )
                    .into(),
                    String::new(),
                ))
            } else if cmd.starts_with("podman 'volume'") {
                Ok((
                    true,
                    concat!(
                        r#"[{"Name":"vol-a","Size":18446744073709551615},"#,
                        r#"{"Name":"vol-b","Size":1}]"#
                    )
                    .into(),
                    String::new(),
                ))
            } else {
                Ok((true, "[]".into(), String::new()))
            }
        };
        let images = host_plan(
            &listing,
            Backend::Podman,
            PruneKinds {
                containers: false,
                images: true,
                volumes: false,
            },
        )
        .unwrap();
        assert_eq!(images.bytes, u64::MAX);
        assert_eq!(
            images.images,
            vec!["localhost/thegn/base:a", "localhost/thegn/base:b"]
        );

        let volumes = host_plan(
            &listing,
            Backend::Podman,
            PruneKinds {
                containers: false,
                images: false,
                volumes: true,
            },
        )
        .unwrap();
        assert_eq!(volumes.bytes, u64::MAX);
        assert_eq!(volumes.volumes, vec!["vol-a", "vol-b"]);
    }

    #[test]
    fn warm_devshell_refuses_directory_without_flake_before_spawning() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let error = warm_devshell_at(dir.path(), false).unwrap_err();
        assert!(error.to_string().contains("no flake.nix here"), "{error:#}");
    }
}
