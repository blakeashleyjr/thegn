//! The runtime **launch menu** and **preset application**.
//!
//! Selecting a launch-menu row (a preset, an agent, a tool, or `shell`) — or a
//! `launch_preset` intent arriving from `open --preset` — launches into the
//! active worktree. Because resolving a launch spec opens the DB and settles the
//! worktree's sandbox (slow for a provider/remote env), and a preset resolves
//! *several* of them, the resolution runs **off the event loop**: a
//! `spawn_blocking` task composes the specs, sends a [`LaunchApply`] over a
//! channel, and pulses the `TerminalWaker`; the loop drain then spawns the panes
//! (fast — openpty + exec). This is the same off-loop shape the drawer/materialize
//! cold-spawn uses, so a slow sandbox resolve never freezes the UI.
//!
//! Each command resolves through the same launch-spec pipeline as the wizard's
//! picker (`agent::launch_spec_full`): agent/tool names resolve to their
//! configured command + provider/sandbox semantics; anything else runs raw via
//! the sandbox-wrapped login shell. A preset's `env`/`cwd` overlay is applied
//! last. A preset's panes deliberately do **not** claim the worktree's
//! remembered agent (`suppress_agent_record`) — a preset only launches panes.
//! Resolve warnings and pane spawn failures reach the status line, a toast and
//! the inbox through `launch_notice` while the TUI runs. A split preset's failed
//! panes do too, and a launch that spawns nothing adds no tab.

use termwiz::terminal::TerminalWaker;

use crate::agent::{LaunchExtras, LaunchSpec, launch_spec_full};
use crate::center::CenterTree;
use crate::compositor::Rect;
use crate::panes::Panes;
use crate::session::Session;
use thegn_core::config::{Config, Preset, PresetCommand, PresetMode};
use thegn_core::config_presets::{preset_pane_cwd, resolve_env};

/// A resolved launch, delivered from the off-loop resolver to the loop drain.
pub(crate) struct LaunchApply {
    /// Opaque ID allocated for the agent/preset launch gesture.
    pub request_id: crate::perf_timing::PaneRequestId,
    /// Worktree group to launch into (routing key: the group's unique name).
    pub group: String,
    /// The worktree path the launch targets (the notification key).
    pub worktree: String,
    /// Human label for the status line ("dev" / "claude").
    pub label: String,
    /// One new tab holding an even split of every spec (`true`), or one new tab
    /// per spec (`false`).
    pub split: bool,
    /// Pre-composed launch specs (sandbox-wrapped; env/cwd assembled off-loop).
    pub specs: Vec<LaunchSpec>,
    /// Fallback/degradation warnings surfaced during resolution.
    pub warnings: Vec<String>,
    /// A pane to add to an existing tab after asynchronous shell resolution.
    pub split_target: Option<SplitTarget>,
    /// Native provider shell resolved alongside a split target, when available.
    pub split_native_shell: Option<crate::agent::NativeShell>,
}

/// Stable target captured when a split shell launch is requested. The pane id
/// guards against applying a delayed result to a tab that has since changed.
#[derive(Clone)]
pub(crate) struct SplitTarget {
    pub group: String,
    pub tab: usize,
    pub focused_pane: u32,
    pub dir: crate::center::Dir,
    pub cwd: Option<std::path::PathBuf>,
    pub worktree: Option<std::path::PathBuf>,
}

pub(crate) type LaunchTx = tokio::sync::mpsc::UnboundedSender<LaunchApply>;

/// What the launch menu / an intent asked to launch into the active worktree.
pub(crate) enum LaunchRequest {
    /// A single picker choice (an agent/tool name or `shell`) → one new tab.
    /// Records the remembered agent exactly like the wizard picker.
    Choice(String),
    /// A named preset → its `mode` decides split vs one-tab-per-command. Never
    /// records a remembered agent.
    Preset(Preset),
    /// Resolve a non-recording shell pane for a split in an existing tab.
    SplitShell(SplitTarget),
}

/// Whether a preset's `mode` opens an even split (one tab) rather than one tab
/// per command.
pub(crate) fn split_for_mode(mode: PresetMode) -> bool {
    matches!(mode, PresetMode::Split)
}

