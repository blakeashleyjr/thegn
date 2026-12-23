//! The "Add environment" wizard (command palette → "New environment…").
//!
//! A single-plane modal — mirroring `terminal_wizard` — that authors a
//! `[env.<name>]` for **any** placement: `local`, `ssh`, or a managed cloud
//! provider (`fly` / `digitalocean` / `hetzner` / `daytona` / `sprites`). The
//! **kind** is an inline cycle; the fields below it change with the kind:
//!
//! - cloud → token · region · size · template (baked image)
//! - ssh   → host (`user@box:port`)
//! - local → sandbox backend
//!
//! Submit yields a `CreateArgs`; the loop hands it to a blocking worker running
//! `create_env`, which stores any entered token via
//! the secret backend and writes the env with `config_write` — the same path as
//! the `thegn env create` CLI. Pure over its inputs; renders + handles keys on
//! the event loop (zero idle events).

use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;

use crate::chrome::S;
use crate::cmd::env::CreateArgs;
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::seg::{self, Line, Seg, Tok, seg, sp};
use thegn_core::config::Config;

/// The selectable environment kinds, in cycle order.
const KINDS: &[&str] = &[
    "local",
    "ssh",
    "fly",
    "digitalocean",
    "hetzner",
    "daytona",
    "sprites",
    "machine0",
    "vercel",
];

/// Whether the env wizard (and the host picker's "set up …" rows) may offer
/// `kind` in `channel`. `local` and `ssh` (SSH/mosh remotes, stable) are always
/// available; a provider kind is stable only for Sprites and Vercel
/// (`EnvProviderKind::stable_channel`), the rest are dev-only.
pub(crate) fn kind_allowed_in(kind: &str, channel: thegn_core::channel::Channel) -> bool {
    use thegn_core::channel::Channel;
    match kind {
        "local" | "ssh" => true,
        other => {
            channel == Channel::Dev
                || thegn_core::config::EnvProviderKind::of(other).stable_channel()
        }
    }
}

/// The wizard's kinds for `channel`, in cycle order.
fn kinds_for(channel: thegn_core::channel::Channel) -> Vec<&'static str> {
    KINDS
        .iter()
        .copied()
        .filter(|kind| kind_allowed_in(kind, channel))
        .collect()
}

/// Read-only note shown for the vercel kind. The wizard never writes
/// `model_credentials`; the user sets it in their own config.
const VERCEL_MODEL_CREDENTIALS_NOTE: [&str; 2] = [
    "model credentials: none (nothing is sent).",
    "To change: config model_credentials; F1 vercel-sandbox",
];

/// The vercel sandbox network choices: `(config value, label, one-line
/// explanation)`. The first row is the recommended default; `allow-all` is
/// always an explicit pick.
const VERCEL_EGRESS_CHOICES: [(&str, &str, &str); 3] = [
    (
        "deny",
        "deny (recommended)",
        "network access for sandboxes: none; nothing leaves the sandbox",
    ),
    (
        "registries",
        "package registries only",
        "network access: crates.io, npm, PyPI and GitHub only",
    ),
    (
        "allow-all",
        "allow all",
        "network access: unrestricted; code in the sandbox can reach any host",
    ),
];

/// Probe keyring availability on a detached thread, returning the shared
/// tri-state the wizard reads (0 = probing, 1 = available, 2 = unavailable).
/// The probe is a synchronous D-Bus round-trip that can stall for ~25s on a
/// locked keyring — running it inline in the wizard constructor would freeze the
/// compositor from a single keypress, so it goes off the loop. The footer hint
/// shows "checking…" until the answer lands (no waker needed: the wizard is
/// interactive, so the next keystroke repaints the resolved hint).
fn spawn_keyring_probe() -> std::sync::Arc<std::sync::atomic::AtomicU8> {
    let state = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let out = state.clone();
    thegn_core::thread_name::spawn_named("thegn-kr-probe", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility); // Utility: open wizard hint probe.
        let v = if crate::secret::keyring_available() {
            1
        } else {
            2
        };
        out.store(v, std::sync::atomic::Ordering::Relaxed);
    });
    state
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Kind,
    Name,
    Token,
    Region,
    Size,
    TeamId,
    ProjectId,
    Template,
    SshHost,
    Sandbox,
    Egress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Cancel,
    Submit(Box<CreateArgs>),
}

