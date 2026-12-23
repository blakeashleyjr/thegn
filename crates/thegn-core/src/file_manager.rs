//! The file-manager provider seam.
//!
//! The bottom file drawer runs a *file manager* — yazi by default. Everything
//! that makes the default drawer good (a private, seeded config home; the
//! accent-derived theme; the vendored `git.yazi` status plugin; the
//! image-preview containment policy; the `OSC 5379` control plugins that let
//! the manager close the drawer / open a file in the editor) is yazi-specific,
//! so it lives behind this seam rather than in the generic drawer code.
//!
//! Per the provider-seam rules (`crate::seam`):
//!
//! - [`FileManager`] is an **object-safe, synchronous** trait: a provider is
//!   process-bound (it constructs argv/env and scans PTY bytes — no network, no
//!   async client), so there is no [`crate::seam::BoxFuture`] here.
//! - Optional integrations are declared by [`FileManagerCaps`]; the host only
//!   attempts one when its caps bit is set (e.g. the drawer control channel is
//!   scanned only when `control_channel` is true).
//! - The [`DrawerKind`] `config_enum!` selects the provider: `yazi` (default,
//!   implemented), `custom` (implemented — runs `[drawer] command` with no
//!   integration caps), and `lf` / `broot` reserved (accepted by config but not
//!   implemented in this build; rejected by `config validate --strict`).
//! - Every provider describes itself through [`crate::seam::Probe`] so the
//!   drawer manager shows up in `thegn doctor` like every other seam.
//!
//! Back-compat: a non-empty `[drawer] command` with `kind` unset resolves to
//! `custom` (existing configs keep today's "run this binary" behavior); an
//! empty command keeps the pinned yazi. See [`effective_kind`].

use crate::config::{Config, config_enum, config_warn};
use crate::seam::{Availability, ErrorClass, Kind, Probe, ProbeReport, SeamError};
use std::path::{Path, PathBuf};

mod yazi;
pub use yazi::Yazi;

/// The seam label every drawer-manager probe reports under.
const SEAM: &str = "files";

config_enum! {
    /// `[drawer] kind` — the file manager the drawer runs. `yazi` is the
    /// default, fully-integrated provider; `custom` runs `[drawer] command`
    /// verbatim with no integrations. `lf` / `broot` are reserved: accepted by
    /// config so a future build can implement them without a config-format
    /// change, rejected by `config validate --strict` today (they are the
    /// managers users most often ask to swap in). Do not add `[drawer.<kind>]`
    /// sub-tables for reserved kinds — the provider-seams spec forbids config
    /// surface with nothing behind it.
    pub enum DrawerKind : "drawer kind" {
        Yazi   = "yazi",
        Custom = "custom",
        Lf     = "lf" reserved,
        Broot  = "broot" reserved,
    } default = Yazi;
}

/// A private control message the drawer manager emits back to the host on its
/// own PTY stream via `OSC 5379`. The manager owns all its keys (so `q`/`Esc`
/// stay literal in its own input fields); these commands let a manager keybind
/// drive the host chrome without the host intercepting — and mis-stealing —
/// keys. Only decoded for providers whose caps declare a `control_channel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawerCmd {
    /// Hide the drawer into the keep-alive pool (the manager keeps running;
    /// position survives the reopen).
    Close,
    /// Open this absolute path in the center editor tab (via the editor seam).
    /// Carried byte-exact (percent-encoded on the wire), so a non-UTF-8 name
    /// or one containing control bytes survives the trip.
    Editor(PathBuf),
}

/// A resolved spawn plan for the drawer PTY: the manager's argv, extra env
/// pairs, and cwd. Plain data — the host owns the PTY spawn, pooling, prewarm,
/// and the systemd containment wrap for every kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrawerSpawn {
    /// The manager command, `argv[0]` first. Empty ⇒ nothing runnable (the host
    /// degrades to a worktree shell).
    pub argv: Vec<String>,
    /// Extra environment pairs layered on the host base env.
    pub env: Vec<(String, String)>,
    /// Working directory (the worktree).
    pub cwd: Option<PathBuf>,
}

/// Which optional integrations a file-manager provider has. An integration is
/// attempted by the host only when its bit is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct FileManagerCaps {
    /// VCS status linemode (the vendored `git.yazi` fetcher for yazi).
    pub git_status: bool,
    /// Accent-derived theme regeneration.
    pub themed: bool,
    /// The manager can emit drawer control commands (close / open-in-editor)
    /// on its PTY; the host scans its output for `OSC 5379` only when set.
    pub control_channel: bool,
    /// A private config home, seeded once + managed blocks kept fresh.
    pub config_isolation: bool,
    /// The image-preview containment policy is enforceable in the config.
    pub image_policy: bool,
}