/// Resolve a launch request off the event loop and deliver it to the loop.
///
/// `cfg`/`group`/`worktree` are owned clones so the task is `'static`. On
/// completion it sends one [`LaunchApply`] and wakes the loop; a resolve error
/// (e.g. a sandbox halt) is surfaced as a warning-only apply with no specs.
pub(crate) fn spawn_resolve(
    tx: LaunchTx,
    waker: TerminalWaker,
    cfg: Config,
    group: String,
    worktree: String,
    req: LaunchRequest,
) {
    let request_id = crate::perf_timing::PaneRequestId::next();
    crate::perf_timing::pane_request_phase(request_id, "gesture_agent_launch", None);
    resolve_off_loop(
        tx,
        move || {
            crate::perf_timing::pane_request_phase(request_id, "spec_worker_start", None);
            // Only the compositor's own gestures are redirected: the daemon
            // calls `resolve` directly to resolve what it was asked to open.
            let apply = if crate::cmd::session::selected_control_addr().is_some() {
                server_launch(&cfg, group, &worktree, req, request_id)
            } else {
                resolve(&cfg, group, &worktree, req, request_id)
            };
            crate::perf_timing::pane_request_phase(request_id, "spec_worker_complete", None);
            apply
        },
        move || {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        },
    );
}

fn resolve_off_loop(
    tx: LaunchTx,
    resolve: impl FnOnce() -> LaunchApply + Send + 'static,
    wake: impl FnOnce() + Send + 'static,
) {
    tokio::task::spawn_blocking(move || {
        if tx.send(resolve()).is_ok() {
            wake();
        }
    });
}

/// The launch a selected remote server resolves for `req`: the catalog id and
/// the server's worktree, nothing resolved here. One launch is one pane, so a
/// preset with several commands is refused (its panes are laid out here, but
/// only the server may resolve them).
pub(crate) fn server_launch(
    cfg: &Config,
    group: String,
    worktree: &str,
    req: LaunchRequest,
    request_id: crate::perf_timing::PaneRequestId,
) -> LaunchApply {
    let mut warnings = Vec::new();
    let (label, id, split_target) = match req {
        LaunchRequest::Choice(choice) => {
            let id = server_choice_id(cfg, &choice);
            (choice, Some(id), None)
        }
        LaunchRequest::Preset(preset) => {
            let id = if preset.resolved_commands(&cfg.agents, &cfg.tools).len() > 1 {
                warnings.push(format!(
                    "{}: a preset with several panes cannot open on a remote server yet",
                    preset.name
                ));
                None
            } else {
                Some(format!("preset:{}", preset.name.trim()))
            };
            (preset.name, id, None)
        }
        LaunchRequest::SplitShell(target) => (
            "shell split".to_string(),
            Some("shell".to_string()),
            Some(target),
        ),
    };
    LaunchApply {
        request_id,
        group,
        worktree: worktree.to_string(),
        label,
        split: false,
        specs: id
            .iter()
            .map(|id| LaunchSpec::for_server(id, worktree))
            .collect(),
        warnings,
        split_target,
        split_native_shell: None,
    }
}

/// The launch-catalog id of a picker choice. An agent shadows a tool of the
/// same name, as it does in the catalog; an unknown name is the server's to
/// refuse.
fn server_choice_id(cfg: &Config, choice: &str) -> String {
    let name = choice.trim();
    let named = |entries: &[thegn_core::config::NamedCommand]| {
        entries.iter().any(|entry| entry.name.trim() == name)
    };
    if name == "shell" {
        name.to_string()
    } else if named(&cfg.tools) && !named(&cfg.agents) {
        format!("tool:{name}")
    } else {
        format!("agent:{name}")
    }
}

