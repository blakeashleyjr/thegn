//! Onboarding-wizard glue extracted from `run.rs` (pinned by the file-size
//! ratchet): startup arming (first-run detection + the legacy keymap picker),
//! outcome application (config writes, probe spawns, login/agent panes), and
//! probe delivery. The wizard state machine itself is `crate::onboarding`
//! and stays pure; everything with I/O lives here. Probes and config/keychain
//! writes run on `spawn_blocking` and report through the refresh channel plus a
//! waker pulse — never on the event loop.

use std::sync::OnceLock;

use termwiz::input::{KeyCode, Modifiers};
use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc::UnboundedSender;

use crate::chrome::FrameModel;
use crate::compositor::Rect;
use crate::hydrate::RefreshKind;
use crate::onboarding::{
    AgentInfo, Effects, ForgeStatus, OnboardingWizard, Outcome, ProbeRequest, ProbeResult, WriteOp,
};
use crate::panes::Panes;
use crate::session::Session;
use crate::welcome::{TourOutcome, WelcomeTour};
use thegn_core::config::Config;
use thegn_core::store::WorkspaceStore;

/// What `handle_key_event` asked the loop to finish up: a keymap-preset change
/// needs a `rebuild_keymap` (loop-owned), a spawned login/agent tab needs the
/// focus/relayout trio.
#[derive(Default)]
pub(crate) struct Applied {
    pub keymap_changed: bool,
    pub spawned: bool,
    /// The tour closed itself to hand off to the in-app Lead setup.
    pub open_lead_setup: bool,
}

type WriteJob = Box<dyn FnOnce() + Send + 'static>;
static WIZARD_WRITE_QUEUE: OnceLock<UnboundedSender<WriteJob>> = OnceLock::new();

fn enqueue_write_job(job: WriteJob) {
    let tx = WIZARD_WRITE_QUEUE.get_or_init(|| {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WriteJob>();
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                if let Err(error) = tokio::task::spawn_blocking(job).await {
                    tracing::error!(
                        target: "thegn::onboarding",
                        %error,
                        "wizard write batch panicked"
                    );
                }
            }
        });
        tx
    });
    if tx.send(job).is_err() {
        tracing::error!(target: "thegn::onboarding", "wizard write worker stopped");
    }
}

fn wire_completion(kinds: &[String]) -> (String, thegn_core::notification::Priority) {
    match crate::cmd::mcp_proxy_cmd::wire_kinds(kinds) {
        Err(error) => (
            format!("agent wiring failed: {error}"),
            thegn_core::notification::Priority::Alert,
        ),
        Ok(lines) => wire_lines_completion(&lines),
    }
}