/// The error contract for the file-manager seam. Kept minimal — the seam is
/// pure planning, so the only failures are "provider can't do this op".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileManagerError {
    /// The provider declares it cannot do this operation (caps bit off).
    Unsupported(&'static str),
    /// Nothing is configured for this provider (e.g. an empty custom command).
    NotConfigured(&'static str),
    /// Anything else.
    Other(String),
}

impl std::fmt::Display for FileManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileManagerError::Unsupported(op) => write!(f, "file manager does not support {op}"),
            FileManagerError::NotConfigured(w) => write!(f, "file manager not configured: {w}"),
            FileManagerError::Other(m) => f.write_str(m),
        }
    }
}
impl std::error::Error for FileManagerError {}
impl SeamError for FileManagerError {
    fn class(&self) -> ErrorClass {
        match self {
            FileManagerError::Unsupported(_) => ErrorClass::Unsupported,
            FileManagerError::NotConfigured(_) => ErrorClass::NotConfigured,
            FileManagerError::Other(_) => ErrorClass::Other,
        }
    }
    fn unsupported(op: &'static str) -> Self {
        FileManagerError::Unsupported(op)
    }
}

/// The file-manager seam. Object-safe and **synchronous** — a provider only
/// constructs a launch plan and decodes bytes; it never blocks on I/O beyond
/// best-effort config seeding in [`FileManager::prepare`].
pub trait FileManager: Probe + Send + Sync {
    /// The provider id (`"yazi"`, `"custom"`).
    fn id(&self) -> &'static str;
    /// Which optional integrations this provider has.
    fn caps(&self) -> FileManagerCaps;
    /// The spawn plan for the drawer PTY at `cwd` (the worktree).
    fn spawn_spec(&self, cwd: &Path) -> DrawerSpawn;
    /// Seed / refresh the manager's private config dir, returning it. `None`
    /// when there is nothing to prepare (`config_isolation` off). Best-effort
    /// std-fs; a failure just means the manager falls back to its own defaults.
    fn prepare(&self) -> Option<PathBuf> {
        None
    }
    /// Regenerate accent-derived theming into a prepared dir. Only meaningful
    /// when `caps().themed`; the default is a no-op.
    fn apply_theme(&self, _dir: &Path) {}
    /// Decode a private control message from a drawer output chunk. Only called
    /// by the host when `caps().control_channel`; the default has no channel.
    fn control(&self, _bytes: &[u8]) -> Option<DrawerCmd> {
        None
    }
    fn controls(&self, bytes: &[u8]) -> Vec<DrawerCmd> {
        self.control(bytes).into_iter().collect()
    }
}

/// The effective kind after back-compat resolution:
///
/// - `kind` unset (or explicitly `yazi`) **with a non-empty `command`** ⇒
///   `custom` (the bare-command config keeps today's behavior; an explicit
///   `kind = "yazi"` beside a command lets the command win — see
///   [`ambiguous_yazi_command`]).
/// - `kind` unset with an empty `command` ⇒ `yazi`.
/// - an explicit implemented kind ⇒ itself.
/// - a reserved kind **with a non-empty `command`** ⇒ `custom`: the command
///   runs as a plain contained pane, split into argv like any custom command
///   (the yazi provider would pass the whole string as `argv[0]` and seed a
///   yazi config for a binary that is not yazi).
/// - a reserved kind with an empty `command` ⇒ `yazi` (the lenient config
///   loader keeps a reserved value, with a warning, so it is resolved to the
///   default here).
pub fn effective_kind(cfg: &Config) -> DrawerKind {
    let kind = cfg.drawer.kind.unwrap_or_default();
    let command_set = !cfg.drawer.command.trim().is_empty();
    if command_set && (kind == DrawerKind::Yazi || <DrawerKind as Kind>::is_reserved(kind)) {
        return DrawerKind::Custom;
    }
    if <DrawerKind as Kind>::is_reserved(kind) {
        return DrawerKind::Yazi;
    }
    kind
}

/// Whether the config is the ambiguous `kind = "yazi"` beside a non-empty
/// `command`: the command wins (resolves to `custom`), but the two knobs
/// disagree. `thegn doctor` surfaces this so the user picks one.
pub fn ambiguous_yazi_command(cfg: &Config) -> bool {
    matches!(cfg.drawer.kind, Some(DrawerKind::Yazi)) && !cfg.drawer.command.trim().is_empty()
}

/// Resolve the file manager the drawer runs for this config: the provider for
/// [`effective_kind`], always runnable. A reserved kind is retained by the
/// lenient loader and diagnosed by the provider probe; at runtime it resolves to
/// the `custom` provider when a nonblank `[drawer] command` is set, and to
/// `yazi` otherwise.
pub fn file_manager_for(cfg: &Config) -> Box<dyn FileManager> {
    file_manager_for_kind(effective_kind(cfg), cfg).unwrap_or_else(|| Box::new(Yazi::from_cfg(cfg)))
}