/// The pure-ish off-loop body: compose the launch specs for `req`.
pub(crate) fn resolve(
    cfg: &Config,
    group: String,
    worktree: &str,
    req: LaunchRequest,
    request_id: crate::perf_timing::PaneRequestId,
) -> LaunchApply {
    match req {
        LaunchRequest::Choice(choice) => {
            let mut specs = Vec::new();
            let mut warnings = Vec::new();
            match compose_choice(cfg, worktree, &choice) {
                Ok(spec) => {
                    warnings.extend(spec.warnings.iter().cloned());
                    specs.push(spec);
                }
                Err(e) => warnings.push(format!("{choice}: {e}")),
            }
            LaunchApply {
                request_id,
                group,
                worktree: worktree.to_string(),
                label: choice,
                split: false,
                specs,
                warnings,
                split_target: None,
                split_native_shell: None,
            }
        }
        LaunchRequest::Preset(preset) => {
            let split = split_for_mode(preset.mode);
            let cmds = preset.resolved_commands(&cfg.agents, &cfg.tools);
            let mut specs = Vec::new();
            let mut warnings = Vec::new();
            for pc in &cmds {
                match compose_preset_command(cfg, worktree, &preset, pc) {
                    Ok(spec) => {
                        warnings.extend(spec.warnings.iter().cloned());
                        specs.push(spec);
                    }
                    Err(e) => warnings.push(format!("{}: {e}", preset.name)),
                }
            }
            LaunchApply {
                request_id,
                group,
                worktree: worktree.to_string(),
                label: preset.name.clone(),
                split,
                specs,
                warnings,
                split_target: None,
                split_native_shell: None,
            }
        }
        LaunchRequest::SplitShell(target) => {
            let mut warnings = Vec::new();
            let mut specs = Vec::new();
            let native_shell = crate::agent::native_shell_exec(cfg, worktree);
            if native_shell.is_none() {
                if let Some((key, user, provider_workdir)) =
                    crate::agent::sprite_ssh_connect(cfg, worktree)
                {
                    let exe = thegn_core::util::self_exe_str();
                    specs.push(LaunchSpec {
                        argv: crate::agent::sprite_ssh_argv(
                            &exe,
                            worktree,
                            &key,
                            &user,
                            &provider_workdir,
                        ),
                        cwd: Some(std::path::PathBuf::from(worktree)),
                        env: Vec::new(),
                        secret_env_file: None,
                        backend: "host".into(),
                        warnings: Vec::new(),
                        degraded: false,
                        remote: false,
                        provider_sandbox: false,
                    });
                } else {
                    match crate::agent::launch_spec_center_with(
                        cfg,
                        worktree,
                        None,
                        "shell",
                        LaunchExtras {
                            suppress_agent_record: true,
                            ..Default::default()
                        },
                    ) {
                        Ok(spec) => {
                            warnings.extend(spec.warnings.iter().cloned());
                            specs.push(spec);
                        }
                        Err(error) => warnings.push(format!("shell: {error}")),
                    }
                }
            }
            LaunchApply {
                group,
                worktree: worktree.to_string(),
                label: "shell split".to_string(),
                split: false,
                specs,
                warnings,
                split_target: Some(target),
                split_native_shell: native_shell,
                request_id,
            }
        }
    }
}

/// Compose one launch spec for a single picker choice (records the remembered
/// agent for agent choices, exactly like the wizard picker).
fn compose_choice(cfg: &Config, worktree: &str, choice: &str) -> anyhow::Result<LaunchSpec> {
    crate::provision_bg::ensure_agents_ready(cfg, worktree, choice)?;
    let daemon_persistent = crate::handlers::startup::daemon_active(cfg);
    launch_spec_full(
        cfg,
        worktree,
        None,
        choice,
        daemon_persistent,
        LaunchExtras::default(),
    )
}

/// Compose one launch spec for a preset command: resolve an agent/tool name to
/// its full launch semantics, or run a raw command via the login shell; then
/// overlay the preset's worktree-relative `cwd` and its `env` (applied last,
/// expanded through the secret indirection). Never records a remembered agent.
fn compose_preset_command(
    cfg: &Config,
    worktree: &str,
    preset: &Preset,
    pc: &PresetCommand,
) -> anyhow::Result<LaunchSpec> {
    let daemon_persistent = crate::handlers::startup::daemon_active(cfg);
    let (choice, over): (&str, Option<String>) = match pc {
        PresetCommand::Named(n) => (n.as_str(), None),
        PresetCommand::Shell => ("shell", None),
        PresetCommand::ShellCommand(c) => ("shell", Some(c.clone())),
    };
    crate::provision_bg::ensure_agents_ready(cfg, worktree, choice)?;
    let mut spec = launch_spec_full(
        cfg,
        worktree,
        None,
        choice,
        daemon_persistent,
        LaunchExtras {
            cmd_override: over.as_deref(),
            prompt: None,
            suppress_agent_record: true,
            stage: None,
            permissions: &[],
            widen_permissions: false,
            interactive_session_identity: None,
            working_directory: None,
            env: &[],
            handoff_issue: None,
        },
    )?;
    // Preset `cwd` is worktree-relative; overlay only a local (Some) cwd — a
    // remote/provider pane cd's on its target and keeps `cwd == None`.
    if let Some(base) = spec.cwd.clone() {
        spec.cwd = Some(preset_pane_cwd(&base, preset.cwd.as_deref()));
    }
    // Preset `env` overlaid last (last wins over the pane's base env).
    spec.env.extend(resolve_env(&preset.env));
    Ok(spec)
}