fn wire_lines_completion(lines: &[String]) -> (String, thegn_core::notification::Priority) {
    let failures: Vec<_> = lines
        .iter()
        .filter(|line| line.contains(": skipped —"))
        .collect();
    if failures.is_empty() {
        (
            format!("agents wired for thegn ({} writes)", lines.len()),
            thegn_core::notification::Priority::Notice,
        )
    } else {
        (
            format!(
                "agent wiring partial: {}",
                failures
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            thegn_core::notification::Priority::Alert,
        )
    }
}

/// The loop's onboarding state, one local: the wizard slot, the pane it is
/// suspended behind (`gh auth login` / agent setup) as `(pane id, is_login)`,
/// and the full-screen welcome tour (first run / the palette). The tour and
/// the wizard are never open together: the tour hands off to the wizard.
#[derive(Default)]
pub(crate) struct OnboardingUi {
    pub ui: Option<OnboardingWizard>,
    pub wait: Option<(u32, bool)>,
    pub tour: Option<WelcomeTour>,
    /// Unix seconds when the current wizard/tour flow began; pane spawn failures
    /// recorded at or after it veto the success line.
    pub started_at: Option<i64>,
}

impl OnboardingUi {
    /// The tour or wizard owns keyboard/paste input (open and not suspended).
    pub(crate) fn active(&self) -> bool {
        (self.ui.is_some() || self.tour.is_some()) && self.wait.is_none()
    }

    /// Open the welcome tour (palette `setup-wizard`), replacing an open wizard.
    pub(crate) fn open_tour(&mut self, cfg: &Config) {
        self.ui = None;
        self.started_at = Some(thegn_core::util::now());
        self.tour = Some(WelcomeTour::new(cfg));
    }

    /// Route a bracketed paste to the wizard; `false` when it isn't active.
    /// The tour has no text fields: it swallows a paste so the text never
    /// lands in the pane hidden behind it.
    pub(crate) fn paste(&mut self, text: &str) -> bool {
        if self.wait.is_some() {
            return false;
        }
        if self.tour.is_some() {
            return true;
        }
        match self.ui.as_mut() {
            Some(w) => {
                w.handle_paste(text);
                true
            }
            None => false,
        }
    }

    /// Render the tour (full screen) or the wizard overlay, unless suspended
    /// behind the wizard's login/agent tab.
    pub(crate) fn render(&self, surface: &mut termwiz::surface::Surface, screen: Rect) {
        if self.wait.is_some() {
            return;
        }
        if let Some(t) = &self.tour {
            t.render(surface, screen);
        } else if let Some(w) = &self.ui {
            w.render(surface, screen);
        }
    }
}

/// Startup arming, replacing the run.rs first-launch block: open the welcome
/// tour on first run (no `ui_state` marker), or the setup wizard when
/// `thegn setup` requested it; otherwise apply a remembered keymap preset
/// (returns `true` → caller rebuilds the keymap) or arm the one-time keymap
/// picker. The picker is skipped while either is armed — both have their own
/// keymap choice.
pub(crate) fn startup(
    cfg: &mut Config,
    active_menu: &mut Option<crate::menu::MenuOverlay>,
    db: Option<&thegn_core::db::Db>,
) -> (OnboardingUi, bool) {
    // Headless/e2e launches set THEGN_SKIP_ONBOARDING to start straight in the
    // normal UI: a first-run wizard (or the keymap-preset picker below) is modal
    // and would otherwise swallow driven keystrokes. Skips both. A remote client
    // skips them too: they set up this machine, and nothing here remembers that
    // they were answered.
    if crate::remote_mode::active() || std::env::var_os("THEGN_SKIP_ONBOARDING").is_some() {
        return (OnboardingUi::default(), false);
    }
    let requested = crate::onboarding::setup_requested();
    let (first_run, remembered_preset) = startup_db_state(db);
    let wizard = requested.then(|| OnboardingWizard::new(cfg));
    let tour = (first_run && !requested).then(|| WelcomeTour::new(cfg));
    let mut rebuild = false;
    if !first_run && !requested && active_menu.is_none() {
        *active_menu = existing_user_wire_offer(db, cfg);
    }
    if cfg.keymap_preset.is_empty() || cfg.keymap_preset == "default" {
        match remembered_preset {
            Some(remembered) if remembered != "default" => {
                cfg.keymap_preset = remembered;
                rebuild = true;
            }
            Some(_) => {} // remembered "default" — no overlay, no picker
            None if wizard.is_none() && tour.is_none() => {
                *active_menu = Some(crate::menu::keymap_preset_menu())
            }
            None => {}
        }
    }
    (
        OnboardingUi {
            ui: wizard,
            wait: None,
            tour,
            started_at: Some(thegn_core::util::now()),
        },
        rebuild,
    )
}

/// `ui_state` key recording that the existing-user wiring offer was shown.
const WIRE_OFFER_KEY: &str = "agent_wire_offer";
/// The confirm tag of the wiring offer (arg: comma-joined agent kinds).
pub(crate) const WIRE_OFFER_TAG: &str = "agent-wire";

/// The one-time offer to an existing user (the tour is already done) whose
/// detected agents are not wired for thegn. Marks itself shown before it
/// returns, so it appears once whatever the answer; nothing is written until
/// the user confirms. `None` when already offered, no DB, or nothing to offer.
fn existing_user_wire_offer(
    db: Option<&thegn_core::db::Db>,
    cfg: &Config,
) -> Option<crate::menu::MenuOverlay> {
    let db = db?;
    if !matches!(db.get_ui_state("", WIRE_OFFER_KEY), Ok(None)) {
        return None;
    }
    let kinds = crate::cmd::mcp_proxy_cmd::unwired_detected_agents(cfg);
    let menu = wire_offer_menu(&kinds)?;
    if db.set_ui_state("", WIRE_OFFER_KEY, "1").is_err() {
        return None; // cannot remember it: never nag on every launch
    }
    Some(menu)
}

/// The confirm menu for wiring `kinds`; `None` for an empty list.
fn wire_offer_menu(kinds: &[String]) -> Option<crate::menu::MenuOverlay> {
    if kinds.is_empty() {
        return None;
    }
    Some(crate::menu::confirm_menu(
        "Set up your agents for thegn?",
        format!(
            "{} {} detected but not wired. Writes marked MCP entries and lifecycle hooks to \
             their settings; undo any time with `thegn mcp wire --remove`. Asked once.",
            kinds.join(" + "),
            if kinds.len() == 1 { "is" } else { "are" }
        ),
        WIRE_OFFER_TAG,
        kinds.join(","),
        false,
    ))
}

/// Extract the kinds from a confirmed wiring offer; `None` for other tags.
pub(crate) fn apply_wire_offer(tag: &str, arg: &str) -> Option<Vec<String>> {
    if tag != WIRE_OFFER_TAG {
        return None;
    }
    Some(
        arg.split(',')
            .filter(|k| !k.is_empty())
            .map(String::from)
            .collect(),
    )
}

pub(crate) fn spawn_wire_offer(
    kinds: Vec<String>,
    refresh_tx: UnboundedSender<RefreshKind>,
    waker: TerminalWaker,
) {
    enqueue_write_job(Box::new(move || {
        let (message, priority) = wire_completion(&kinds);
        if refresh_tx
            .send(RefreshKind::Toast { message, priority })
            .is_ok()
        {
            let _ = waker.wake(); // best-effort: waker pulse: a closed loop is harmless
        }
    }));
}

/// Read startup markers from the already-open handle. A missing DB or a failed
/// marker read is not treated as first run, matching the broken-DB fallback.
fn startup_db_state(db: Option<&thegn_core::db::Db>) -> (bool, Option<String>) {
    // The remembered keymap preset is a client preference (this seat's
    // choice), so it is read from the client preferences, not the handle.
    let remembered_preset = crate::client_prefs::keymap_preset();
    let Some(db) = db else {
        return (false, remembered_preset);
    };
    let first_run = matches!(
        db.get_ui_state("", crate::onboarding::UI_STATE_KEY),
        Ok(None)
    );
    (first_run, remembered_preset)
}

/// Feed one key to the wizard and apply its `Outcome` on the event loop:
/// run the effects (config writes, probe spawn, login/agent pane), dismiss +
/// persist the first-run marker on close. Config writes use the same small
/// in-place `toml_edit` files as the env wizard, on a blocking worker.
#[allow(clippy::too_many_arguments)] // one call site; a ctx struct would cost more run.rs lines
pub(crate) fn handle_key_event(
    key: &KeyCode,
    mods: Modifiers,
    ob: &mut OnboardingUi,
    model: &mut FrameModel,
    cfg: &mut Config,
    user_themes: &[thegn_core::theme_user::UserTheme],
    session: &mut Session,
    panes: &mut Panes,
    center: Rect,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
) -> Applied {
    let mut applied = Applied::default();
    if ob.tour.is_some() {
        handle_tour_key(
            key,
            mods,
            ob,
            model,
            cfg,
            user_themes,
            refresh_tx,
            waker,
            &mut applied,
        );
        return applied;
    }
    let Some(w) = ob.ui.as_mut() else {
        return applied;
    };
    match w.handle_key(key, mods) {
        Outcome::Pending => {}
        Outcome::Do(effects) => run_effects(
            effects,
            &mut ob.wait,
            model,
            cfg,
            user_themes,
            session,
            panes,
            center,
            refresh_tx,
            waker,
            &mut applied,
        ),
        Outcome::Close { completed, effects } => {
            run_effects(
                effects,
                &mut ob.wait,
                model,
                cfg,
                user_themes,
                session,
                panes,
                center,
                refresh_tx,
                waker,
                &mut applied,
            );
            ob.ui = None;
            // A dismissed wizard drops any live theme preview back to the saved
            // theme. A completed wizard already persisted `theme.preset` (the
            // live preview matches it, and the config watcher reconciles the
            // in-memory `cfg`), so leave the previewed palette in place.
            if !completed {
                crate::chrome::set_palette(onboarding_palette(cfg, &cfg.theme.preset, user_themes));
            }
            persist_done(completed);
            model.status = if completed {
                completion_status(
                    "setup complete — re-run any time with `thegn setup`",
                    ob.started_at,
                    &model.panel.notifications,
                )
            } else {
                "setup dismissed — re-run any time with `thegn setup`".into()
            };
        }
    }
    applied
}

/// The status line for a finished flow: `success` unless a pane failed to spawn
/// (an unread `process_failed` notification recorded since `started_at`), in
/// which case the failure text (real error + log path) replaces the success claim.
fn completion_status(
    success: &str,
    started_at: Option<i64>,
    notifications: &[thegn_core::notification::Notification],
) -> String {
    let Some(since) = started_at else {
        return success.to_string();
    };
    match notifications.iter().find(|n| {
        n.kind == thegn_core::notification::NotificationKind::ProcessFailed
            && !n.read
            && n.created_at_ms >= since
    }) {
        Some(n) => format!("setup finished, but a pane failed to start: {}", n.message),
        None => success.to_string(),
    }
}

/// Feed one key to the welcome tour: live theme preview, probe spawns, and on
/// close the marker, the palette revert (unless a theme was saved), the writes
/// and the optional hand-off to the setup wizard.
#[allow(clippy::too_many_arguments)] // mirrors handle_key_event's loop context
fn handle_tour_key(
    key: &KeyCode,
    mods: Modifiers,
    ob: &mut OnboardingUi,
    model: &mut FrameModel,
    cfg: &mut Config,
    user_themes: &[thegn_core::theme_user::UserTheme],
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    applied: &mut Applied,
) {
    let Some(t) = ob.tour.as_mut() else {
        return;
    };
    match t.handle_key(key, mods) {
        TourOutcome::Pending => {}
        TourOutcome::Do(fx) => {
            if let Some(name) = fx.preview_theme {
                crate::chrome::set_palette(onboarding_palette(cfg, &name, user_themes));
            }
            for req in fx.probes {
                spawn_probe(req, refresh_tx.clone(), waker.clone());
            }
            if fx.open_lead_setup {
                // Hand off: close the tour like a dismissal (nothing saved),
                // restore the configured palette, and let the loop open the flow.
                ob.tour = None;
                persist_done(false);
                crate::chrome::set_palette(onboarding_palette(cfg, &cfg.theme.preset, user_themes));
                model.status = "welcome tour closed — Lead setup opened".into();
                applied.open_lead_setup = true;
            }
        }
        TourOutcome::Close {
            completed,
            writes,
            open_setup,
        } => {
            ob.tour = None;
            persist_done(completed);
            let saves_theme = writes
                .iter()
                .any(|w| matches!(w, WriteOp::Set { key, .. } if key == "theme.preset"));
            // Unsaved preview → back to the configured palette. A saved theme
            // keeps the preview; the config watcher reconciles `cfg`.
            if !saves_theme {
                crate::chrome::set_palette(onboarding_palette(cfg, &cfg.theme.preset, user_themes));
            }
            let n = writes.len();
            model.status = match (completed, n) {
                (false, _) => {
                    "welcome tour closed, nothing saved — reopen it from the palette".into()
                }
                (true, 0) => {
                    "welcome tour done, nothing to save — reopen it from the palette".into()
                }
                (true, _) => format!(
                    "welcome tour: saving {n} setting{}…",
                    if n == 1 { "" } else { "s" }
                ),
            };
            save_tour_writes(writes, model, cfg, refresh_tx, waker, applied);
            if open_setup {
                ob.started_at = Some(thegn_core::util::now());
                ob.ui = Some(OnboardingWizard::new(cfg));
            }
        }
    }
}

/// Apply the tour's writes: the keymap preset on the loop (a `ui_state` write
/// through `db_task`, like the wizard), every config-file write off the loop
/// in one `spawn_blocking`, reported back as a toast. Each op is one
/// `config_write` call, so unrelated keys and comments survive.
fn save_tour_writes(
    writes: Vec<WriteOp>,
    model: &mut FrameModel,
    cfg: &mut Config,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    applied: &mut Applied,
) {
    let mut file_ops = Vec::new();
    for op in writes {
        match op {
            WriteOp::KeymapPreset(preset) => {
                model.status = super::apply_keymap_preset(&preset, cfg);
                applied.keymap_changed = true;
            }
            other => file_ops.push(other),
        }
    }
    if file_ops.is_empty() {
        return;
    }
    let tx = refresh_tx.clone();
    let waker = waker.clone();
    enqueue_write_job(Box::new(move || {
        // off-loop: each config_write call locks, reads and rewrites the file
        let path = Config::path();
        let n = file_ops.len();
        let mut errs: Vec<String> = Vec::new();
        for op in file_ops {
            let r = match op {
                WriteOp::Set { key, value } => {
                    thegn_core::config_write::set_key(&path, &key, &value)
                }
                WriteOp::PromoteAgent {
                    name,
                    command,
                    keep,
                } => thegn_core::config_write::promote_agent(&path, &name, &command, &keep),
                WriteOp::WireAgents { kinds } => {
                    let (message, priority) = wire_completion(&kinds);
                    if priority == thegn_core::notification::Priority::Alert {
                        Err(anyhow::anyhow!(message))
                    } else {
                        Ok(())
                    }
                }
                other => Err(anyhow::anyhow!("the welcome tour cannot write {other:?}")),
            };
            if let Err(e) = r {
                errs.push(e.to_string());
            }
        }
        let (message, priority) = if errs.is_empty() {
            (
                format!(
                    "Saved {n} setting{} to {}",
                    if n == 1 { "" } else { "s" },
                    path.display()
                ),
                thegn_core::notification::Priority::Notice,
            )
        } else {
            (
                format!("Welcome tour: save failed — {}", errs.join("; ")),
                thegn_core::notification::Priority::Alert,
            )
        };
        if tx.send(RefreshKind::Toast { message, priority }).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    }));
}

/// Resolve a token to the value written into config: an empty token stays
/// empty, an already-`ref` token is passed through verbatim (legacy
/// materialization), and a raw token is stored via the secret backend and
/// replaced by its SecretRef (config never holds raw tokens).
fn resolve_token(secret_name: &str, token: &str, is_ref: bool) -> anyhow::Result<String> {
    let t = token.trim();
    if t.is_empty() {
        Ok(String::new())
    } else if is_ref {
        Ok(t.to_string())
    } else {
        crate::secret::store(secret_name, t)
    }
}

/// Mark the wizard as seen so it stops auto-opening.
fn persist_done(completed: bool) {
    crate::db_task::persist(move |db| {
        if let Err(error) = mark_done(db, completed) {
            tracing::debug!(target: "thegn::onboarding", %error, "could not persist onboarding completion");
        }
    });
}

/// The `ui_state` value recording how the first-run surface closed. Any value
/// retires first run — that is the whole contract — but spelling the outcome
/// out keeps "did they finish, or skip off the top?" answerable later.
fn done_marker(completed: bool) -> &'static str {
    if completed { "completed" } else { "skipped" }
}