/// The reserved-aware factory: `None` for a reserved (accepted-but-
/// unimplemented) kind, the built provider otherwise. Drives the kind-coverage
/// conformance test.
pub fn file_manager_for_kind(kind: DrawerKind, cfg: &Config) -> Option<Box<dyn FileManager>> {
    match kind {
        DrawerKind::Yazi => Some(Box::new(Yazi::from_cfg(cfg))),
        DrawerKind::Custom => Some(Box::new(Custom::from_cfg(cfg))),
        // Reserved: accepted by config but not implemented in this build.
        // Exhaustive so a new kind is a compile error until it is implemented
        // here or added as reserved.
        DrawerKind::Lf | DrawerKind::Broot => None,
    }
}

/// Gate + decode the drawer control channel in one call for the host's PTY
/// drain: `None` unless the selected provider declares a `control_channel` and
/// the bytes carry a valid command. The provider decodes it (yazi via its
/// `OSC 5379` grammar); a capless manager (`custom`) is never scanned.
pub fn decode_control(cfg: &Config, bytes: &[u8]) -> Option<DrawerCmd> {
    let fm = file_manager_for(cfg);
    if fm.caps().control_channel {
        fm.control(bytes)
    } else {
        None
    }
}

/// Maximum encoded command frame size: a 4 KiB native path can expand to three
/// wire bytes per byte when percent-encoded, plus the OSC header and terminator.
pub const DRAWER_CONTROL_CARRY_MAX: usize = 3 * 4096 + 64;

/// Per-drawer-pane decoder for the control channel across PTY reads. A PTY
/// read boundary can fall anywhere inside `ESC ] 5379;… BEL`, so the bytes
/// from an unterminated `ESC ]` onward (capped at
/// [`DRAWER_CONTROL_CARRY_MAX`]) are kept and prepended to the next chunk.
/// The host keeps one per drawer pane and resets it when the pane changes.
#[derive(Default, Clone)]
pub struct DrawerControlStream {
    carry: Vec<u8>,
    /// The provider resolved for the last chunk, reused while the `[drawer]`
    /// fields that select it are unchanged. Building one per PTY read reads
    /// the process environment and allocates on the event loop.
    provider: Option<CachedProvider>,
}

/// A resolved provider plus the `[drawer]` fields it was resolved from.
/// `kind`, `command` and `config_home` decide which provider runs and whether
/// it has a control channel; nothing else in the config affects decoding.
#[derive(Clone)]
struct CachedProvider {
    kind: Option<DrawerKind>,
    command: String,
    config_home: String,
    fm: std::sync::Arc<dyn FileManager>,
}

impl CachedProvider {
    fn matches(&self, cfg: &Config) -> bool {
        self.kind == cfg.drawer.kind
            && self.command == cfg.drawer.command
            && self.config_home == cfg.drawer.config_home
    }
}

impl std::fmt::Debug for DrawerControlStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrawerControlStream")
            .field("carry", &self.carry.len())
            .field("provider", &self.provider.as_ref().map(|p| p.fm.id()))
            .finish()
    }
}

impl DrawerControlStream {
    /// The provider for `cfg`, rebuilt only when its selecting fields change.
    fn provider(&mut self, cfg: &Config) -> std::sync::Arc<dyn FileManager> {
        match &self.provider {
            Some(cached) if cached.matches(cfg) => cached.fm.clone(),
            _ => {
                let fm: std::sync::Arc<dyn FileManager> = file_manager_for(cfg).into();
                self.provider = Some(CachedProvider {
                    kind: cfg.drawer.kind,
                    command: cfg.drawer.command.clone(),
                    config_home: cfg.drawer.config_home.clone(),
                    fm: fm.clone(),
                });
                fm
            }
        }
    }

    /// Decode the next output chunk through [`decode_control`], with any
    /// carried prefix from the previous chunk in front of it.
    pub fn feed(&mut self, cfg: &Config, bytes: &[u8]) -> Vec<DrawerCmd> {
        let fm = self.provider(cfg);
        if !fm.caps().control_channel {
            self.carry.clear();
            return Vec::new();
        }
        let joined;
        let window: &[u8] = if self.carry.is_empty() {
            bytes
        } else {
            let mut buf = std::mem::take(&mut self.carry);
            buf.extend_from_slice(bytes);
            joined = buf;
            &joined
        };
        let cmds = fm.controls(window);
        let tail = unterminated_osc_tail(window);
        if tail.len() <= DRAWER_CONTROL_CARRY_MAX {
            self.carry.extend_from_slice(tail);
        }
        cmds
    }

    /// Bytes currently carried over (test/diagnostic view).
    pub fn carried(&self) -> usize {
        self.carry.len()
    }
}