/// Show resolve warnings while the TUI owns the screen: each goes to
/// `msg::warn` (stderr/tracing, unchanged) and to `post` (status line, toast
/// and inbox via `launch_notice`).
fn surface_warnings(worktree: &str, warnings: &[String], post: impl Fn(&str, &str)) {
    for warning in warnings {
        thegn_core::msg::warn(warning);
        post(worktree, warning);
    }
}

/// The name of the first preset command that resolves to a configured agent
/// (not a tool/shell/raw) — a candidate remembered agent when a template sets
/// no explicit `agent`.
///
/// Find the first agent command, including fallback commands for a named
/// layout. Callers that know a saved layout resolved must suppress this claim.
pub(crate) fn first_agent_of_preset(cfg: &Config, preset: &Preset) -> Option<String> {
    preset
        .resolved_commands(&cfg.agents, &cfg.tools)
        .into_iter()
        .find_map(|pc| match pc {
            PresetCommand::Named(n) if cfg.agents.iter().any(|a| a.name == n) => Some(n),
            _ => None,
        })
}

/// Spawn a resolved launch into its worktree group (loop-side; openpty + exec
/// only — the slow work already ran off-loop). Returns the focused pane id, or
/// `None` if the group is gone or nothing spawned. `split` ⇒ one new tab with
/// an even split of every spec; else one new tab per successfully spawned spec.
pub(crate) fn apply_launch(
    apply: LaunchApply,
    session: &mut crate::session_handle::LocalSession,
    panes: &mut Panes,
    center: Rect,
) -> Option<u32> {
    if let Some(target) = apply.split_target.clone() {
        surface_warnings(&apply.worktree, &apply.warnings, crate::launch_notice::post);
        let gi = session
            .worktrees
            .iter()
            .position(|g| g.name == target.group)?;
        let tab = session.worktrees[gi].tabs.get(target.tab)?;
        if tab.focused_pane != target.focused_pane {
            return None;
        }
        if tab.center.pane_ids().len() >= crate::handlers::worktree_attach::MAX_PANES_PER_TAB {
            crate::launch_notice::post(&apply.worktree, "Pane limit reached");
            return None;
        }
        let launched = if let Some(native) = apply.split_native_shell {
            panes.spawn_native_shell(native, None, "sh".into(), center)
        } else {
            let spec = apply.specs.into_iter().next()?;
            panes.spawn_spec(
                &spec,
                spec.cwd.as_deref().or(target.cwd.as_deref()),
                target.worktree.as_deref(),
                center,
            )
        };
        let id = launched
            .map_err(|error| {
                crate::launch_notice::post(&apply.worktree, &format!("pane launch failed: {error}"))
            })
            .ok()?;
        if crate::session_handle::SessionHandle::split_tab_if_focused(
            session,
            &target.group,
            target.tab,
            target.focused_pane,
            target.dir,
            id,
        ) {
            return Some(id);
        }
        panes.table.remove(&id);
        return None;
    }
    let previous_request_id = panes.active_request_id;
    panes.active_request_id = Some(apply.request_id);
    let (focus, replaced) = apply_launch_with(
        apply,
        session,
        &mut |spec| panes.spawn_spec(spec, spec.cwd.as_deref(), spec.cwd.as_deref(), center),
        crate::launch_notice::post,
    );
    for old in replaced {
        panes.table.remove(&old);
    }
    panes.active_request_id = previous_request_id;
    focus
}