/// Write that marker into an open handle: the exact shape the DB task closes
/// over, so a test can round-trip it against `startup_db_state`.
fn mark_done(db: &thegn_core::db::Db, completed: bool) -> anyhow::Result<()> {
    db.set_ui_state("", crate::onboarding::UI_STATE_KEY, done_marker(completed))?;
    // The tour and wizard own the keymap step but write a preset only when it
    // changes. A run that keeps the default would leave no remembered choice, so
    // the one-time keymap picker would return on the next launch (the marker
    // above already retired first run). Record the default unless a choice is
    // already remembered; an explicit pick is persisted by `apply_keymap_preset`.
    // The remembered preset is this seat's client preference (see
    // `startup_db_state`), not a row in the shared handle.
    if crate::client_prefs::keymap_preset().is_none() {
        super::remember_keymap_preset("default");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_effects(
    effects: Effects,
    wait: &mut Option<(u32, bool)>,
    model: &mut FrameModel,
    cfg: &mut Config,
    user_themes: &[thegn_core::theme_user::UserTheme],
    session: &mut Session,
    panes: &mut Panes,
    center: Rect,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
    applied: &mut Applied,
) {
    let (presets, writes) = split_wizard_writes(effects.writes);
    for preset in presets {
        model.status = super::apply_keymap_preset(&preset, cfg);
        applied.keymap_changed = true;
    }
    // A host reachability probe runs only after its matching host write
    // succeeded. The write batch runs off the loop, so it launches the probe.
    let (host_probes, probes): (Vec<_>, Vec<_>) = effects
        .probes
        .into_iter()
        .partition(|req| matches!(req, ProbeRequest::Host { .. }));
    spawn_wizard_writes(writes, host_probes, refresh_tx.clone(), waker.clone());
    // Live theme preview: apply the previewed preset to the runtime palette
    // (colors land on the next repaint; the caller sets `dirty`). Not persisted
    // — the actual `theme.preset` write rides `leave_writes` on step advance,
    // and a dismissed wizard reverts through the same loaded-catalog resolver.
    if let Some(name) = effects.preview_theme {
        crate::chrome::set_palette(onboarding_palette(cfg, &name, user_themes));
    }
    for req in probes {
        spawn_probe(req, refresh_tx.clone(), waker.clone());
    }
    if effects.login {
        spawn_wait_tab(
            "gh auth login",
            true,
            wait,
            model,
            session,
            panes,
            center,
            applied,
        );
    }
}

fn split_wizard_writes(writes: Vec<WriteOp>) -> (Vec<String>, Vec<WriteOp>) {
    let mut presets = Vec::new();
    let mut blocking = Vec::new();
    for op in writes {
        match op {
            WriteOp::KeymapPreset(preset) => presets.push(preset),
            other => blocking.push(other),
        }
    }
    (presets, blocking)
}

fn spawn_wizard_writes(
    writes: Vec<WriteOp>,
    host_probes: Vec<ProbeRequest>,
    refresh_tx: UnboundedSender<RefreshKind>,
    waker: TerminalWaker,
) {
    if writes.is_empty() {
        return;
    }
    enqueue_write_job(Box::new(move || {
        let path = Config::path();
        let n = writes.len();
        let mut errs = Vec::new();
        let mut saved_host: Option<(String, String)> = None;
        for op in writes {
            let host = match &op {
                WriteOp::Host { name, ssh } => Some((name.clone(), ssh.clone())),
                _ => None,
            };
            match apply_wizard_write(&path, op) {
                Ok(()) => {
                    if host.is_some() {
                        saved_host = host;
                    }
                }
                Err(error) => errs.push(error.to_string()),
            }
        }
        for req in host_probes {
            if should_spawn_probe(&req, saved_host.as_ref()) {
                spawn_probe(req, refresh_tx.clone(), waker.clone());
            }
        }
        let (message, priority) = if errs.is_empty() {
            (
                format!(
                    "setup: saved {n} setting{} to {}",
                    if n == 1 { "" } else { "s" },
                    path.display()
                ),
                thegn_core::notification::Priority::Notice,
            )
        } else {
            (
                format!("setup: save failed — {}", errs.join("; ")),
                thegn_core::notification::Priority::Alert,
            )
        };
        if refresh_tx
            .send(RefreshKind::Toast { message, priority })
            .is_ok()
        {
            let _ = waker.wake(); // best-effort: waker pulse: a closed loop is harmless
        }
    }));
}

fn apply_wizard_write(path: &std::path::Path, op: WriteOp) -> anyhow::Result<()> {
    match op {
        WriteOp::Set { key, value } => thegn_core::config_write::set_key(path, &key, &value),
        WriteOp::SetArray { key, items } => {
            thegn_core::config_write::set_string_array(path, &key, &items)
        }
        WriteOp::Host { name, ssh } => thegn_core::config_write::upsert_host(path, &name, &ssh),
        WriteOp::UpsertIssueAccount {
            name,
            provider,
            token,
            token_is_ref,
            team_id,
            workspace_slug,
            base_url,
            email,
            project_key,
        } => resolve_token(&format!("issues-{name}"), &token, token_is_ref).and_then(|tref| {
            thegn_core::config_write::upsert_issue_account(
                path,
                &name,
                &provider,
                &tref,
                &team_id,
                &workspace_slug,
                &base_url,
                &email,
                &project_key,
            )
        }),
        WriteOp::UpsertForge {
            name,
            kind,
            host,
            token,
            token_is_ref,
        } => resolve_token(&format!("forge-{name}"), &token, token_is_ref).and_then(|tref| {
            thegn_core::config_write::upsert_forge(path, &name, &kind, &host, &tref)
        }),
        WriteOp::PromoteAgent {
            name,
            command,
            keep,
        } => thegn_core::config_write::promote_agent(path, &name, &command, &keep),
        WriteOp::WireAgents { kinds } => {
            let (message, priority) = wire_completion(&kinds);
            if priority == thegn_core::notification::Priority::Alert {
                Err(anyhow::anyhow!(message))
            } else {
                Ok(())
            }
        }
        WriteOp::KeymapPreset(_) => Err(anyhow::anyhow!(
            "keymap presets are applied on the event loop"
        )),
    }
}

fn onboarding_palette(
    cfg: &Config,
    preset: &str,
    user_themes: &[thegn_core::theme_user::UserTheme],
) -> thegn_core::theme::Palette {
    cfg.palette_with_user_themes(preset, user_themes)
}

/// Spawn `command` into a new center tab and suspend the wizard until the
/// pane exits (`wait`); the run loop resumes + re-probes on exit.
#[allow(clippy::too_many_arguments)]
fn spawn_wait_tab(
    command: &str,
    is_login: bool,
    wait: &mut Option<(u32, bool)>,
    model: &mut FrameModel,
    session: &mut Session,
    panes: &mut Panes,
    center: Rect,
    applied: &mut Applied,
) {
    match crate::actions::open_command_tab_id(session, panes, command, None, center) {
        Some(id) => {
            *wait = Some((id, is_login));
            applied.spawned = true;
            model.status = format!("`{command}` opened — the wizard resumes when it exits");
        }
        None => model.status = format!("setup: couldn't spawn `{command}`"),
    }
}

/// A pane from `spawn_wait_tab` exited: resume the wizard, and after a login
/// pane re-probe gh auth so the Forge step reflects the fresh state.
pub(crate) fn on_pane_exit(
    exited: &[u32],
    ob: &mut OnboardingUi,
    model: &mut FrameModel,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
) -> bool {
    let Some((id, is_login)) = ob.wait else {
        return false;
    };
    if !exited.contains(&id) {
        return false;
    }
    ob.wait = None;
    if is_login && let Some(w) = ob.ui.as_mut() {
        w.forge_recheck();
        spawn_probe(ProbeRequest::Forge, refresh_tx.clone(), waker.clone());
        model.status = "login window closed — re-checking gh auth".into();
    }
    ob.ui.is_some()
}

/// Deliver a probe answer. Host reachability lands in the status bar (its step
/// has already advanced); the rest updates the live wizard.
pub(crate) fn apply_probe(
    ob: &mut OnboardingUi,
    result: ProbeResult,
    model: &mut FrameModel,
) -> bool {
    if let ProbeResult::Host { name, ok, detail } = &result {
        model.status = if *ok {
            format!("host '{name}' reachable — {detail}")
        } else {
            format!("host '{name}' unreachable — {detail}")
        };
        return true;
    }
    if let Some(t) = ob.tour.as_mut() {
        t.apply_probe(result);
        return true;
    }
    match ob.ui.as_mut() {
        Some(w) => {
            w.apply_probe(result);
            true
        }
        None => false,
    }
}

/// Run a wizard probe off-thread and deliver the result on the refresh
/// channel + waker pulse (the standard off-thread-producer contract).
pub(crate) fn spawn_probe(
    req: ProbeRequest,
    tx: UnboundedSender<RefreshKind>,
    waker: TerminalWaker,
) {
    tokio::task::spawn_blocking(move || {
        let result = match req {
            ProbeRequest::Forge => ProbeResult::Forge(probe_forge()),
            ProbeRequest::Sandbox(chain) => ProbeResult::Sandbox(probe_sandbox(&chain)),
            ProbeRequest::RecheckSandbox(chain) => {
                match thegn_core::db::Db::open() {
                    Ok(db) => match db.recheck_sandbox_backend_hints() {
                        Ok(epoch) => {
                            thegn_core::sandbox_backend::observe_recheck_epoch(epoch);
                            crate::sandbox_fallback_memo::clear_all();
                        }
                        Err(error) => tracing::warn!(
                            target: "thegn::onboarding",
                            %error,
                            "could not advance the sandbox recheck epoch"
                        ),
                    },
                    Err(error) => tracing::warn!(
                        target: "thegn::onboarding",
                        %error,
                        "could not open the state database for sandbox recheck"
                    ),
                }
                thegn_core::sandbox_backend::clear_probe_cache();
                ProbeResult::Sandbox(probe_sandbox(&chain))
            }
            ProbeRequest::Host { name, ssh } => probe_host(name, &ssh),
            ProbeRequest::Agents => ProbeResult::Agents(probe_agents()),
        };
        if tx.send(RefreshKind::Onboarding(Box::new(result))).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// The forge's identity probe (`Forge::whoami` — one probe for onboarding,
/// doctor and the PR queue): not installed / not authenticated / the login.
fn probe_forge() -> ForgeStatus {
    // off-loop: inside spawn_blocking
    let forges = crate::forge_handle::get();
    let loc = thegn_core::remote::GitLoc::Local(
        std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()),
    );
    match forges.default_forge().whoami(&loc) {
        Ok(login) => ForgeStatus::Authenticated(format!("logged in as {login}")),
        Err(thegn_core::forge::ForgeError::NotInstalled) => ForgeStatus::NotInstalled,
        Err(_) => ForgeStatus::NotAuthenticated,
    }
}

/// Every registered coding-agent harness and where its interactive program is
/// on `PATH` (the welcome tour's Agents chapter). A stat per `PATH` entry per
/// harness, so off the loop.
fn probe_agents() -> Vec<AgentInfo> {
    // off-loop: inside spawn_blocking
    let unwired = crate::cmd::mcp_proxy_cmd::unwired_detected_agents(&Config::default());
    thegn_core::harness::HARNESSES
        .iter()
        .map(|h| {
            let command = h.interactive_command().to_string();
            let program = command.split_whitespace().next().unwrap_or("").to_string();
            let id = h.id().to_string();
            AgentInfo {
                unwired: unwired.contains(&id),
                id,
                name: h.display_name().to_string(),
                path: thegn_core::util::which_path(&program),
                command,
            }
        })
        .collect()
}

/// PATH presence per chain entry ("host"/"none" need no binary and are
/// always available).
/// The wizard's view of the sandbox chain.
///
/// Delegates to the same `support_report` `thegn doctor` renders and the same
/// probes selection uses, so the wizard cannot disagree with what actually
/// happens at pane spawn. It previously called `probe_runtime` directly — a bare
/// PATH check that showed a green dot for a stopped Docker daemon, which is
/// precisely the state that then fails every pane.
fn probe_sandbox(chain: &[String]) -> Vec<thegn_core::sandbox_support::BackendSupport> {
    thegn_core::sandbox_support::support_report(
        chain,
        &thegn_core::placement::Placement::Local,
        None,
    )
}

/// Reachability of `user@box[:port]` via the control-plane `remote_home` probe
/// (BatchMode ssh; a password prompt fails fast instead of hanging).
fn probe_host(name: String, ssh: &str) -> ProbeResult {
    let (host, port) = match probe_target(ssh) {
        Ok(target) => target,
        Err(detail) => {
            return ProbeResult::Host {
                name,
                ok: false,
                detail,
            };
        }
    };
    let target = thegn_core::remote::SshTarget::plain(host, port, false);
    match thegn_core::remote::remote_home(&target) {
        Some(home) => ProbeResult::Host {
            name,
            ok: true,
            detail: format!("$HOME = {home}"),
        },
        None => ProbeResult::Host {
            name,
            ok: false,
            detail: "ssh probe failed (BatchMode; check keys/agent)".into(),
        },
    }
}

fn should_spawn_probe(req: &ProbeRequest, saved_host: Option<&(String, String)>) -> bool {
    match req {
        ProbeRequest::Host { name, ssh } => {
            saved_host.is_some_and(|(saved_name, saved_ssh)| saved_name == name && saved_ssh == ssh)
        }
        _ => true,
    }
}

/// Split `user@box[:port]` the way the host writer (`config_write::upsert_host`)
/// does: a digit suffix is a port, and one that is out of range or zero is an
/// error, never a silent fall back to 22. Probing port 22 for `box:99999`
/// reported the host reachable while the save of that same value failed.
fn probe_target(ssh: &str) -> Result<(String, u16), String> {
    let ssh = ssh.trim();
    let target = match ssh.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            match p.parse::<u16>() {
                Ok(port) if port != 0 && !h.is_empty() => Ok((h.to_string(), port)),
                _ => Err(format!(
                    "invalid ssh target {ssh:?} (want user@host[:port])"
                )),
            }
        }
        _ => Ok((ssh.to_string(), 22)),
    }?;
    thegn_core::config_validate::validate_ssh_host_setting("host.onboarding.ssh.host", &target.0)
        .map_err(|_| format!("invalid ssh target {ssh:?} (want user@host[:port])"))?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc as std_mpsc;

    // Multi-threaded: the test thread blocks on std channels while the
    // queue worker task runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn skipped_agent_settings_write_is_an_alert_off_loop_completion() {
        let (tx, rx) = std_mpsc::channel();
        enqueue_write_job(Box::new(move || {
            let result = wire_lines_completion(&[
                "codex thegn: added (/settings/config.toml)".into(),
                "codex hooks: skipped — permission denied (/settings/config.toml)".into(),
            ]);
            tx.send(result).unwrap();
        }));
        let (message, priority) = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        assert_eq!(priority, thegn_core::notification::Priority::Alert);
        assert!(message.contains("permission denied"));
    }

    #[test]
    fn wizard_keymap_is_loop_local_and_io_writes_are_deferred_as_a_batch() {
        let (presets, writes) = split_wizard_writes(vec![
            WriteOp::KeymapPreset("vim".into()),
            WriteOp::UpsertForge {
                name: "github".into(),
                kind: "github".into(),
                host: "github.com".into(),
                token: "ref:forge-token".into(),
                token_is_ref: true,
            },
            WriteOp::WireAgents {
                kinds: vec!["codex".into()],
            },
        ]);

        assert_eq!(presets, vec!["vim"]);
        assert!(matches!(
            writes.as_slice(),
            [WriteOp::UpsertForge { .. }, WriteOp::WireAgents { .. }]
        ));
    }

    // Multi-threaded: the test thread blocks on std channels while the
    // queue worker task runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_wizard_batches_return_promptly_and_finish_in_submission_order() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let (started_tx, started_rx) = std_mpsc::channel();
        let (release_tx, release_rx) = std_mpsc::channel();
        let (done_tx, done_rx) = std_mpsc::channel();
        let applied = Arc::new(Mutex::new(Vec::new()));

        let first_applied = Arc::clone(&applied);
        let first_done = done_tx.clone();
        enqueue_write_job(Box::new(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            first_applied.lock().unwrap().push("first");
            first_done.send("first").unwrap();
        }));
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let second_applied = Arc::clone(&applied);
        enqueue_write_job(Box::new(move || {
            second_applied.lock().unwrap().push("second");
            done_tx.send("second").unwrap();
        }));
        // Submission returns while the injected first write remains blocked.
        assert!(done_rx.try_recv().is_err());

        release_tx.send(()).unwrap();
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "first"
        );
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "second"
        );
        assert_eq!(*applied.lock().unwrap(), vec!["first", "second"]);
    }

    #[test]
    fn probe_target_rejects_a_port_the_writer_rejects() {
        assert_eq!(probe_target("me@box"), Ok(("me@box".into(), 22)));
        assert_eq!(probe_target(" me@box:2222 "), Ok(("me@box".into(), 2222)));
        for bad in ["me@box:99999", "me@box:0", ":22"] {
            assert!(probe_target(bad).is_err(), "{bad}");
            // Refused before any ssh runs: the detail names the bad target
            // rather than a failed (or, worse, successful) probe of port 22.
            assert!(
                matches!(
                    probe_host("h".into(), bad),
                    ProbeResult::Host { ok: false, ref detail, .. }
                        if detail.contains("invalid ssh target")
                ),
                "{bad} must not be probed on a fallback port"
            );
        }
        for bad in [
            "-oProxyCommand=touch /tmp/pwned",
            "me@-box",
            "me@box:option",
        ] {
            assert!(probe_target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn failed_host_write_does_not_schedule_probe() {
        let probe = ProbeRequest::Host {
            name: "build-host-1".into(),
            ssh: "me@box".into(),
        };
        let saved_host: Option<(String, String)> = None;
        let should_spawn = should_spawn_probe(&probe, saved_host.as_ref());
        assert!(!should_spawn, "a failed host write must not launch a probe");
        let saved = Some(("build-host-1".to_string(), "me@box".to_string()));
        assert!(should_spawn_probe(&probe, saved.as_ref()));
    }

    #[test]
    fn dismissed_onboarding_restores_a_loaded_user_theme() {
        let mut cfg = Config::default();
        cfg.theme.preset = "local-paper".into();
        let expected = cfg.palette_with_preset("light");
        let user = thegn_core::theme_user::UserTheme::from_palette("local-paper", &expected);

        let restored = onboarding_palette(&cfg, &cfg.theme.preset, &[user]);

        assert_eq!(restored.bg0, expected.bg0);
        assert_eq!(restored.text, expected.text);
        assert_ne!(restored.bg0, cfg.palette().bg0);
    }

    #[test]
    fn startup_db_state_reads_the_marker_from_the_handle_and_the_preset_from_prefs() {
        crate::client_prefs::reset_for_test();
        crate::handlers::remember_keymap_preset("vim");
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.set_ui_state("", crate::onboarding::UI_STATE_KEY, "1")
            .unwrap();
        assert_eq!(startup_db_state(Some(&db)), (false, Some("vim".into())));

        let empty = thegn_core::db::Db::open_memory().unwrap();
        assert_eq!(startup_db_state(Some(&empty)), (true, Some("vim".into())));
        // No handle: not a first run, but the remembered preset still applies.
        assert_eq!(startup_db_state(None), (false, Some("vim".into())));

        crate::client_prefs::reset_for_test();
        assert_eq!(startup_db_state(None), (false, None));
        assert_eq!(startup_db_state(Some(&empty)), (true, None));
    }

    #[test]
    fn wire_offer_is_one_time_and_only_for_something_to_offer() {
        assert!(wire_offer_menu(&[]).is_none());
        let menu = wire_offer_menu(&["claude".to_string(), "codex".to_string()]).unwrap();
        assert!(matches!(
            menu.items().first().map(|i| &i.choice),
            Some(crate::menu::MenuChoice::Confirm { tag: WIRE_OFFER_TAG, arg })
                if arg == "claude,codex"
        ));
        assert_eq!(apply_wire_offer("other", "claude"), None);
        assert_eq!(
            apply_wire_offer(WIRE_OFFER_TAG, "claude,codex"),
            Some(vec!["claude".to_string(), "codex".to_string()])
        );
        // Already offered, or no DB: never offered again.
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.set_ui_state("", WIRE_OFFER_KEY, "1").unwrap();
        assert!(existing_user_wire_offer(Some(&db), &Config::default()).is_none());
        assert!(existing_user_wire_offer(None, &Config::default()).is_none());
    }

    /// THE-2610: the tour is the first-run default, and skipping it (Esc / the
    /// skip control) records a marker that stops it auto-opening again.
    #[test]
    fn first_run_opens_the_tour_and_a_skip_never_reopens_it() {
        // `startup` honours THEGN_SKIP_ONBOARDING (the e2e recipes set it) and
        // a unit-test run must not, or this asserts on the wrong surface.
        assert!(
            std::env::var_os("THEGN_SKIP_ONBOARDING").is_none(),
            "unset THEGN_SKIP_ONBOARDING: it suppresses the first-run surface"
        );
        crate::client_prefs::reset_for_test();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let mut menu: Option<crate::menu::MenuOverlay> = None;

        let (mut ui, rebuild) = startup(&mut cfg, &mut menu, Some(&db));
        assert!(!rebuild);
        assert!(ui.tour.is_some(), "first run auto-opens the welcome tour");

        // Esc is the skip control's chord: it closes without writing a setting.
        let mut tour = ui.tour.take().expect("the tour was armed");
        assert!(matches!(
            tour.handle_key(&KeyCode::Escape, Modifiers::NONE),
            TourOutcome::Close {
                completed: false,
                ..
            }
        ));

        // The marker the close path persists is the one that retires first run.
        mark_done(&db, false).unwrap();
        assert_eq!(
            db.get_ui_state("", crate::onboarding::UI_STATE_KEY)
                .unwrap()
                .as_deref(),
            Some("skipped")
        );
        // A skip that kept the default still remembers it, so the keymap picker
        // does not take the tour's place on the next launch.
        assert_eq!(
            startup_db_state(Some(&db)),
            (false, Some("default".to_string()))
        );

        // The second launch is an existing user's, which may also show the
        // one-time agent-wiring offer when the host has unwired agents on PATH
        // (a developer Mac usually does). Retire it so only the picker is
        // under test.
        db.set_ui_state("", WIRE_OFFER_KEY, "1").unwrap();
        let (ui, _) = startup(&mut cfg, &mut menu, Some(&db));
        assert!(ui.tour.is_none(), "a skipped tour never auto-opens again");
        assert!(
            menu.is_none(),
            "a remembered default opens no keymap picker"
        );
    }

    /// A tour that saved an explicit preset keeps it: closing the tour must not
    /// overwrite a remembered choice with the default.
    #[test]
    fn closing_the_tour_keeps_an_explicit_remembered_preset() {
        crate::client_prefs::reset_for_test();
        let db = thegn_core::db::Db::open_memory().unwrap();
        crate::handlers::remember_keymap_preset("vscode");
        mark_done(&db, true).unwrap();
        assert_eq!(
            startup_db_state(Some(&db)),
            (false, Some("vscode".to_string()))
        );
    }

    #[test]
    fn completion_status_reports_a_recorded_pane_failure_not_success() {
        use thegn_core::notification::{Notification, NotificationKind};
        let fail = |at: i64, read: bool| Notification {
            id: 1,
            kind: NotificationKind::ProcessFailed,
            source_ref: "pane".into(),
            message: "Shell failed to launch: boom. Log: /tmp/thegn.log".into(),
            created_at_ms: at,
            read,
            worktree_path: String::new(),
        };
        let ok = "setup complete";
        assert_eq!(completion_status(ok, Some(100), &[]), ok);
        assert_eq!(completion_status(ok, Some(100), &[fail(50, false)]), ok);
        assert_eq!(completion_status(ok, Some(100), &[fail(150, true)]), ok);
        assert_eq!(completion_status(ok, None, &[fail(150, false)]), ok);
        let shown = completion_status(ok, Some(100), &[fail(150, false)]);
        assert!(
            shown.contains("boom") && shown.contains("/tmp/thegn.log"),
            "{shown}"
        );
        assert!(!shown.contains("setup complete"));
    }
}