/// The suffix of `bytes` that may still become an OSC sequence once more bytes
/// arrive: from the latest unterminated `ESC ]`, or a lone trailing `ESC` (its
/// `]` may be in the next read). Empty otherwise. The suffix contains no
/// terminator, so re-scanning it can never fire a command twice.
fn unterminated_osc_tail(bytes: &[u8]) -> &[u8] {
    let mut i = 0;
    let mut tail: &[u8] = &[];
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            match bytes.get(i + 1) {
                // A lone trailing ESC inside an already-open OSC belongs to it
                // (it may start the `ESC \` terminator); keep the earlier start.
                None if tail.is_empty() => tail = &bytes[i..],
                None => {}
                Some(b']') => {
                    // An interrupted OSC is abandoned: resume at the fresh ESC
                    // and let it decide the tail on its own. Marking the tail
                    // here would carry a sequence that may complete in this
                    // same window, re-firing its command on the next read.
                    if let Some(offset) = interrupted_osc_offset(&bytes[i + 2..]) {
                        i += 2 + offset;
                        continue;
                    }
                    match osc_seq(&bytes[i + 2..]) {
                        Some((_, len)) => {
                            i += 2 + len;
                            continue;
                        }
                        None => tail = &bytes[i..],
                    }
                }
                Some(_) => {}
            }
        }
        i += 1;
    }
    tail
}

/// `Ready` when `program`'s binary resolves (an absolute/relative path that
/// exists, or a bare name on `PATH`), else `Unavailable` naming it. Shared by
/// the provider probes.
pub(crate) fn binary_availability(program: &str) -> Availability {
    let prog = program.split_whitespace().next().unwrap_or("");
    if prog.is_empty() {
        return Availability::Unavailable("no command configured".into());
    }
    if prog.contains('/') {
        if Path::new(prog).exists() {
            Availability::Ready
        } else {
            Availability::Unavailable(format!("{prog} not found"))
        }
    } else if crate::util::which_path(prog).is_some() {
        Availability::Ready
    } else {
        Availability::Unavailable(format!("`{prog}` not found on PATH"))
    }
}

// ── the `custom` provider ─────────────────────────────────────────────────────

/// The `custom` file manager: runs `[drawer] command` verbatim with no
/// integration caps. Split on whitespace into argv (the manager binary, then
/// any flags); a manager needing shell quoting should point at a wrapper
/// script.
pub struct Custom {
    command: String,
}

impl Custom {
    pub fn from_cfg(cfg: &Config) -> Self {
        Custom {
            command: cfg.drawer.command.trim().to_string(),
        }
    }
}

impl Probe for Custom {
    fn probe(&self) -> ProbeReport {
        let note = if self.command.is_empty() {
            "[drawer] command is empty".to_string()
        } else {
            format!("[drawer] command = {:?}", self.command)
        };
        ProbeReport::new(SEAM, "custom", binary_availability(&self.command))
            .with_caps(&self.caps())
            .note(note)
            .note("no integrations: git status, theming and control channel are yazi-only")
    }
}

impl FileManager for Custom {
    fn id(&self) -> &'static str {
        "custom"
    }
    fn caps(&self) -> FileManagerCaps {
        FileManagerCaps::default()
    }
    fn spawn_spec(&self, cwd: &Path) -> DrawerSpawn {
        DrawerSpawn {
            argv: self
                .command
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            env: Vec::new(),
            cwd: Some(cwd.to_path_buf()),
        }
    }
}

// ── the drawer control channel grammar (OSC 5379) ─────────────────────────────

/// Private OSC number for the drawer→host control channel. Chosen high to
/// avoid colliding with any standard OSC; the vt100 emulator ignores it on
/// `feed`.
const DRAWER_OSC: &[u8] = b"5379;";

/// Scan a drawer output chunk for the first `OSC 5379;<cmd>` control message
/// and decode it. Returns `None` for ordinary output. The seam's control
/// vocabulary — a provider whose caps declare a control channel decodes bytes
/// through here.
pub(crate) fn scan_drawer_control(bytes: &[u8]) -> Option<DrawerCmd> {
    scan_drawer_controls(bytes).into_iter().next()
}

pub(super) fn scan_drawer_controls(bytes: &[u8]) -> Vec<DrawerCmd> {
    let mut commands = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b']' {
            let body = &bytes[i + 2..];
            if let Some(offset) = interrupted_osc_offset(body) {
                i += 2 + offset;
                continue;
            }
            if let Some((seq, len)) = osc_seq(body) {
                if let Some(rest) = seq.strip_prefix(DRAWER_OSC)
                    && let Some(command) = decode_drawer_cmd(rest)
                {
                    commands.push(command);
                }
                i += 2 + len;
                continue;
            }
        }
        i += 1;
    }
    commands
}