/// `apply_launch` with the spawner and notice seam injected (tests pass fakes).
/// Returns the focused pane and placeholder pane ids the new tabs replaced.
fn apply_launch_with(
    apply: LaunchApply,
    session: &mut Session,
    spawn: &mut impl FnMut(&LaunchSpec) -> anyhow::Result<u32>,
    post: impl Fn(&str, &str) + Copy,
) -> (Option<u32>, Vec<u32>) {
    surface_warnings(&apply.worktree, &apply.warnings, post);
    let Some(gi) = session.worktrees.iter().position(|g| g.name == apply.group) else {
        return (None, Vec::new());
    };
    if apply.specs.is_empty() {
        return (None, Vec::new());
    }
    // Make the launched group the active one so the new tab is what the user
    // sees (relevant for an `open --preset` into a background workspace) —
    // but only once something actually spawned: the loop refreshes the tab
    // model only for a launch that returns a focus, so switching on a launch
    // that spawned nothing left `session.active` on a group the chrome never
    // showed.
    let worktree = apply.worktree.clone();

    if apply.split && apply.specs.len() > 1 {
        // Reuse the even-split tree builder with a spawn closure that pops the
        // pre-composed specs in order (the leaf command strings are placeholders).
        let placeholders = vec![String::new(); apply.specs.len()];
        let layout = crate::layout_spec::LayoutSpec::even_split(&placeholders);
        let mut failures = Vec::new();
        let built = {
            let mut it = apply.specs.into_iter();
            let mut spawn = |_cmd: Option<&str>| -> Option<u32> {
                let spec = it.next()?;
                match spawn(&spec) {
                    Ok(id) => Some(id),
                    Err(error) => {
                        failures.push(format!("launch failed: {error}"));
                        None
                    }
                }
            };
            layout.apply(&mut spawn)
        };
        surface_warnings(&worktree, &failures, post);
        let Some((tree, focus)) = built else {
            return (None, Vec::new());
        };
        session.active = gi;
        let ti = session.worktrees[gi].add_tab();
        let g = &mut session.worktrees[gi];
        let mut replaced = Vec::new();
        if let Some(tab) = g.tabs.get_mut(ti) {
            replaced = tab.center.pane_ids();
            tab.center = tree;
            tab.focus_pane(focus);
        }
        (Some(focus), replaced)
    } else {
        // One new tab per spec (also the single-choice / single-command path).
        let mut last = None;
        let mut replaced = Vec::new();
        for spec in apply.specs {
            match spawn(&spec) {
                Ok(id) => {
                    session.active = gi;
                    let ti = session.worktrees[gi].add_tab();
                    let g = &mut session.worktrees[gi];
                    if let Some(tab) = g.tabs.get_mut(ti) {
                        replaced.extend(tab.center.pane_ids());
                        tab.center = CenterTree::Leaf(id);
                        tab.focus_pane(id);
                    }
                    last = Some(id);
                }
                Err(error) => {
                    surface_warnings(&worktree, &[format!("launch failed: {error}")], post)
                }
            }
        }
        (last, replaced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hydrate::RefreshKind;
    use crate::session::{GroupKind, WorktreeGroup};

    type Setup = (
        crate::testenv::IsolatedState,
        std::sync::Arc<crate::notify::NotifyState>,
        tokio::sync::mpsc::UnboundedReceiver<RefreshKind>,
        Vec<Box<dyn std::any::Any>>,
    );

    fn setup() -> Setup {
        let isolated = crate::testenv::IsolatedState::new();
        let (waker, fixture) = crate::platform::sound_process::test_support::test_waker();
        let keepalive: Vec<Box<dyn std::any::Any>> = vec![Box::new(fixture)];
        let state =
            crate::notify::NotifyState::new(Config::default().notifications, String::new(), waker);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_toast_tx(tx);
        (isolated, state, rx, keepalive)
    }

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<RefreshKind>) -> Vec<RefreshKind> {
        let mut messages = Vec::new();
        for _ in 0..32 {
            match rx.try_recv() {
                Ok(message) => messages.push(message),
                Err(_) => break,
            }
        }
        messages
    }

    fn post_inline(worktree: &str, text: &str) {
        crate::launch_notice::post_with(worktree, text, |job| job());
    }

    #[test]
    fn surface_warnings_reach_the_status_line() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (_isolated, _state, mut rx, _keepalive) = setup();
        thegn_core::msg::set_tui_active(true);
        surface_warnings(
            "/wt/a",
            &["codex: refusing to launch `codex`: disk I/O error".to_string()],
            post_inline,
        );
        thegn_core::msg::set_tui_active(false);

        let messages = drain(&mut rx);
        assert!(messages.iter().any(|message| match message {
            RefreshKind::PrActionStatus(text) => text.contains("refusing to launch"),
            _ => false,
        }));
        assert!(messages.iter().any(|message| match message {
            RefreshKind::Toast { message, .. } => message.contains("disk I/O error"),
            _ => false,
        }));
    }

    #[test]
    fn surface_warnings_post_nothing_when_empty() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (_isolated, _state, mut rx, _keepalive) = setup();
        thegn_core::msg::set_tui_active(true);
        surface_warnings("/wt/a", &[], post_inline);
        thegn_core::msg::set_tui_active(false);
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn surface_warnings_keep_every_warning() {
        let posted = std::cell::RefCell::new(Vec::new());
        let warnings = vec!["first".to_string(), "second".to_string()];
        surface_warnings("/wt/a", &warnings, |worktree, text| {
            posted
                .borrow_mut()
                .push((worktree.to_string(), text.to_string()));
        });
        assert_eq!(
            posted.into_inner(),
            vec![
                ("/wt/a".to_string(), "first".to_string()),
                ("/wt/a".to_string(), "second".to_string()),
            ]
        );
    }

    /// THE-4605: a gesture made with a remote server selected names a catalog
    /// entry and the server's worktree, and carries nothing resolved here.
    #[test]
    fn a_remote_launch_names_only_a_catalog_entry_and_the_worktree() {
        let cfg = Config {
            agents: vec![named("codex"), named("both")],
            tools: vec![named("lazygit"), named("both")],
            ..Default::default()
        };
        let launch = |req| {
            server_launch(
                &cfg,
                "app".into(),
                "/srv/app/wt",
                req,
                crate::perf_timing::PaneRequestId::next(),
            )
        };
        for (choice, id) in [
            ("shell", "shell"),
            ("codex", "agent:codex"),
            ("lazygit", "tool:lazygit"),
            ("both", "agent:both"),
        ] {
            let apply = launch(LaunchRequest::Choice(choice.into()));
            assert!(apply.warnings.is_empty());
            assert_eq!(apply.specs, [LaunchSpec::for_server(id, "/srv/app/wt")]);
            assert_eq!(apply.specs[0].server_launch_id(), Some(id));
        }

        let preset = |commands: &[&str]| {
            LaunchRequest::Preset(Preset {
                name: "dev".into(),
                commands: commands.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            })
        };
        let one = launch(preset(&["codex"]));
        assert_eq!(one.specs[0].server_launch_id(), Some("preset:dev"));
        let several = launch(preset(&["codex", "just dev"]));
        assert!(several.specs.is_empty());
        assert!(several.warnings[0].contains("several panes"));
    }

    fn named(name: &str) -> thegn_core::config::NamedCommand {
        thegn_core::config::NamedCommand {
            name: name.into(),
            command: format!("/client/bin/{name}"),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: None,
            drawer_cwd: None,
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
        }
    }

    #[test]
    fn split_mode_maps_to_split_flag() {
        assert!(split_for_mode(PresetMode::Split));
        assert!(!split_for_mode(PresetMode::Tabs));
    }

    #[test]
    fn first_agent_finds_first_agent_command_only() {
        let mut cfg = Config::default();
        cfg.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "claude".into(),
            command: "claude".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        });
        cfg.tools.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "lazygit".into(),
            command: "lazygit".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        });
        // tool first, then agent → the agent is claimed, not the tool.
        let preset = Preset {
            name: "dev".into(),
            commands: vec!["lazygit".into(), "just dev".into(), "claude".into()],
            ..Default::default()
        };
        assert_eq!(first_agent_of_preset(&cfg, &preset), Some("claude".into()));
        // No agent command → None.
        let preset = Preset {
            name: "tools".into(),
            commands: vec!["lazygit".into(), "just dev".into()],
            ..Default::default()
        };
        assert_eq!(first_agent_of_preset(&cfg, &preset), None);
        // A named layout's commands remain a candidate for when the saved
        // layout is missing; the off-loop lookup decides whether to claim it.
        let preset = Preset {
            name: "ide".into(),
            layout: Some("ide".into()),
            commands: vec!["claude".into()],
            ..Default::default()
        };
        assert_eq!(first_agent_of_preset(&cfg, &preset), Some("claude".into()));
        // A blank layout is no layout: the commands decide.
        let preset = Preset {
            name: "blank".into(),
            layout: Some("  ".into()),
            commands: vec!["claude".into()],
            ..Default::default()
        };
        assert_eq!(first_agent_of_preset(&cfg, &preset), Some("claude".into()));
    }

    fn spec(argv0: &str) -> LaunchSpec {
        LaunchSpec {
            argv: vec![argv0.to_string()],
            cwd: None,
            env: Vec::new(),
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        }
    }

    fn launch_apply(split: bool, commands: &[&str]) -> LaunchApply {
        LaunchApply {
            request_id: crate::perf_timing::PaneRequestId::next(),
            group: "app/wt".into(),
            worktree: "/wt/a".into(),
            label: "test".into(),
            split,
            specs: commands.iter().map(|command| spec(command)).collect(),
            warnings: Vec::new(),
            split_target: None,
            split_native_shell: None,
        }
    }

    #[tokio::test]
    async fn a_blocked_launch_resolution_leaves_the_async_loop_responsive() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let release = std::sync::Arc::new(std::sync::Barrier::new(2));
        let worker_release = std::sync::Arc::clone(&release);
        resolve_off_loop(
            tx,
            move || {
                worker_release.wait();
                launch_apply(false, &["shell"])
            },
            || {},
        );

        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err(), "blocked resolution completed early");
        release.wait();
        let apply = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("worker result should arrive")
            .expect("worker channel should stay open");
        assert_eq!(apply.specs.len(), 1);
    }

    fn session() -> Session {
        Session {
            id: "test".into(),
            worktrees: vec![WorktreeGroup::new("app/wt", GroupKind::Branch, "/wt/a")],
            active: 0,
        }
    }

    fn fake_spawn(next_id: &mut u32) -> impl FnMut(&LaunchSpec) -> anyhow::Result<u32> + '_ {
        move |launch| {
            let argv0 = launch.argv.first().map(String::as_str).unwrap_or("");
            if argv0 == "bad" {
                Err(anyhow::anyhow!("no such program: {argv0}"))
            } else {
                let id = *next_id;
                *next_id += 1;
                Ok(id)
            }
        }
    }

    #[test]
    fn split_reports_each_failed_spawn_and_keeps_the_rest() {
        let mut session = session();
        let posted = std::cell::RefCell::new(Vec::new());
        let mut next_id = 100;
        let (focus, replaced) = apply_launch_with(
            launch_apply(true, &["ok", "bad", "ok"]),
            &mut session,
            &mut fake_spawn(&mut next_id),
            |worktree, text| {
                posted
                    .borrow_mut()
                    .push((worktree.to_string(), text.to_string()));
            },
        );

        assert!(focus.is_some());
        assert_eq!(session.worktrees[0].tabs.len(), 2);
        assert_eq!(session.worktrees[0].tabs[1].center.pane_ids().len(), 2);
        assert_eq!(replaced, vec![0]);
        let notices = posted.into_inner();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].1.contains("launch failed"));
        assert!(notices[0].1.contains("no such program: bad"));
    }

    #[test]
    fn split_with_every_spawn_failing_adds_no_tab() {
        let mut session = session();
        let posted = std::cell::RefCell::new(Vec::new());
        let mut next_id = 100;
        let (focus, replaced) = apply_launch_with(
            launch_apply(true, &["bad", "bad"]),
            &mut session,
            &mut fake_spawn(&mut next_id),
            |worktree, text| {
                posted
                    .borrow_mut()
                    .push((worktree.to_string(), text.to_string()));
            },
        );

        assert_eq!(focus, None);
        assert!(replaced.is_empty());
        assert_eq!(session.worktrees[0].tabs.len(), 1);
        assert_eq!(posted.into_inner().len(), 2);
    }

    #[test]
    fn per_command_failure_adds_no_tab() {
        let mut session = session();
        let posted = std::cell::RefCell::new(Vec::new());
        let mut next_id = 100;
        let (focus, replaced) = apply_launch_with(
            launch_apply(false, &["bad"]),
            &mut session,
            &mut fake_spawn(&mut next_id),
            |worktree, text| {
                posted
                    .borrow_mut()
                    .push((worktree.to_string(), text.to_string()));
            },
        );

        assert_eq!(focus, None);
        assert!(replaced.is_empty());
        assert_eq!(session.worktrees[0].tabs.len(), 1);
        assert_eq!(posted.into_inner().len(), 1);
    }

    fn two_group_session() -> Session {
        Session {
            id: "test".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/wt/home"),
                WorktreeGroup::new("app/wt", GroupKind::Branch, "/wt/a"),
            ],
            active: 0,
        }
    }

    #[test]
    fn launch_that_spawns_nothing_keeps_the_active_worktree() {
        for split in [false, true] {
            let mut session = two_group_session();
            let mut next_id = 100;
            let (focus, _) = apply_launch_with(
                launch_apply(split, &["bad", "bad"]),
                &mut session,
                &mut fake_spawn(&mut next_id),
                |_, _| {},
            );
            assert_eq!(focus, None);
            assert_eq!(session.active, 0, "split={split}: no switch to app/wt");
        }
    }

    #[test]
    fn launch_into_a_background_worktree_switches_to_it() {
        let mut session = two_group_session();
        let mut next_id = 100;
        let (focus, _) = apply_launch_with(
            launch_apply(false, &["bad", "ok"]),
            &mut session,
            &mut fake_spawn(&mut next_id),
            |_, _| {},
        );
        assert!(focus.is_some());
        assert_eq!(session.active, 1);
    }

    #[test]
    fn split_success_adds_one_tab_with_every_pane() {
        let mut session = session();
        let posted = std::cell::RefCell::new(Vec::new());
        let mut next_id = 100;
        let (focus, replaced) = apply_launch_with(
            launch_apply(true, &["ok", "ok"]),
            &mut session,
            &mut fake_spawn(&mut next_id),
            |worktree, text| {
                posted
                    .borrow_mut()
                    .push((worktree.to_string(), text.to_string()));
            },
        );

        assert!(focus.is_some());
        assert_eq!(session.worktrees[0].tabs.len(), 2);
        assert_eq!(session.worktrees[0].tabs[1].center.pane_ids().len(), 2);
        assert_eq!(replaced, vec![0]);
        assert!(posted.into_inner().is_empty());
    }

    #[test]
    fn agent_launches_refresh_into_the_active_worktrees_complete_tab_strip() {
        let mut session = session();
        let mut model = crate::chrome::FrameModel::default();
        let mut sidebar = crate::run::SidebarState::default();
        let mut next_id = 100;
        let mut spawn = fake_spawn(&mut next_id);

        for (label, command) in [
            ("agent opened", "agent-opened"),
            ("agent resumed", "agent-resumed"),
            ("agent forked", "agent-forked"),
        ] {
            let mut apply = launch_apply(false, &[command]);
            apply.label = label.into();
            let (focus, _) = apply_launch_with(apply, &mut session, &mut spawn, |_, _| {});
            assert!(focus.is_some());
            crate::handlers::switch::refresh_tab_model(&mut model, &session, &mut sidebar);
        }

        assert_eq!(model.worktree, "app/wt");
        assert_eq!(
            model.tabs,
            vec![
                "1".to_string(),
                "2".to_string(),
                "3".to_string(),
                "4".to_string()
            ]
        );
        assert_eq!(model.active_tab, 3);

        let chrome = crate::layout::compute(120, 20, true, true);
        let mut surface = termwiz::surface::Surface::new(120, 20);
        crate::chrome::render_tab(
            &mut surface,
            &chrome,
            &crate::center::CenterTree::Leaf(0),
            0,
            &model,
            &crate::panel::PanelUi::default(),
            |_| None,
            &|_| String::new(),
            &|_| None,
        );
        let frame = surface.screen_chars_to_string();
        assert!(
            frame.contains(" 1   2   3   4 "),
            "agent tabs missing from frame: {frame:?}"
        );
    }
}