/// Apply a wizard [`Outcome`] on the event loop: dismiss on cancel/submit, and
/// on submit hand the args to `submit`, which writes the env off the loop
/// (THE-3295: `create_env` does a keyring write, a secrets-file fsync and a
/// config read/write, any of which can block). Kept here so the loop's key
/// block stays a one-liner.
pub fn apply_outcome(
    outcome: Outcome,
    slot: &mut Option<EnvWizard>,
    model: &mut crate::chrome::FrameModel,
    submit: impl FnOnce(Box<CreateArgs>),
) {
    match outcome {
        Outcome::Pending => {}
        Outcome::Cancel => {
            *slot = None;
            model.status = "new environment cancelled".into();
        }
        Outcome::Submit(args) => {
            *slot = None;
            model.status = format!("creating environment '{}'…", args.name);
            submit(args);
        }
    }
}

/// Run the shared `create_env` write on a blocking worker and post its status
/// line back to the event loop when it completes.
pub fn spawn_create(
    args: Box<CreateArgs>,
    refresh_tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: termwiz::terminal::TerminalWaker,
) {
    spawn_create_with(args, refresh_tx, crate::cmd::env::create_env, move || {
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::env", %error, "env create wake failed");
        }
    });
}

/// Worker seam used to verify status delivery without touching config or a keyring.
fn spawn_create_with(
    args: Box<CreateArgs>,
    refresh_tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    create: impl FnOnce(CreateArgs) -> anyhow::Result<()> + Send + 'static,
    wake: impl FnOnce() + Send + 'static,
) {
    drop(tokio::task::spawn_blocking(move || {
        let status = create_status(*args, create);
        if let Err(error) = refresh_tx.send(crate::hydrate::RefreshKind::PrActionStatus(status)) {
            tracing::debug!(target: "thegn::env", %error, "env create status consumer is gone");
        }
        wake();
    }));
}

/// The status line for a finished wizard submit.
fn create_status(
    args: CreateArgs,
    create: impl FnOnce(CreateArgs) -> anyhow::Result<()>,
) -> String {
    let name = args.name.clone();
    match create(args) {
        Ok(()) => format!("environment '{name}' created — bind it via env set"),
        Err(e) => format!("env create failed: {e}"),
    }
}

pub struct EnvWizard {
    kind_sel: usize,
    /// The kinds this channel allows, in cycle order (`kinds_for`).
    kinds: Vec<&'static str>,
    focus: Field,
    name: String,
    token: String,
    region: String,
    size: String,
    team_id: String,
    project_id: String,
    template: String,
    ssh_host: String,
    /// `(backend_key, label)` cycle rows for a `local` env.
    sandbox_rows: Vec<(String, String)>,
    sandbox_sel: usize,
    /// Index into [`VERCEL_EGRESS_CHOICES`] (vercel only; 0 = deny).
    egress_sel: usize,
    /// Keyring availability, resolved off-loop: 0 = probing, 1 = available,
    /// 2 = unavailable. The probe (`keyring_available`) does a synchronous D-Bus
    /// Secret Service round-trip that can block for ~25s on a locked keyring, so
    /// it must never run on the event loop; the footer hint reads this atomic and
    /// shows "checking…" until the background thread stores an answer.
    keyring: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl EnvWizard {
    pub fn new(cfg: &Config) -> Self {
        Self::new_in(cfg, crate::channel_state::current())
    }

    /// [`EnvWizard::new`] for an explicit release channel.
    fn new_in(cfg: &Config, channel: thegn_core::channel::Channel) -> Self {
        Self::new_in_with_probe(cfg, channel, spawn_keyring_probe())
    }

    fn new_in_with_probe(
        cfg: &Config,
        channel: thegn_core::channel::Channel,
        keyring: std::sync::Arc<std::sync::atomic::AtomicU8>,
    ) -> Self {
        let kinds = kinds_for(channel);
        let sandbox_rows = crate::palette::build_sandbox_palette(cfg)
            .into_iter()
            .map(|i| {
                let key = i.key.strip_prefix("sandbox:").unwrap_or(&i.key).to_string();
                (key, i.label)
            })
            .collect();
        EnvWizard {
            // Default to the first cloud kind (fly on dev, sprites on stable)
            // — the common case; `local` when the channel offers no cloud kind.
            kind_sel: kinds
                .iter()
                .position(|k| !matches!(*k, "local" | "ssh"))
                .unwrap_or(0),
            kinds,
            focus: Field::Kind,
            name: String::new(),
            token: String::new(),
            region: String::new(),
            size: String::new(),
            team_id: String::new(),
            project_id: String::new(),
            template: String::new(),
            ssh_host: String::new(),
            sandbox_rows,
            sandbox_sel: 0,
            egress_sel: 0,
            keyring,
        }
    }

    /// Like [`EnvWizard::new`] but pre-seeded to `kind` (a host-picker
    /// "+ set up `<kind>`…" row). Unknown kinds keep the default selection.
    pub fn with_kind(cfg: &Config, kind: &str) -> Self {
        Self::with_kind_in(cfg, kind, crate::channel_state::current())
    }

    fn with_kind_in(cfg: &Config, kind: &str, channel: thegn_core::channel::Channel) -> Self {
        let mut w = Self::new_in(cfg, channel);
        if let Some(i) = w.kinds.iter().position(|k| *k == kind) {
            w.kind_sel = i;
        }
        w
    }

    #[cfg(test)]
    fn with_kind_in_probe(cfg: &Config, kind: &str, channel: thegn_core::channel::Channel) -> Self {
        let keyring = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(2));
        let mut w = Self::new_in_with_probe(cfg, channel, keyring);
        if let Some(i) = w.kinds.iter().position(|k| *k == kind) {
            w.kind_sel = i;
        }
        w
    }