/// Offset of a fresh `ESC` (not the start of `ESC \\`) that interrupts this OSC
/// before its own terminator. An ESC after the terminator belongs to the next
/// sequence, so the scan stops at the first `BEL` or `ESC \\`.
fn interrupted_osc_offset(body: &[u8]) -> Option<usize> {
    for (i, byte) in body.iter().enumerate() {
        match *byte {
            0x07 => return None,
            0x1b => match body.get(i + 1) {
                Some(b'\\') => return None,
                Some(_) => return Some(i),
                None => {}
            },
            _ => {}
        }
    }
    None
}

/// Read one OSC sequence body up to its terminator (`BEL` or `ESC \`),
/// returning the payload and the total consumed length.
fn osc_seq(body: &[u8]) -> Option<(&[u8], usize)> {
    for (i, &b) in body.iter().enumerate() {
        if b == 0x07 {
            return Some((&body[..i], i + 1));
        }
        if b == 0x1b && body.get(i + 1) == Some(&b'\\') {
            return Some((&body[..i], i + 2));
        }
    }
    None
}

fn decode_drawer_cmd(rest: &[u8]) -> Option<DrawerCmd> {
    if rest == b"close" {
        return Some(DrawerCmd::Close);
    }
    if let Some(encoded) = rest.strip_prefix(b"editor;") {
        let encoded = encoded.strip_prefix(b"v1;")?;
        let path = decode_drawer_path(encoded)?;
        if path.is_absolute() {
            return Some(DrawerCmd::Editor(path));
        }
    }
    None
}

/// Decode the percent-encoded `editor;` payload into the exact path bytes.
/// The plugin escapes every byte outside `[A-Za-z0-9-._~/]`, so the payload
/// never holds a terminator (`BEL`, `ESC \`) or any control byte; a raw
/// control byte or a malformed `%` escape rejects the message rather than
/// opening a guessed path.
fn decode_drawer_path(encoded: &[u8]) -> Option<PathBuf> {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    if encoded.len() > 3 * 4096 {
        return None;
    }
    let mut out = Vec::with_capacity(encoded.len());
    let mut i = 0;
    while i < encoded.len() {
        match encoded[i] {
            b'%' => {
                let hi = hex(*encoded.get(i + 1)?)?;
                let lo = hex(*encoded.get(i + 2)?)?;
                out.push(hi << 4 | lo);
                i += 3;
            }
            b if b < 0x20 || b == 0x7f => return None,
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    if out.is_empty() || out.contains(&0) {
        return None;
    }
    let path = crate::util::path_from_git_bytes(&out)?;
    crate::util::native_path_bytes_bounded(&path, 4096).ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(kind: Option<DrawerKind>, command: &str) -> Config {
        let mut c = Config::default();
        c.drawer.kind = kind;
        c.drawer.command = command.into();
        c
    }

    #[test]
    fn effective_kind_back_compat_arms() {
        // Unset kind + empty command ⇒ the pinned yazi.
        assert_eq!(effective_kind(&cfg_with(None, "")), DrawerKind::Yazi);
        // Unset kind + a bare command ⇒ custom (existing configs keep behavior).
        assert_eq!(effective_kind(&cfg_with(None, "lf")), DrawerKind::Custom);
        // Explicit custom ⇒ custom, command or not.
        assert_eq!(
            effective_kind(&cfg_with(Some(DrawerKind::Custom), "")),
            DrawerKind::Custom
        );
        assert_eq!(
            effective_kind(&cfg_with(Some(DrawerKind::Custom), "ranger")),
            DrawerKind::Custom
        );
        // Explicit yazi + a command: the command wins (ambiguous), resolves custom.
        assert_eq!(
            effective_kind(&cfg_with(Some(DrawerKind::Yazi), "broot")),
            DrawerKind::Custom
        );
        // Explicit yazi + no command ⇒ yazi.
        assert_eq!(
            effective_kind(&cfg_with(Some(DrawerKind::Yazi), "")),
            DrawerKind::Yazi
        );
    }

    // A reserved kind beside a command must run that command as argv, not
    // hand the whole string to the yazi provider as one program name.
    #[test]
    fn reserved_kind_with_command_runs_the_command_as_custom() {
        for kind in [DrawerKind::Lf, DrawerKind::Broot] {
            let cfg = cfg_with(Some(kind), "lf -x");
            assert_eq!(effective_kind(&cfg), DrawerKind::Custom, "{kind:?}");
            let fm = file_manager_for(&cfg);
            assert_eq!(fm.id(), "custom", "{kind:?}");
            assert_eq!(fm.caps(), FileManagerCaps::default(), "{kind:?}");
            let spawn = fm.spawn_spec(Path::new("/tmp/wt"));
            assert_eq!(spawn.argv, vec!["lf".to_string(), "-x".to_string()]);
            assert_eq!(spawn.cwd, Some(PathBuf::from("/tmp/wt")));
            assert!(spawn.env.is_empty(), "{kind:?}: {:?}", spawn.env);
            // Without a command the reserved kind still falls back to yazi.
            assert_eq!(effective_kind(&cfg_with(Some(kind), "")), DrawerKind::Yazi);
        }
    }

    #[test]
    fn ambiguous_yazi_command_only_for_explicit_yazi_plus_command() {
        assert!(ambiguous_yazi_command(&cfg_with(
            Some(DrawerKind::Yazi),
            "lf"
        )));
        // Unset + command is the silent back-compat default, not ambiguous.
        assert!(!ambiguous_yazi_command(&cfg_with(None, "lf")));
        assert!(!ambiguous_yazi_command(&cfg_with(
            Some(DrawerKind::Yazi),
            ""
        )));
        assert!(!ambiguous_yazi_command(&cfg_with(
            Some(DrawerKind::Custom),
            "lf"
        )));
    }

    #[test]
    fn factory_covers_every_kind_and_reserved_returns_none() {
        let cfg = Config::default();
        for k in DrawerKind::ALL {
            let built = file_manager_for_kind(*k, &cfg).is_some();
            assert_eq!(built, !k.is_reserved(), "kind {k:?}");
        }
        // The runtime factory always yields a runnable provider.
        assert_eq!(file_manager_for(&cfg_with(None, "")).id(), "yazi");
        assert_eq!(file_manager_for(&cfg_with(None, "lf")).id(), "custom");
    }

    #[test]
    fn reserved_kinds_reject_under_strict_validation() {
        for name in ["lf", "broot"] {
            let e = DrawerKind::from_str_validated(name).unwrap_err();
            assert!(e.contains("reserved"), "{name}: {e}");
        }
        assert_eq!(
            DrawerKind::from_str_validated("yazi").unwrap(),
            DrawerKind::Yazi
        );
        assert_eq!(
            DrawerKind::from_str_validated("custom").unwrap(),
            DrawerKind::Custom
        );
    }

    #[test]
    fn custom_caps_are_all_off_and_spawn_splits_the_command() {
        let fm = file_manager_for(&cfg_with(Some(DrawerKind::Custom), "lf -x"));
        assert_eq!(fm.id(), "custom");
        assert_eq!(fm.caps(), FileManagerCaps::default());
        let spawn = fm.spawn_spec(Path::new("/tmp/wt"));
        assert_eq!(spawn.argv, vec!["lf".to_string(), "-x".to_string()]);
        assert!(spawn.env.is_empty());
        assert_eq!(spawn.cwd.as_deref(), Some(Path::new("/tmp/wt")));
        // A capless manager is never scanned, even if it emits the sequence.
        assert!(
            decode_control(
                &cfg_with(Some(DrawerKind::Custom), "lf"),
                b"\x1b]5379;close\x07"
            )
            .is_none()
        );
        assert!(fm.control(b"\x1b]5379;close\x07").is_none());
    }

    #[test]
    fn custom_probe_reports_missing_binary_by_name() {
        let fm = file_manager_for(&cfg_with(
            Some(DrawerKind::Custom),
            "thegn-no-such-file-manager-xyz",
        ));
        match fm.probe().availability {
            Availability::Unavailable(reason) => {
                assert!(
                    reason.contains("thegn-no-such-file-manager-xyz"),
                    "{reason}"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn drawer_control_decodes_close_and_editor() {
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;close\x07"),
            Some(DrawerCmd::Close)
        );
        let path = std::env::temp_dir().join("a q.rs");
        let frame = editor_frame(&path);
        assert_eq!(
            scan_drawer_control(&[b"noise".as_slice(), &frame, b"more"].concat()),
            Some(DrawerCmd::Editor(path))
        );
    }

    fn editor_frame(path: &Path) -> Vec<u8> {
        let mut frame = b"\x1b]5379;editor;v1;".to_vec();
        for byte in path.to_string_lossy().bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
                frame.push(byte);
            } else {
                frame.extend_from_slice(format!("%{byte:02X}").as_bytes());
            }
        }
        frame.extend_from_slice(b"\x07");
        frame
    }

    // THE-3377: the editor path is percent-encoded on the wire and decoded
    // byte-exact. Before, `from_utf8_lossy` turned a non-UTF-8 name into
    // U+FFFD and a raw BEL / `ESC \` in the name ended the OSC early.
    #[test]
    fn drawer_editor_path_round_trips_non_utf8_and_terminator_bytes() {
        let got = scan_drawer_control(b"\x1b]5379;editor;v1;/tmp/caf%E9%07x%1B%5Cy.rs\x07");
        if !cfg!(unix) {
            assert_eq!(
                got, None,
                "non-Unix native path decoding rejects invalid UTF-8"
            );
            return;
        }
        let Some(DrawerCmd::Editor(path)) = got else {
            panic!("{got:?}");
        };
        assert_eq!(
            crate::util::native_path_bytes_bounded(&path, 4096).unwrap(),
            b"/tmp/caf\xe9\x07x\x1b\\y.rs"
        );
    }

    #[test]
    fn drawer_editor_rejects_relative_malformed_or_raw_control_paths() {
        // Relative paths are refused (the plugin always sends absolute ones).
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;editor;v1;src/a.rs\x07"),
            None
        );
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;editor;/tmp/a%20b\x07"),
            None
        );
        // Malformed escapes and embedded NULs are refused, not guessed at.
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;editor;v1;/tmp/a%G1\x07"),
            None
        );
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;editor;v1;/tmp/a%2\x07"),
            None
        );
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;editor;v1;/tmp/a%00b\x07"),
            None
        );
        // A raw control byte means the payload was not encoded.
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;editor;v1;/tmp/a\tb\x07"),
            None
        );
    }

    // THE-3377: a control OSC split across two PTY reads still fires once.
    #[test]
    fn drawer_control_stream_joins_a_sequence_split_across_reads() {
        let cfg = cfg_with(None, "");
        let path = std::env::temp_dir().join("a b.rs");
        let mut msg = b"out".to_vec();
        let mut frame = editor_frame(&path);
        frame.pop();
        frame.extend_from_slice(b"\x1b\\");
        msg.extend_from_slice(&frame);
        msg.extend_from_slice(b"tail");
        // Every split point, including inside `ESC ]` and inside `ESC \`.
        for cut in 1..msg.len() {
            let mut s = DrawerControlStream::default();
            let first = s.feed(&cfg, &msg[..cut]);
            let second = s.feed(&cfg, &msg[cut..]);
            let fired: Vec<_> = first.into_iter().chain(second).collect();
            assert_eq!(fired, vec![DrawerCmd::Editor(path.clone())], "cut at {cut}");
            assert_eq!(s.carried(), 0, "cut at {cut}");
        }
        // Three-way split of close.
        let mut s = DrawerControlStream::default();
        assert!(s.feed(&cfg, b"\x1b").is_empty());
        assert!(s.feed(&cfg, b"]5379;clo").is_empty());
        assert_eq!(s.feed(&cfg, b"se\x07"), vec![DrawerCmd::Close]);
    }

    #[test]
    fn drawer_control_stream_recovers_at_fresh_escape_and_yields_all_commands() {
        let cfg = cfg_with(None, "");
        let mut stream = DrawerControlStream::default();
        assert!(stream.feed(&cfg, b"\x1b]0;unfinished title").is_empty());
        assert_eq!(
            stream.feed(&cfg, b"\x1b]5379;close\x07"),
            vec![DrawerCmd::Close]
        );

        let mut stream = DrawerControlStream::default();
        let path = std::env::temp_dir().join("a b");
        let mut frame = editor_frame(&path);
        let terminator = frame.pop().expect("editor frame has a terminator");
        assert_eq!(terminator, 0x07);
        assert!(stream.feed(&cfg, &frame).is_empty());
        assert_eq!(
            stream.feed(&cfg, b"\x07\x1b]5379;close\x07"),
            vec![DrawerCmd::Editor(path), DrawerCmd::Close]
        );
    }

    // A command completed after an interrupted OSC fires once: it must not be
    // carried into the next read, where it would be decoded a second time.
    #[test]
    fn drawer_control_stream_does_not_refire_a_command_after_an_interrupted_osc() {
        let cfg = cfg_with(None, "");
        let mut stream = DrawerControlStream::default();
        assert_eq!(
            stream.feed(&cfg, b"\x1b]0;title\x1b]5379;close\x07"),
            vec![DrawerCmd::Close]
        );
        assert_eq!(stream.carried(), 0);
        assert!(stream.feed(&cfg, b"plain output").is_empty());

        // The same through the carry path: the interrupted OSC arrives first.
        let mut stream = DrawerControlStream::default();
        assert!(stream.feed(&cfg, b"\x1b]0;unfinished title").is_empty());
        assert_eq!(
            stream.feed(&cfg, b"\x1b]5379;close\x07"),
            vec![DrawerCmd::Close]
        );
        assert_eq!(stream.carried(), 0);
        assert!(stream.feed(&cfg, b"more output").is_empty());

        // An interrupting ESC that is not an OSC carries nothing either.
        let mut stream = DrawerControlStream::default();
        assert!(stream.feed(&cfg, b"\x1b]0;title\x1b[0m").is_empty());
        assert_eq!(stream.carried(), 0);

        // An interrupting OSC that is itself unterminated is still carried.
        let mut stream = DrawerControlStream::default();
        assert!(stream.feed(&cfg, b"\x1b]0;title\x1b]5379;clo").is_empty());
        assert_eq!(stream.feed(&cfg, b"se\x07"), vec![DrawerCmd::Close]);
        assert_eq!(stream.carried(), 0);
    }

    #[test]
    fn drawer_control_stream_carries_expanded_percent_encoded_native_path() {
        let cfg = cfg_with(None, "");
        let path = std::env::temp_dir().join("é".repeat(980));
        let frame = editor_frame(&path);
        assert!(frame.len() > 4096);
        let split = 5000;
        let mut stream = DrawerControlStream::default();
        assert!(stream.feed(&cfg, &frame[..split]).is_empty());
        assert_eq!(
            stream.feed(&cfg, &frame[split..]),
            vec![DrawerCmd::Editor(path)]
        );
    }

    // HUNT2-perf-core-49: the host feeds every drawer PTY read through the
    // stream on the event loop; the provider (env reads, allocations) must be
    // resolved once per drawer config, not once per chunk.
    #[test]
    fn drawer_control_stream_reuses_provider_until_drawer_config_changes() {
        fn cached_provider(s: &DrawerControlStream) -> std::sync::Arc<dyn FileManager> {
            s.provider.as_ref().expect("provider resolved").fm.clone()
        }
        let yazi = cfg_with(None, "");
        let mut s = DrawerControlStream::default();
        assert!(s.feed(&yazi, b"plain output").is_empty());
        // Hold a strong reference so a rebuilt provider cannot reuse the first
        // allocation's address and fool the pointer comparison.
        let first = cached_provider(&s);
        assert!(s.feed(&yazi, b"more output").is_empty());
        assert!(
            std::sync::Arc::ptr_eq(&first, &cached_provider(&s)),
            "same config reuses the provider"
        );
        assert_eq!(
            s.feed(&yazi, b"\x1b]5379;close\x07"),
            vec![DrawerCmd::Close]
        );
        assert!(
            std::sync::Arc::ptr_eq(&first, &cached_provider(&s)),
            "same config reuses the provider after decoding"
        );

        // A changed selecting field re-resolves: a capless manager is not scanned.
        let custom = cfg_with(Some(DrawerKind::Custom), "lf");
        assert!(s.feed(&custom, b"\x1b]5379;close\x07").is_empty());
        let mut system = cfg_with(None, "");
        system.drawer.config_home = "system".into();
        assert!(s.feed(&system, b"\x1b]5379;close\x07").is_empty());
        // And back again.
        assert_eq!(
            s.feed(&yazi, b"\x1b]5379;close\x07"),
            vec![DrawerCmd::Close]
        );
    }

    #[test]
    fn drawer_control_stream_caps_and_skips_capless_managers() {
        let cfg = cfg_with(None, "");
        let mut s = DrawerControlStream::default();
        // An unterminated OSC longer than the cap is dropped, not buffered.
        let mut long = b"\x1b]0;".to_vec();
        long.resize(DRAWER_CONTROL_CARRY_MAX + 10, b'x');
        assert!(s.feed(&cfg, &long).is_empty());
        assert_eq!(s.carried(), 0);
        // Completed sequences leave nothing carried.
        assert!(s.feed(&cfg, b"\x1b]0;title\x07plain").is_empty());
        assert_eq!(s.carried(), 0);
        // A capless manager neither decodes nor carries.
        let custom = cfg_with(Some(DrawerKind::Custom), "lf");
        let mut s = DrawerControlStream::default();
        assert!(s.feed(&custom, b"\x1b]5379;clo").is_empty());
        assert_eq!(s.carried(), 0);
        assert!(s.feed(&custom, b"se\x07").is_empty());
    }

    #[test]
    fn drawer_control_ignores_unrelated_or_malformed() {
        assert_eq!(scan_drawer_control(b"\x1b]52;c;aGk=\x07"), None);
        assert_eq!(scan_drawer_control(b"\x1b]5379;close"), None);
        assert_eq!(scan_drawer_control(b"\x1b]5379;bogus\x07"), None);
        assert_eq!(scan_drawer_control(b"\x1b]5379;editor;\x07"), None);
        assert_eq!(scan_drawer_control(b"just some text\r\n"), None);
    }

    #[test]
    fn drawer_control_skips_a_malformed_message_before_a_valid_one() {
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;editor;\x07\x1b]5379;close\x07"),
            Some(DrawerCmd::Close)
        );
        assert_eq!(
            scan_drawer_control(b"\x1b]5379;bogus\x1b\\x\x1b]5379;editor;v1;/a\x07"),
            Some(DrawerCmd::Editor("/a".into()))
        );
    }

    #[test]
    fn errors_classify() {
        assert_eq!(
            FileManagerError::Unsupported("x").class(),
            ErrorClass::Unsupported
        );
        assert_eq!(
            FileManagerError::NotConfigured("y").class(),
            ErrorClass::NotConfigured
        );
        assert_eq!(
            FileManagerError::unsupported("z").class(),
            ErrorClass::Unsupported
        );
        assert_eq!(FileManagerError::Other("w".into()).to_string(), "w");
    }
}