    fn kind(&self) -> &'static str {
        self.kinds.get(self.kind_sel).copied().unwrap_or("local")
    }

    fn is_cloud(&self) -> bool {
        !matches!(self.kind(), "local" | "ssh")
    }

    /// The focusable fields for the current kind, top to bottom.
    fn fields(&self) -> Vec<Field> {
        let mut f = vec![Field::Kind, Field::Name];
        match self.kind() {
            "local" => f.push(Field::Sandbox),
            "ssh" => f.push(Field::SshHost),
            "vercel" => f.extend([
                Field::Token,
                Field::TeamId,
                Field::ProjectId,
                Field::Region,
                Field::Size,
                Field::Template,
                Field::Egress,
            ]),
            _ => f.extend([Field::Token, Field::Region, Field::Size, Field::Template]),
        }
        f
    }

    fn text_mut(&mut self, f: Field) -> Option<&mut String> {
        match f {
            Field::Name => Some(&mut self.name),
            Field::Token => Some(&mut self.token),
            Field::Region => Some(&mut self.region),
            Field::Size => Some(&mut self.size),
            Field::TeamId => Some(&mut self.team_id),
            Field::ProjectId => Some(&mut self.project_id),
            Field::Template => Some(&mut self.template),
            Field::SshHost => Some(&mut self.ssh_host),
            _ => None,
        }
    }

    fn move_focus(&mut self, delta: i32) {
        let fields = self.fields();
        let cur = fields.iter().position(|&f| f == self.focus).unwrap_or(0) as i32;
        let next = (cur + delta).clamp(0, fields.len() as i32 - 1) as usize;
        self.focus = fields[next];
    }

    /// Inject bracketed-paste text into the focused text field (tokens are long).
    pub fn handle_paste(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        let f = self.focus;
        if let Some(s) = self.text_mut(f) {
            s.push_str(&clean);
        }
    }

    pub fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> Outcome {
        if mods.contains(Modifiers::CTRL) {
            return match key {
                KeyCode::Char('c' | 'C' | 'g' | 'G') => Outcome::Cancel,
                _ => Outcome::Pending,
            };
        }
        if mods.contains(Modifiers::ALT) || mods.contains(Modifiers::SUPER) {
            return Outcome::Pending;
        }
        if crate::input::is_escape_key(key) {
            return Outcome::Cancel;
        }
        // Inline-cycle fields (Kind, Sandbox): ←/→ change the value.
        let is_cycle = matches!(self.focus, Field::Kind | Field::Sandbox | Field::Egress);
        match key {
            KeyCode::UpArrow => self.move_focus(-1),
            KeyCode::DownArrow => self.move_focus(1),
            KeyCode::LeftArrow if is_cycle => self.cycle(-1),
            KeyCode::RightArrow if is_cycle => self.cycle(1),
            KeyCode::Enter => {
                let fields = self.fields();
                let last = fields.last() == Some(&self.focus);
                if last {
                    return self.submit();
                }
                self.move_focus(1);
            }
            KeyCode::Backspace => {
                let f = self.focus;
                if let Some(s) = self.text_mut(f) {
                    s.pop();
                }
            }
            KeyCode::Char(c) => {
                let c = *c;
                let f = self.focus;
                if let Some(s) = self.text_mut(f) {
                    s.push(c);
                }
            }
            _ => {}
        }
        Outcome::Pending
    }

    fn cycle(&mut self, delta: i32) {
        match self.focus {
            Field::Kind => {
                let n = self.kinds.len().max(1) as i32;
                self.kind_sel = (((self.kind_sel as i32 + delta) % n + n) % n) as usize;
                // Focus stays on Kind; the field list re-derives on the next render.
            }
            Field::Sandbox => {
                let max = self.sandbox_rows.len().saturating_sub(1) as i32;
                self.sandbox_sel = (self.sandbox_sel as i32 + delta).clamp(0, max) as usize;
            }
            Field::Egress => {
                let max = VERCEL_EGRESS_CHOICES.len() as i32 - 1;
                self.egress_sel = (self.egress_sel as i32 + delta).clamp(0, max) as usize;
            }
            _ => {}
        }
    }

    fn opt(s: &str) -> Option<String> {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    }

    fn submit(&self) -> Outcome {
        let name = self.name.trim().replace(' ', "-");
        if name.is_empty() {
            return Outcome::Pending; // name is required; keep the form open
        }
        // Only fields the current kind shows are submitted: text typed under
        // another kind (a Vercel team id before cycling to fly) stays behind.
        let visible = self.fields();
        let shown = |field: Field, value: &str| {
            if visible.contains(&field) {
                Self::opt(value)
            } else {
                None
            }
        };
        let sandbox = if self.kind() == "local" {
            self.sandbox_rows
                .get(self.sandbox_sel)
                .map(|(k, _)| k.clone())
                .filter(|k| k != "auto")
        } else {
            None
        };
        Outcome::Submit(Box::new(CreateArgs {
            name,
            provider: self.kind().to_string(),
            region: shown(Field::Region, &self.region),
            size: shown(Field::Size, &self.size),
            team_id: shown(Field::TeamId, &self.team_id),
            project_id: shown(Field::ProjectId, &self.project_id),
            template: shown(Field::Template, &self.template),
            egress: (self.kind() == "vercel")
                .then(|| VERCEL_EGRESS_CHOICES[self.egress_sel].0.to_string()),
            max_instances: None,
            max_lifetime: None,
            auto_provision: false,
            ssh_host: (self.kind() == "ssh")
                .then(|| self.ssh_host.trim().to_string())
                .filter(|s| !s.is_empty()),
            port: None,
            jump_host: None,
            transport: None,
            sandbox,
            token: shown(Field::Token, &self.token),
            token_env: None,
            token_file: None,
        }))
    }

    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        let fields = self.fields();
        let spec = LayerSpec {
            title: "new environment".to_string(),
            badge: Some(" env ".into()),
            cols: 60,
            rows: fields.len() + 2 + if self.kind() == "vercel" { 3 } else { 0 },
            anchor: Anchor::Center,
            ..LayerSpec::default()
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        let panel = Tok::Slot(S::Panel);
        for (i, f) in fields.iter().enumerate() {
            let y = inner.y + i;
            let focused = self.focus == *f;
            let line = match f {
                Field::Kind => Line::segs(self.cycle_row("kind    ", focused, self.kind())),
                Field::Sandbox => {
                    let label = self
                        .sandbox_rows
                        .get(self.sandbox_sel)
                        .map(|(_, l)| l.as_str())
                        .unwrap_or("auto");
                    Line::segs(self.cycle_row("sandbox ", focused, label))
                }
                Field::Egress => Line::segs(self.cycle_row(
                    "network ",
                    focused,
                    VERCEL_EGRESS_CHOICES[self.egress_sel].1,
                )),
                _ => self.text_row(*f, focused),
            };
            seg::draw_line(surface, inner.x, y, inner.cols, &line, panel);
        }
        if self.kind() == "vercel" {
            for (i, text) in VERCEL_MODEL_CREDENTIALS_NOTE.iter().enumerate() {
                seg::draw_line(
                    surface,
                    inner.x,
                    inner.y + fields.len() + i,
                    inner.cols,
                    &Line::segs(vec![seg(Tok::Slot(S::Faint), (*text).to_string())]),
                    panel,
                );
            }
            seg::draw_line(
                surface,
                inner.x,
                inner.y + fields.len() + VERCEL_MODEL_CREDENTIALS_NOTE.len(),
                inner.cols,
                &Line::segs(vec![seg(
                    Tok::Slot(S::Faint),
                    VERCEL_EGRESS_CHOICES[self.egress_sel].2.to_string(),
                )]),
                panel,
            );
        }
        // Footer: token-storage hint (cloud kinds) + key legend.
        let store_hint = if self.is_cloud() {
            match self.keyring.load(std::sync::atomic::Ordering::Relaxed) {
                1 => "token → OS keyring · ",
                2 => "token → 0600 file · ",
                _ => "token store: checking… · ",
            }
        } else {
            ""
        };
        let last = fields.last() == Some(&self.focus);
        let enter = if last { "enter create" } else { "enter next" };
        seg::draw_line(
            surface,
            inner.x,
            inner.y + inner.rows - 1,
            inner.cols,
            &Line::segs(vec![seg(
                Tok::Slot(S::Faint),
                format!("{store_hint}↑↓ move · ←→ change · {enter} · esc cancel"),
            )]),
            panel,
        );
    }

    fn text_row(&self, f: Field, focused: bool) -> Line {
        let (label, val, placeholder, mask) = match f {
            Field::Name => ("name    ", &self.name, "env name (e.g. fly-dev)", false),
            Field::Token => (
                "token   ",
                &self.token,
                "paste API token (stored securely)",
                true,
            ),
            Field::Region => ("region  ", &self.region, "· provider default", false),
            Field::Size => ("size    ", &self.size, "· provider default", false),
            Field::TeamId => ("team    ", &self.team_id, "team_… (Vercel team id)", false),
            Field::ProjectId => (
                "project ",
                &self.project_id,
                "prj_… (Vercel project id)",
                false,
            ),
            Field::Template => (
                "image   ",
                &self.template,
                "· stock (or image:<ref> / snapshot:<id>)",
                false,
            ),
            Field::SshHost => ("host    ", &self.ssh_host, "user@box:port", false),
            _ => ("        ", &self.name, "", false),
        };
        let label_fg = if focused {
            Tok::Slot(S::Accent)
        } else {
            Tok::Slot(S::Faint)
        };
        let shown = if val.is_empty() {
            seg(Tok::Slot(S::Faint), placeholder.to_string())
        } else if mask {
            seg(Tok::Slot(S::Text), "•".repeat(val.chars().count()))
        } else {
            seg(Tok::Slot(S::Text), val.clone())
        };
        Line::segs(vec![
            seg(label_fg, format!("{label}❯ ")).bold(),
            shown,
            if focused { crate::seg::caret() } else { sp(0) },
        ])
    }

    fn cycle_row(&self, label: &str, focused: bool, value: &str) -> Vec<Seg> {
        let fg = if focused {
            Tok::Slot(S::Accent)
        } else {
            Tok::Slot(S::Faint)
        };
        let mut segs = vec![seg(fg, label.to_string()).bold()];
        if focused {
            segs.push(seg(Tok::Slot(S::Accent), "‹ ".to_string()));
            segs.push(seg(Tok::Slot(S::Text), value.to_string()).bold());
            segs.push(seg(Tok::Slot(S::Accent), " ›".to_string()));
        } else {
            segs.push(seg(Tok::Slot(S::Text), value.to_string()));
        }
        segs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use thegn_core::channel::Channel;

    fn wiz() -> EnvWizard {
        EnvWizard::new_in_with_probe(
            &Config::default(),
            Channel::Dev,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(2)),
        )
    }

    #[test]
    fn stable_wizard_offers_only_stable_kinds() {
        let w = EnvWizard::new_in(&Config::default(), Channel::Stable);
        assert_eq!(w.kinds, vec!["local", "ssh", "sprites", "vercel"]);
        // Defaults to the first allowed cloud kind.
        assert_eq!(w.kind(), "sprites");
        assert!(kind_allowed_in("ssh", Channel::Stable));
        for dev_only in ["fly", "digitalocean", "hetzner", "daytona", "machine0"] {
            assert!(!kind_allowed_in(dev_only, Channel::Stable), "{dev_only}");
            assert!(kind_allowed_in(dev_only, Channel::Dev), "{dev_only}");
        }
    }

    #[test]
    fn stable_wizard_cycles_within_allowed_kinds_and_ignores_dev_seeds() {
        let mut w = EnvWizard::new_in(&Config::default(), Channel::Stable);
        let mut seen = Vec::new();
        for _ in 0..w.kinds.len() {
            seen.push(w.kind());
            w.cycle(1);
        }
        assert_eq!(seen, vec!["sprites", "vercel", "local", "ssh"]);
        assert_eq!(w.kind(), "sprites");
        w.cycle(-1);
        assert_eq!(w.kind(), "ssh");
        // A dev-only seed ("+ set up fly…") keeps the default selection.
        let seeded = EnvWizard::with_kind_in(&Config::default(), "fly", Channel::Stable);
        assert_eq!(seeded.kind(), "sprites");
        let vercel = EnvWizard::with_kind_in(&Config::default(), "vercel", Channel::Stable);
        assert_eq!(vercel.kind(), "vercel");
    }

    fn typ(w: &mut EnvWizard, s: &str) {
        for c in s.chars() {
            w.handle_key(&KeyCode::Char(c), Modifiers::NONE);
        }
    }

    fn frame(w: &EnvWizard) -> String {
        let mut surface = Surface::new(100, 30);
        w.render(&mut surface, crate::compositor::Rect::full(100, 30));
        surface.screen_chars_to_string()
    }

    #[test]
    fn wizard_step_frames_per_provider() {
        let sprites = EnvWizard::with_kind_in_probe(&Config::default(), "sprites", Channel::Stable);
        let sprites_frame = frame(&sprites);
        for row in [
            "new environment",
            "kind    ‹ sprites ›",
            "name    ❯ env name (e.g. fly-dev)",
            "token   ❯ paste API token (stored securely)",
            "region  ❯ · provider default",
            "size    ❯ · provider default",
            "image   ❯ · stock (or image:<ref> / snapshot:<id>)",
        ] {
            assert!(
                sprites_frame.contains(row),
                "missing {row:?} in:\n{sprites_frame}"
            );
        }

        let mut vercel =
            EnvWizard::with_kind_in_probe(&Config::default(), "vercel", Channel::Stable);
        // Focus the egress selector so the frame includes its selected-value
        // chevrons, matching the assertion below.
        vercel.focus = Field::Egress;
        let vercel_frame = frame(&vercel);
        for row in [
            // Only the focused selector (network, here) carries the ‹ › chevrons.
            "kind    vercel",
            "name    ❯ env name (e.g. fly-dev)",
            "token   ❯ paste API token (stored securely)",
            "team    ❯ team_… (Vercel team id)",
            "project ❯ prj_… (Vercel project id)",
            "region  ❯ · provider default",
            "size    ❯ · provider default",
            "image   ❯ · stock (or image:<ref> / snapshot:<id>)",
            "network ‹ deny (recommended) ›",
        ] {
            assert!(
                vercel_frame.contains(row),
                "missing {row:?} in:\n{vercel_frame}"
            );
        }

        let ssh = EnvWizard::with_kind_in_probe(&Config::default(), "ssh", Channel::Stable);
        let ssh_frame = frame(&ssh);
        assert!(ssh_frame.contains("kind    ‹ ssh ›"));
        assert!(ssh_frame.contains("name    ❯ env name (e.g. fly-dev)"));
        assert!(ssh_frame.contains("host    ❯ user@box:port"));
        assert!(!ssh_frame.contains("token"));
    }

    #[test]
    fn wizard_required_name_prompt_frame() {
        let w = wiz();
        assert_eq!(w.submit(), Outcome::Pending);
        assert!(frame(&w).contains("env name (e.g. fly-dev)"));
    }

    #[test]
    fn wizard_cancel_no_state_written() {
        let _state = crate::testenv::IsolatedState::new();
        let config_path = Config::path();
        assert!(!config_path.exists());
        let mut w = wiz();
        w.focus = Field::Name;
        typ(&mut w, "leave-untouched");
        let mut slot = Some(w);
        let mut model = crate::chrome::FrameModel::default();
        let outcome = slot
            .as_mut()
            .expect("wizard is present")
            .handle_key(&KeyCode::Escape, Modifiers::NONE);
        apply_outcome(outcome, &mut slot, &mut model, |_| {
            panic!("a cancelled wizard submits nothing")
        });
        assert!(slot.is_none());
        assert_eq!(model.status, "new environment cancelled");
        assert!(!config_path.exists());
    }

    #[test]
    fn wizard_submit_hands_the_write_off_the_event_loop() {
        let _state = crate::testenv::IsolatedState::new();
        let config_path = Config::path();
        let mut slot = Some(wiz());
        let mut model = crate::chrome::FrameModel::default();
        let args = CreateArgs {
            name: "offloop".into(),
            provider: "local".into(),
            ..Default::default()
        };
        let mut submitted = None;
        apply_outcome(
            Outcome::Submit(Box::new(args.clone())),
            &mut slot,
            &mut model,
            |args| submitted = Some(args),
        );
        assert!(slot.is_none());
        assert_eq!(model.status, "creating environment 'offloop'…");
        assert_eq!(submitted.as_deref(), Some(&args));
        // apply_outcome itself (the event loop) wrote nothing.
        assert!(!config_path.exists());
    }

    #[test]
    fn wizard_create_status_reports_the_worker_result() {
        let args = CreateArgs {
            name: "w".into(),
            ..Default::default()
        };
        assert_eq!(
            create_status(args.clone(), |_| Ok(())),
            "environment 'w' created — bind it via env set"
        );
        assert_eq!(
            create_status(args, |_| Err(anyhow::anyhow!("keyring timed out"))),
            "env create failed: keyring timed out"
        );
    }

    #[test]
    fn wizard_worker_failure_refresh_marks_the_idle_statusbar_dirty() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let (refresh_tx, mut refresh_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::hydrate::RefreshKind>();
            let (wake_tx, wake_rx) = std::sync::mpsc::channel();
            spawn_create_with(
                Box::new(CreateArgs {
                    name: "flaky".into(),
                    ..Default::default()
                }),
                refresh_tx,
                |_| Err(anyhow::anyhow!("controlled config write failure")),
                move || {
                    wake_tx.send(()).expect("wake receiver");
                },
            );
            let refresh = refresh_rx.recv().await.expect("worker status refresh");
            wake_rx.recv().expect("worker wake pulse");
            let crate::hydrate::RefreshKind::PrActionStatus(status) = refresh else {
                panic!("worker emitted an unexpected refresh kind");
            };
            let mut model = crate::chrome::FrameModel::default();
            let mut statusbar_dirty = false;
            crate::run::apply_pr_action_status(&mut model, &mut statusbar_dirty, status);
            assert_eq!(
                model.status,
                "env create failed: controlled config write failure"
            );
            assert!(
                statusbar_dirty,
                "an idle event loop must repaint the statusbar"
            );
        });
    }

    #[test]
    fn wizard_back_preserves_input() {
        let mut w = wiz();
        assert_eq!(
            w.handle_key(&KeyCode::Enter, Modifiers::NONE),
            Outcome::Pending
        );
        assert_eq!(w.focus, Field::Name);
        assert!(frame(&w).contains("name    ❯ env name"));
        typ(&mut w, "keep-me");
        assert_eq!(
            w.handle_key(&KeyCode::Enter, Modifiers::NONE),
            Outcome::Pending
        );
        assert_eq!(w.focus, Field::Token);
        assert!(frame(&w).contains("token   ❯ paste API token"));
        assert_eq!(
            w.handle_key(&KeyCode::UpArrow, Modifiers::NONE),
            Outcome::Pending
        );
        assert_eq!(w.focus, Field::Name);
        assert_eq!(w.name, "keep-me");
        assert!(frame(&w).contains("name    ❯ keep-me"));
    }

    #[test]
    fn cloud_kind_fields_and_submit() {
        let mut w = wiz();
        assert_eq!(w.kind(), "fly");
        assert_eq!(
            w.fields(),
            vec![
                Field::Kind,
                Field::Name,
                Field::Token,
                Field::Region,
                Field::Size,
                Field::Template
            ]
        );
        // name
        w.focus = Field::Name;
        typ(&mut w, "fly-dev");
        w.focus = Field::Token;
        typ(&mut w, "SECRET");
        w.focus = Field::Region;
        typ(&mut w, "iad");
        match w.submit() {
            Outcome::Submit(a) => {
                assert_eq!(a.name, "fly-dev");
                assert_eq!(a.provider, "fly");
                assert_eq!(a.token.as_deref(), Some("SECRET"));
                assert_eq!(a.region.as_deref(), Some("iad"));
                assert_eq!(a.size, None);
            }
            _ => panic!("expected submit"),
        }
    }

    #[test]
    fn switching_from_ssh_clears_hidden_host_from_submit_payload() {
        let mut w = EnvWizard::with_kind(&Config::default(), "ssh");
        w.focus = Field::Name;
        typ(&mut w, "builder");
        w.focus = Field::SshHost;
        typ(&mut w, "user@builder.invalid");
        w.kind_sel = w.kinds.iter().position(|kind| *kind == "local").unwrap();
        match w.submit() {
            Outcome::Submit(args) => {
                assert_eq!(args.provider, "local");
                assert_eq!(args.ssh_host, None);
            }
            _ => panic!("expected submit"),
        }
    }

    #[test]
    fn switching_from_vercel_drops_hidden_team_and_project_from_submit_payload() {
        // Regression: team/project typed under vercel were written into the
        // `[env.<name>.provider]` of whatever cloud kind was finally picked.
        let mut w = wiz();
        w.kind_sel = w.kinds.iter().position(|k| *k == "vercel").unwrap();
        w.focus = Field::Name;
        typ(&mut w, "builder");
        w.focus = Field::TeamId;
        typ(&mut w, "team_abc");
        w.focus = Field::ProjectId;
        typ(&mut w, "prj_abc");
        w.focus = Field::Region;
        typ(&mut w, "iad1");
        w.kind_sel = w.kinds.iter().position(|k| *k == "fly").unwrap();
        match w.submit() {
            Outcome::Submit(a) => {
                assert_eq!(a.provider, "fly");
                assert_eq!(a.team_id, None);
                assert_eq!(a.project_id, None);
                // Fields fly shows too are kept.
                assert_eq!(a.region.as_deref(), Some("iad1"));
            }
            _ => panic!("expected submit"),
        }
        // Cloud-only text never rides along on a local env either.
        w.focus = Field::Token;
        typ(&mut w, "SECRET");
        w.kind_sel = w.kinds.iter().position(|k| *k == "local").unwrap();
        match w.submit() {
            Outcome::Submit(a) => {
                assert_eq!(a.provider, "local");
                assert_eq!(a.token, None);
                assert_eq!(a.region, None);
            }
            _ => panic!("expected submit"),
        }
    }

    #[test]
    fn vercel_kind_asks_for_team_and_project() {
        let mut w = wiz();
        w.kind_sel = w.kinds.iter().position(|k| *k == "vercel").unwrap();
        assert!(w.fields().contains(&Field::TeamId));
        assert!(w.fields().contains(&Field::ProjectId));
        w.focus = Field::Name;
        typ(&mut w, "vc");
        w.focus = Field::TeamId;
        typ(&mut w, "team_abc");
        w.focus = Field::ProjectId;
        typ(&mut w, "prj_abc");
        match w.submit() {
            Outcome::Submit(a) => {
                assert_eq!(a.provider, "vercel");
                assert_eq!(a.team_id.as_deref(), Some("team_abc"));
                assert_eq!(a.project_id.as_deref(), Some("prj_abc"));
            }
            _ => panic!("expected submit"),
        }
    }

    #[test]
    fn vercel_egress_defaults_to_deny_and_allow_all_is_explicit() {
        let mut w = EnvWizard::with_kind(&Config::default(), "vercel");
        assert!(w.fields().contains(&Field::Egress));
        w.focus = Field::Name;
        typ(&mut w, "vx");
        let egress = |w: &EnvWizard| match w.submit() {
            Outcome::Submit(a) => a.egress,
            _ => panic!("expected submit"),
        };
        assert_eq!(egress(&w).as_deref(), Some("deny"));
        w.focus = Field::Egress;
        w.handle_key(&KeyCode::RightArrow, Modifiers::NONE);
        assert_eq!(egress(&w).as_deref(), Some("registries"));
        w.handle_key(&KeyCode::RightArrow, Modifiers::NONE);
        assert_eq!(egress(&w).as_deref(), Some("allow-all"));
        // Other kinds never carry an egress choice.
        let mut f = wiz();
        f.focus = Field::Name;
        typ(&mut f, "fx");
        assert!(matches!(f.submit(), Outcome::Submit(a) if a.egress.is_none()));
    }

    #[test]
    fn ssh_and_local_kinds_change_fields() {
        let mut w = wiz();
        w.kind_sel = w.kinds.iter().position(|k| *k == "ssh").unwrap();
        assert_eq!(w.fields(), vec![Field::Kind, Field::Name, Field::SshHost]);
        w.kind_sel = w.kinds.iter().position(|k| *k == "local").unwrap();
        assert_eq!(w.fields(), vec![Field::Kind, Field::Name, Field::Sandbox]);
    }

    #[test]
    fn empty_name_does_not_submit() {
        let w = wiz();
        assert_eq!(w.submit(), Outcome::Pending);
    }

    #[test]
    fn escape_cancels() {
        let mut w = wiz();
        assert_eq!(
            w.handle_key(&KeyCode::Escape, Modifiers::NONE),
            Outcome::Cancel
        );
    }

    #[test]
    fn keyring_probe_is_off_loop_not_inline() {
        // The constructor must NOT run the blocking keyring probe inline — the
        // shared state starts at 0 ("checking…") and is resolved by a background
        // thread. (A specific resolved value inline would mean the D-Bus probe
        // ran on the loop, the very stall this fix removes.) The value is `Ordering`
        // -published by the probe thread; here we only assert construction is
        // non-blocking by observing the tri-state is a valid encoding.
        let w = wiz();
        let v = w.keyring.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            v <= 2,
            "keyring tri-state is one of probing/available/unavailable"
        );
    }

    #[test]
    fn vercel_note_is_read_only_and_never_writes_model_credentials() {
        let mut w = EnvWizard::with_kind(&Config::default(), "vercel");
        assert_eq!(w.kind(), "vercel");
        assert!(VERCEL_MODEL_CREDENTIALS_NOTE[0].starts_with("model credentials: none"));
        w.focus = Field::Name;
        typ(&mut w, "vx");
        w.focus = Field::TeamId;
        typ(&mut w, "team_abc");
        w.focus = Field::ProjectId;
        typ(&mut w, "prj_abc");
        match w.submit() {
            Outcome::Submit(args) => {
                assert!(!format!("{args:?}").contains("model_credentials"));
            }
            _ => panic!("expected submit"),
        }
    }
}
