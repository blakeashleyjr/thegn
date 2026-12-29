//! User configuration — a layered, validated system.
//!
//! Precedence, lowest to highest:
//!   1. built-in defaults (`Config::default`)
//!   2. `$XDG_CONFIG_HOME/thegn/config.toml` (the directory moves with an
//!      absolute `THEGN_CONFIG_DIR`; the file with `--config <path>`)
//!   3. `THEGN_<SECTION>_<KEY>` environment overrides (see [`env_overlay`])
//!   4. CLI flags (a [`ConfigOverlay`] built by `main`)
//!
//! Plus a repo-root `.thegn.{toml,yaml,yml,json}` overlay, scoped to
//! `[sandbox]`, applied per-repo in [`Config::repo_sandbox`].
//!
//! Bad values never block: an unknown enum value warns and falls back to the
//! default (the strict check lives in `thegn config validate`). The
//! home-manager module renders the file; keys match the serde field names.

use crate::config_defaults::{
    default_custom_command_timeout_secs, default_git_context, default_prompt_kind, default_true,
};
use crate::env::Environment;
use crate::remote::GitLoc;
use crate::resource_alert;
use crate::util;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub mod reload_class;

/// Captured inputs used by pure configuration normalization.  Admission must
/// never reopen HOME (or another ambient source) while it is composing a
/// candidate; legacy effectful callers capture this once at their own edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathExpansionContext {
    home: PathBuf,
}

impl PathExpansionContext {
    pub fn captured() -> Self {
        Self { home: util::home() }
    }

    pub fn from_home(home: PathBuf) -> Self {
        Self { home }
    }

    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn expand_tilde(&self, path: &str) -> String {
        util::expand_tilde_path_in(path, &self.home)
            .to_string_lossy()
            .into_owned()
    }
}

pub(crate) use crate::config_repo::{RepoConfigFile, reject_overlay_command_collectors};
pub use crate::hooks::HooksConfig;
fn is_false(value: &bool) -> bool {
    !*value
}
/// Prefix a config diagnostic and emit it as a warning. Centralised so the
/// validated-enum deserializers and the env/flag layers speak with one voice.
#[track_caller]
pub fn config_warn(msg: &str) {
    crate::config_diagnostics::warn(msg);
}

/// Validate a chrono strftime format string.
///
/// `DateTime::format()` is **lazy**: it hands back a `DelayedFormat` that only
/// discovers a bad specifier when it is `Display`ed. For thegn that Display
/// happens inside the masthead widget on the render path, so a one-character
/// typo in `[bars] clock_format` is a compositor panic with no diagnostic.
/// Walking the parsed items at config-load time turns that into a warning.
pub fn validate_strftime(fmt: &str) -> Result<(), String> {
    use chrono::format::{Item, StrftimeItems};
    if StrftimeItems::new(fmt).any(|i| matches!(i, Item::Error)) {
        return Err(format!("invalid strftime specifier in {fmt:?}"));
    }
    Ok(())
}

/// Whether a strftime format renders seconds — i.e. whether a clock drawn with
/// it needs a 1s tick rather than a 1min one.
///
/// Walks the *parsed* items rather than substring-matching `"%S"`, so `%T`
/// (`%H:%M:%S`), `%r`, `%X` and `%s` all count while the escaped literal `%%S`
/// correctly does not.
pub fn strftime_needs_seconds(fmt: &str) -> bool {
    strftime_seconds_directive(fmt).is_some()
}

/// Return a representative parsed directive when a format emits sub-minute
/// time data. The parser expands aliases such as `%T`, `%r`, and `%X`, so the
/// returned `%S` describes the actual field rather than relying on a fragile
/// substring search. Escaped literals such as `%%S` return `None`.
///
/// The named walk alone is **not** sufficient. chrono routes the no-dot
/// fractional forms (`%3f`, `%6f`, `%9f`) through an opaque
/// `Fixed::Internal(InternalFixed)` whose payload is private, so no syntactic
/// match can name — or even see — them. `%H:%M%3f` therefore passed the named
/// walk while still rendering sub-minute output on a minute-resolution tick.
///
/// So the named walk is a *naming* pass only, and the decision is made
/// behaviourally: render one instant twice, differing solely in its sub-minute
/// components, and compare. Anything whose output moves is sub-minute-bearing,
/// including directives chrono may add later. This runs at config admission,
/// never on the render path.
pub fn strftime_seconds_directive(fmt: &str) -> Option<&'static str> {
    use chrono::NaiveDate;
    use chrono::format::{Fixed, Item, Numeric, StrftimeItems};

    // A malformed format has no meaningful answer here, and formatting one
    // would panic on Display. `validate_strftime` is the caller's error path.
    if StrftimeItems::new(fmt).any(|i| matches!(i, Item::Error)) {
        return None;
    }

    let named = StrftimeItems::new(fmt).find_map(|i| match i {
        Item::Numeric(Numeric::Timestamp, _) => Some("%s"),
        Item::Numeric(Numeric::Nanosecond, _) => Some("%f"),
        Item::Numeric(Numeric::Second, _) => Some("%S"),
        Item::Fixed(Fixed::RFC2822 | Fixed::RFC3339) => Some("%+"),
        Item::Fixed(
            Fixed::Nanosecond | Fixed::Nanosecond3 | Fixed::Nanosecond6 | Fixed::Nanosecond9,
        ) => Some("%f"),
        _ => None,
    });
    if named.is_some() {
        return named;
    }

    // Same date, same hour, same minute — only seconds and nanoseconds differ.
    let at = |s: u32, nano: u32| {
        NaiveDate::from_ymd_opt(2001, 2, 3).and_then(|d| d.and_hms_nano_opt(4, 5, s, nano))
    };
    let (Some(base), Some(later)) = (at(0, 0), at(30, 500_000_000)) else {
        return None;
    };
    // Use a timezone-aware value so otherwise minute-safe directives such as
    // `%z` can be rendered during this behavioral probe.
    (base.and_utc().format(fmt).to_string() != later.and_utc().format(fmt).to_string())
        .then_some("%f")
}

/// Maximum bytes read from a file-backed SecretRef by the config resolvers.
pub const FILE_SECRET_REF_MAX_BYTES: u64 = 64 * 1024;

/// Repository discovery roots the first-run wizard offers (prefilled, never
/// scanned until the user confirms them and `repo_roots` is persisted).
pub const DEFAULT_REPO_ROOTS: [&str; 2] = ["~/code", "~/src"];

/// Expand a config value that may be an environment-variable reference.
///
/// A string of the form `"env:VAR_NAME"` is replaced by the value of the
/// environment variable `VAR_NAME`. A string of the form `"file:PATH"` is
/// replaced by the contents of `PATH` — `~` is expanded to `$HOME`. The target
/// must be a regular file owned by the current user or root, not world-accessible,
/// have one link, and be at most 64 KiB; final symlinks are followed. A refused
/// file logs a warning and returns `None`. Any other non-empty string is returned
/// as-is. An empty string, a missing environment variable, or a missing/empty
/// file also return `None`.
///
/// Used for secrets-refs (API keys, VPN auth keys) so credentials live in the
/// environment or an out-of-tree file rather than in plaintext in the config.
pub fn expand_env_ref(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    if let Some(var_name) = v.strip_prefix("env:") {
        std::env::var(var_name)
            .ok()
            .filter(|s| !s.trim().is_empty())
    } else if let Some(path) = v.strip_prefix("file:") {
        let path = expand_tilde(path.trim());
        match crate::fsperm::read_owner_only_secret_file(
            std::path::Path::new(&path),
            FILE_SECRET_REF_MAX_BYTES,
        ) {
            Ok(value) => Some(value).filter(|s| !s.is_empty()),
            Err(crate::fsperm::SecretFileError::NotFound) => None,
            Err(crate::fsperm::SecretFileError::Refused(reason)) => {
                tracing::warn!(target: "thegn::secret", %reason, "file secret refused");
                None
            }
        }
    } else {
        Some(v.to_string())
    }
}

/// Expand a leading `~` / `~/` to `$HOME` (best-effort; returns the input
/// unchanged when `$HOME` is unset or the path has no leading tilde).
fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}/{rest}");
    }
    if path == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return home;
    }
    path.to_string()
}

/// Declare a string-backed, validated, TOML-friendly enum.
///
/// Generates `Default`, `Display`, `as_str`, `from_str_validated` (strict, for
/// `config validate`), and serde impls. Deserialization is **infallible**: an
/// unrecognised value warns and yields the default, so a typo never blocks a
/// launch. `Serialize` round-trips to the canonical string (for `config show`).
macro_rules! config_enum {
    // Entry: normalise every variant to the `[reserved-flag]` form so the
    // body has one shape to match. A variant may end in the `reserved`
    // keyword: the value is accepted by config (parses, documents, shows up in
    // the schema) but has no implementation in this build — `config validate
    // --strict` rejects it by name, and `seam::Kind::is_reserved` reports it.
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident : $kind:literal {
            $( $variant:ident = $canon:literal $(| $alias:literal)* $($reserved:ident)? ),+ $(,)?
        } default = $def:ident;
    ) => {
        config_enum!(@body
            $(#[$meta])*
            $vis enum $name : $kind {
                $( $variant = $canon $(| $alias)* [ $( config_enum!(@flag $reserved) )? ] ),+
            } default = $def;
        );
    };
    (@flag reserved) => { true };
    (@flag $other:ident) => { compile_error!(concat!("config_enum!: unknown variant modifier `", stringify!($other), "` (only `reserved` is allowed)")) };
    (@body
        $(#[$meta:meta])*
        $vis:vis enum $name:ident : $kind:literal {
            $( $variant:ident = $canon:literal $(| $alias:literal)* [ $($res:expr)? ] ),+ $(,)?
        } default = $def:ident;
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        $vis enum $name { $( $variant ),+ }

        // Manual `JsonSchema`: the derive would advertise the Rust variant
        // identifiers (`InRepo`, `SealedTunnel`, …) which `from_str_validated`
        // rejects. Emit the canonical strings instead, plus an
        // `x-thegn-enum` extension (kind + aliases) that marks the node for
        // the schema-driven walker in `config_validate` — every enum this
        // macro defines is strict-checked by `config validate` by
        // construction, no hand-maintained key list.
        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }
            fn json_schema(
                _: &mut schemars::SchemaGenerator,
            ) -> schemars::Schema {
                // Every spelling (canonical + aliases) of each reserved
                // variant, so the strict walker can reject an alias of a
                // reserved kind too.
                let mut reserved: Vec<&'static str> = Vec::new();
                $( if false $(|| $res)? { reserved.push($canon); $( reserved.push($alias); )* } )+
                let mut schema = serde_json::Map::new();
                schema.insert("type".to_string(), serde_json::Value::from("string"));
                schema.insert("enum".to_string(), serde_json::json!([$($canon),+]));
                schema.insert(
                    crate::config_validate::ENUM_MARKER.to_string(),
                    serde_json::json!({
                        "kind": $kind,
                        // Comma inside the inner repetition so zero-alias
                        // variants expand to nothing (never `[, ]`).
                        "aliases": [ $($( $alias, )*)+ ],
                        "reserved": reserved,
                    }),
                );
                schema.into()
            }
        }

        impl $name {
            /// Lenient parse: any canonical spelling or alias, reserved kinds
            /// included; `None` on an unknown value.
            pub fn from_str_any(s: &str) -> Option<Self> {
                match s.trim().to_ascii_lowercase().as_str() {
                    $( $canon $(| $alias)* => Some($name::$variant), )+
                    _ => None,
                }
            }
            /// Strict parse: `Err` (with the valid set) on an unknown value.
            pub fn from_str_validated(s: &str) -> Result<Self, String> {
                let Some(parsed) = $name::from_str_any(s) else {
                    return Err(format!(
                        "unknown {} {:?}; expected one of: {}",
                        $kind, s.trim().to_ascii_lowercase(), [$( $canon ),+].join(", ")
                    ));
                };
                if <$name as crate::seam::Kind>::is_reserved(parsed) {
                    return Err(format!(
                        "{} {:?} is reserved: accepted by config but not implemented in this build",
                        $kind, parsed.as_str()
                    ));
                }
                Ok(parsed)
            }
            /// The canonical string form (what serialization emits).
            pub fn as_str(self) -> &'static str {
                match self { $( $name::$variant => $canon ),+ }
            }
        }
        impl crate::seam::Kind for $name {
            const ALL: &'static [$name] = &[ $( $name::$variant ),+ ];
            fn as_str(self) -> &'static str { $name::as_str(self) }
            fn is_reserved(self) -> bool {
                match self { $( $name::$variant => false $(|| $res)?, )+ }
            }
        }
        impl Default for $name { fn default() -> Self { $name::$def } }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                // Reserved kinds are kept (with a warning) so runtime
                // `is_reserved()` guards can diagnose or skip the entry;
                // only an unknown spelling falls back to the default.
                let s = String::deserialize(d)?;
                match $name::from_str_validated(&s) {
                    Ok(v) => Ok(v),
                    Err(e) => {
                        config_warn(&e);
                        Ok($name::from_str_any(&s).unwrap_or_default())
                    }
                }
            }
        }
        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
    };
}
pub(crate) use config_enum;

config_enum! {
    /// TUI used for the agent/tool/repo pickers.
    pub enum Picker: "picker" {
        Auto = "auto", Gum = "gum", Fzf = "fzf", Select = "select",
    } default = Auto;
}
config_enum! {
    /// Content copied by the `copy-pane` action.
    pub enum CopyPaneMode: "copy pane mode" {
        Screen = "screen", Scrollback = "scrollback",
    } default = Screen;
}
// `FailoverMode` + its deserializers live in `config_placement` (re-exported).
pub use crate::config_placement::AgentFailover;
pub use crate::config_placement::FailoverMode;
// The remote/data-placement enums + `MergeRemoteMode` live in `config_remote`
// (re-exported), keeping `config.rs` under the god-file ratchet.
pub use crate::config_gate::{GateSandbox, effective_gate_sandbox};
pub use crate::config_git::SubmoduleMode;
use crate::config_placement::{de_failover, de_failover_opt};
pub(crate) use crate::config_remote::data_mode_from_remote;
pub use crate::config_remote::{DataMode, MergeRemoteMode, RemoteMode};
// The terminal display/glyph config enums (UndercurlMode, ColorMode, GlyphMode,
// AgentGlyphs) live in the `config_theme` sibling module to keep this god-file
// flat; re-exported so `config::{ColorMode, …}` import paths keep working.
pub use crate::config_theme::{
    AgentGlyphs, ColorMode, GlyphMode, MascotKind, MascotMotion, ThemeColors, ThemeHues,
    UndercurlMode,
};
// The file-manager seam's `[drawer] kind` enum lives with the seam in
// `file_manager`; re-exported so `config::DrawerKind` keeps working.
pub use crate::file_manager::DrawerKind;
// The editor seam owns its logical provider enum; re-export it beside the
// other config-selected provider kinds.
pub use crate::editor::EditorProvider;
// The `[[accounts]]` entry type lives with its domain logic in `account`; the
// control-plane `[daemon]`/`[serve]` sections live in `config_daemon`.
pub use crate::account::Account;
pub use crate::config_activity::ActivityConfig;
pub use crate::config_daemon::{
    DaemonConfig, ServeConfig, ServeExposure, ServeIrohConfig, ServeIrohDiagnostics,
    ServeRelayMode, ServeTopology, ServeTransportPolicy,
};
pub use crate::config_drawer::{DrawerOccupant, DrawerPolicy, DrawerScope};
pub use crate::config_notifications::{
    DndConfig, NotificationMode, NotificationRule, NotificationsConfig, NotificationsOverlay,
    SoundConfig, SoundMode,
};
pub use crate::config_voice::{VoiceConfig, VoiceKind};

config_enum! {
    /// Where worktrees live on disk.
    pub enum WorktreeMode: "worktree_mode" {
        Global = "global", InRepo = "in_repo",
    } default = Global;
}
config_enum! {
    /// `[editor] open_in` — where a file-open runs: `auto` (windowed editors
    /// detached, terminal editors in a pane), `pane`, or `external`.
    pub enum EditorOpenIn: "editor open_in" {
        Auto = "auto", Pane = "pane" | "terminal", External = "external" | "detached" | "gui",
    } default = Auto;
}

/// `[editor]` — how thegn opens a worktree or one of its files. A non-empty
/// `command` wins; otherwise an explicit logical `provider` wins; `auto` keeps
/// the `[[tools]] editor` → `$VISUAL` → `$EDITOR` → `vi` ladder.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct EditorConfig {
    /// Logical provider. `auto` preserves the custom-program ladder.
    pub provider: EditorProvider,
    /// A command template with `{path}`, `{line}` and `{col}` placeholders
    /// (`{path}` is shell-quoted for you). Empty = resolve from tools/env.
    pub command: String,
    pub open_in: EditorOpenIn,
}

config_enum! {
    /// `[git] backend` — the read engine (writes are always the CLI).
    pub enum GitBackendKind: "git backend" {
        Auto = "auto", Gix = "gix" | "native", Cli = "cli" | "git",
} default = Auto;
}
config_enum! {
    /// Whether repo-authored `devcontainer.json` files are considered during
    /// sandbox resolution. `off` is an explicit user opt-out and short-circuits
    /// before the repo file is read.
    pub enum DevcontainerMode: "devcontainer mode" {
        Auto = "auto",
        Off = "off" | "none" | "disabled",
    } default = Auto;
}
config_enum! {
    /// `[git] structural_diff` — how the **read-only** diff surfaces (the `Alt /`
    /// full-screen DiffView and `thegn diff --structural`) render:
    ///
    /// - `off`   — thegn's internal unified view (the default; unchanged).
    /// - `auto`  — structural (difftastic) when `difft` resolves through a
    ///             `[managed_tools.difft]` path override, PATH, or an already-
    ///             installed managed copy; new managed downloads are disabled
    ///             until reviewed SHA-256 pins ship.
    /// - `difft` — always structural; falls back to the internal view (with a
    ///             one-line notice) on any tool failure.
    ///
    /// Structural output is never fed to `git apply`: every *stageable* diff keeps
    /// the sanitized internal flags (`--no-ext-diff`) regardless of this key.
    pub enum StructuralDiff: "structural_diff" {
        Off = "off" | "none" | "internal",
        Auto = "auto",
        Difft = "difft" | "difftastic",
    } default = Off;
}
config_enum! {
    /// Auto branch-name style.
    pub enum NameScheme: "name_scheme" {
        Words = "words", Numbered = "numbered",
    } default = Words;
}
config_enum! {
    /// Sandbox backend selector (the config-facing set; the runtime detection
    /// enum lives in `sandbox.rs`). `Auto` walks `backend_chain`.
    pub enum SandboxBackend: "sandbox backend" {
        Auto = "auto",
        Podman = "podman" | "podman-rootless" | "rootless-podman",
        PodmanRootful = "podman-rootful" | "rootful-podman",
        Docker = "docker",
        Smol = "smol" | "smolmachines" reserved,
        Bwrap = "bwrap" | "bubblewrap",
        Systemd = "systemd" | "systemd-run",
        Apple = "apple" | "container",
        // Reserved: the WSL backend is aspirational (see `sandbox.rs`).
        Wsl = "wsl" reserved,
        WinAppContainer = "winappcontainer" | "appcontainer" reserved,
        WinJobObject = "winjobobject" | "jobobject",
        None = "none" | "host",
    } default = Auto;
}
config_enum! {
    /// Sandbox network mode.
    pub enum Network: "sandbox network" {
        Nat = "nat", Host = "host", None = "none",
        Allowlist = "allowlist" | "filtered" | "egress-proxy",
    } default = Nat;
}
impl Network {
    /// Until packet-enforced egress exists, allowlist mode behaves as `none`.
    #[must_use]
    pub const fn resolved(self) -> Network {
        match self {
            Network::Allowlist => Network::None,
            other => other,
        }
    }
}
config_enum! {
    /// `[sandbox] compiler_cache` is the sole authority for carrying a compiler
    /// cache wrapper into a sandbox. `off` strips inherited sccache and kache state;
    /// `auto` retains it only when the resolved containment can use it safely.
    pub enum SandboxCompilerCache: "sandbox compiler cache" {
        Off = "off" | "none" | "disabled",
        Auto = "auto",
    } default = Off;
}
config_enum! {
    /// Sandbox hardening preset — a named bundle of OS-isolation knobs
    /// (read-only root, capability drops, no-new-privileges, a pids cap, and a
    /// network floor). Selectable per level: global `[sandbox] profile`, per
    /// workspace/repo via the `.thegn.toml` overlay, or `THEGN_SANDBOX_PROFILE`.
    ///
    /// - `open`     — no hardening; reproduces pre-preset behavior (back-compat).
    /// - `standard` — read-only root + no-new-privileges + pids cap; networking
    ///                and capabilities left intact so interactive dev (fetch,
    ///                debuggers, ping) keeps working. The default.
    /// - `sealed`   — full lockdown: `network=none`, read-only root, drop ALL
    ///                capabilities, no-new-privileges, tighter pids cap.
    /// - `sealed-tunnel` — refuses to launch when a VPN is configured, because
    ///                thegn cannot yet enforce an exclusive tunnel route. With
    ///                no VPN configured it behaves exactly like `sealed`.
    pub enum SandboxProfile: "sandbox profile" {
        Open = "open" | "off" | "none",
        // Spelled `standard` (THE-419); `hardened`/`guarded` are accepted aliases.
        Hardened = "standard" | "hardened" | "guarded",
        Sealed = "sealed" | "locked" | "isolated",
        SealedTunnel = "sealed-tunnel" | "tunnel-only" | "vpn-only",
    } default = Hardened;
}
config_enum! {
    /// Legacy spelling for the removed host-side `direnv` warm policy.
    ///
    /// Host warming, host `direnv` evaluation, cache writes, and generated
    /// approval commands are disabled for every value. `off` is the default.
    /// The historical values remain parseable so old configuration files do
    /// not silently change shape; `auto` and `allowed-only` produce a bounded
    /// deprecation diagnostic when loaded.
    pub enum WarmDirenv: "warm_direnv" {
        Auto = "auto" | "on" | "true",
        AllowedOnly = "allowed-only" | "allowed_only" | "allowed",
        Off = "off" | "false" | "none" | "no",
    } default = Off;
}

impl WarmDirenv {
    /// Host warming is intentionally unavailable for every compatibility
    /// value. Keep this explicit so callers cannot accidentally resurrect the
    /// old subprocess/cache path by branching on the enum.
    pub const fn host_warming_enabled(self) -> bool {
        false
    }

    /// Return the bounded compatibility diagnostic for removed modes.
    pub const fn deprecation_warning(self) -> Option<&'static str> {
        match self {
            Self::Auto | Self::AllowedOnly => Some(
                "sandbox.warm_direnv is deprecated and disabled; host direnv warming and approval are never automatic (use off)",
            ),
            Self::Off => None,
        }
    }
}
config_enum! {
    /// How an env-bundle's Tier-2 dotfiles are materialized into its managed
    /// HOME (`[bundle.<n>.dotfiles] mode`). See [`crate::bundle`].
    ///
    /// - `symlink`  — symlink each source entry into the managed HOME (cheapest;
    ///                edits to the source are reflected live). The default.
    /// - `template` — copy the source tree (a private snapshot; edits to the
    ///                source do not leak into the bundle until re-materialized).
    pub enum DotfileMode: "dotfile mode" {
        Symlink = "symlink" | "link", Template = "template" | "copy",
    } default = Symlink;
}
config_enum! {
    /// `[sandbox.home] strategy` — how hard thegn tries to reproduce *your*
    /// host shell inside a sandbox/remote. A ladder mirroring the repo-toolchain
    /// tiers, applied by the env provisioner (see [`crate::envplan`]).
    ///
    /// - `clean`        — no personal dotfiles/tools; just a plain rc-free login
    ///                    shell (also the runtime watchdog fallback). Bulletproof,
    ///                    feels foreign. Good for throwaway sandboxes.
    /// - `portable`     — install `tools`, run `dotfiles_repo`/`setup`, and upload
    ///                    only PORTABLE dotfiles. A dotfile that hard-codes absent
    ///                    paths (e.g. a home-manager rc full of `/nix/store/…`) is
    ///                    SKIPPED with a warning rather than uploaded broken. The
    ///                    default — safe everywhere.
    /// - `tool-parity`  — `portable` plus: tools your dotfiles reference but didn't
    ///                    declare are installed too (Nix-first), so a portable rc
    ///                    that calls e.g. `atuin`/`starship` lights up.
    /// - `host-parity`  — reproduce the host nix closure so your EXACT dotfiles
    ///                    work unchanged (cache-first; experimental). Heavy; meant
    ///                    for long-lived boxes, set per-env via
    ///                    `[env.<name>.sandbox.home] strategy = "host-parity"`.
    pub enum ShellStrategy: "shell strategy" {
        Clean = "clean",
        Portable = "portable",
        ToolParity = "tool-parity" | "tool_parity" | "toolparity",
        HostParity = "host-parity" | "host_parity" | "hostparity",
    } default = Portable;
}

impl SandboxProfile {
    /// Mount the container root filesystem read-only (writable: the worktree,
    /// cache binds, and a tmpfs `/tmp`).
    pub fn read_only_root(self) -> bool {
        matches!(
            self,
            SandboxProfile::Hardened | SandboxProfile::Sealed | SandboxProfile::SealedTunnel
        )
    }
    /// Set `no-new-privileges` so setuid/setgid binaries can't escalate.
    pub fn no_new_privileges(self) -> bool {
        matches!(
            self,
            SandboxProfile::Hardened | SandboxProfile::Sealed | SandboxProfile::SealedTunnel
        )
    }
    /// Cap the number of processes (fork-bomb containment); `None` = unlimited.
    pub fn pids_limit(self) -> Option<i64> {
        match self {
            SandboxProfile::Open => None,
            SandboxProfile::Hardened => Some(512),
            SandboxProfile::Sealed | SandboxProfile::SealedTunnel => Some(256),
        }
    }
    /// Linux capabilities to drop. `sealed`/`sealed-tunnel` drop everything;
    /// `standard` leaves the runtime's defaults so debuggers (ptrace), `ping`
    /// (NET_RAW), and low-port binds keep working. Under `sealed-tunnel` the
    /// worktree still drops ALL caps — the tunnel's NET_ADMIN/TUN live in the
    /// VPN sidecar, never in the worktree container.
    pub fn drop_capabilities(self) -> Vec<String> {
        match self {
            SandboxProfile::Sealed | SandboxProfile::SealedTunnel => vec!["ALL".to_string()],
            _ => Vec::new(),
        }
    }
    /// Capabilities to add back after dropping (reserved for future tuning).
    pub fn add_capabilities(self) -> Vec<String> {
        Vec::new()
    }
    /// Force `network=none` regardless of the configured network mode. Both
    /// `sealed` and `sealed-tunnel` impose this floor. With a resolved VPN,
    /// `sealed-tunnel` asks for a tunnel-only route, which launch refuses
    /// (`sandbox::tunnel_admission`, `RefusalClass::TunnelUnenforced`) until the
    /// runtime can enforce it; with no VPN it stays sealed.
    pub fn forces_no_network(self) -> bool {
        matches!(self, SandboxProfile::Sealed | SandboxProfile::SealedTunnel)
    }
    /// Whether this profile accepts a VPN attachment in configuration. Plain
    /// `sealed` refuses it. `sealed-tunnel` accepts the configuration, but
    /// launch refuses while a VPN resolves (`RefusalClass::TunnelUnenforced`)
    /// until the runtime can enforce a deny-first tunnel datapath. Non-sealed
    /// profiles permit it.
    pub fn permits_vpn(self) -> bool {
        !matches!(self, SandboxProfile::Sealed)
    }
    /// Whether this profile clamps secret-bearing host channels out of the pane
    /// by default (THE-66): the `sealed` and `sealed-tunnel` tiers drop the
    /// `SSH_AUTH_SOCK` passthrough (and, with `/run/user` no longer mounted at
    /// all, have no route to the session bus / Secret Service). A "sealed" pane
    /// that also carried the user's agent socket would contradict the tier's
    /// promise. Explicit `env_passthrough` re-adds it; `thegn doctor` flags it.
    /// `standard`/`open` keep whatever `env_passthrough` names.
    pub fn seals_agent_socket(self) -> bool {
        matches!(self, SandboxProfile::Sealed | SandboxProfile::SealedTunnel)
    }
    /// Whether this profile hides the host `$HOME` (THE-215): sealed tiers get a
    /// private tmpfs `$HOME` holding only an allowlist; `standard` keeps the
    /// read-only ambient view (integrity, not confidentiality); `open` is
    /// writable. Confidentiality is a property of the sealed tiers alone.
    pub fn hides_home(self) -> bool {
        matches!(self, SandboxProfile::Sealed | SandboxProfile::SealedTunnel)
    }
}
config_enum! {
    /// What to do when no sandbox backend is available.
    pub enum OnMissing: "on_missing" {
        Warn = "warn", Prompt = "prompt", Fail = "fail",
    } default = Warn;
}
config_enum! {
    /// `[sandbox] isolation_floor` — the minimum honest isolation class a launch
    /// may enter (reusing the [`IsolationClass`](crate::capabilities::IsolationClass)
    /// vocabulary). When omitted, enabled launches without a deliberate host
    /// opt-out require `shared-kernel`; explicit host choices default to
    /// `off`. An explicit value always wins. A set floor demands the *resolved*
    /// launch meet or exceed the named class; the comparison and miss policy
    /// live in
    /// [`crate::sandbox_floor`]. `host-process` is not a valid floor — it is
    /// always met — and is rejected here.
    pub enum IsolationFloor: "isolation floor" {
        Off = "off" | "",
        SharedKernel = "shared-kernel",
        UserspaceKernel = "userspace-kernel",
        GuestKernel = "guest-kernel",
    } default = Off;
}
impl IsolationFloor {
    /// The [`IsolationClass`](crate::capabilities::IsolationClass) rank this floor
    /// demands, or `None` for `off` (no floor). Compared against
    /// [`IsolationClass::rank`](crate::capabilities::IsolationClass::rank).
    pub fn required_rank(self) -> Option<u8> {
        use crate::capabilities::IsolationClass;
        Some(
            match self {
                IsolationFloor::Off => return None,
                IsolationFloor::SharedKernel => IsolationClass::SharedKernel,
                IsolationFloor::UserspaceKernel => IsolationClass::UserspaceKernel,
                IsolationFloor::GuestKernel => IsolationClass::GuestKernel,
            }
            .rank()
            .expect("named floor classes are ranked"),
        )
    }

    /// A concrete way to satisfy this floor, for a miss message.
    pub fn remedy(self) -> &'static str {
        self.remedy_for(cfg!(target_os = "macos"))
    }

    /// A concrete way to satisfy this floor on the requested platform.
    /// `macos` is explicit so platform-specific advice can be tested on any host.
    pub fn remedy_for(self, macos: bool) -> &'static str {
        match self {
            IsolationFloor::Off => "",
            IsolationFloor::SharedKernel => {
                if macos {
                    concat!(
                        "start Apple `container` (`brew install container && container system start`), ",
                        "podman (`brew install podman && podman machine init && podman machine start`), ",
                        "or Docker Desktop — see `thegn doctor`"
                    )
                } else {
                    "start a container runtime (podman/docker/bwrap) — see `thegn doctor`"
                }
            }
            IsolationFloor::UserspaceKernel => {
                "set [sandbox] oci_runtime = \"runsc\" (gVisor) on podman or docker"
            }
            IsolationFloor::GuestKernel => {
                "set [sandbox] oci_runtime = \"krun\" (needs /dev/kvm), or use the `apple` backend on macOS"
            }
        }
    }
}
config_enum! {
    /// `[sandbox] on_floor_miss` — what happens when the resolved launch cannot
    /// meet [`IsolationFloor`]. `degrade` (default) applies only to an explicitly
    /// configured `isolation_floor`; the default floor always refuses. `fail`
    /// refuses to launch before any process spawns on the host (the VPN
    /// `on_error = "fail"` precedent).
    pub enum OnFloorMiss: "on_floor_miss" {
        Degrade = "degrade", Fail = "fail",
    } default = Degrade;
}
config_enum! {
    /// Interactive remote transport (the control plane always uses ssh).
    pub enum RemoteTransport: "remote transport" {
        Mosh = "mosh", Ssh = "ssh",
    } default = Mosh;
}
config_enum! {
    /// Where a named environment's processes run (its [`crate::placement`]).
    /// `local` runs on the host; `ssh`/`mosh` over ssh; `k8s` inside a pod via
    /// `kubectl exec`; `provider` through a managed sandbox; `agent-only` runs
    /// cloud workers without exposing a shell transport.
    pub enum PlacementMode: "placement" {
        Local = "local" | "host",
        Ssh = "ssh" | "mosh" | "remote",
        K8s = "k8s" | "kubernetes" | "kube",
        Provider = "provider",
        AgentOnly = "agent-only",
    } default = Local;
}
config_enum! {
    /// Default log verbosity (the `THEGN_LOG` env filter can refine it
    /// per-module). Maps to a `tracing` level.
    pub enum LogLevel: "log level" {
        Error = "error", Warn = "warn", Info = "info", Debug = "debug", Trace = "trace",
    } default = Info;
}
config_enum! {
    /// Log file encoding.
    pub enum LogFormat: "log format" {
        Text = "text", Json = "json",
    } default = Text;
}
config_enum! {
    /// Where a configured pin appears when opened.
    pub enum PinLocation: "pin location" {
        Tab = "tab",
        Layout = "layout" | "pane" | "active_layout" | "active-layout",
        Strip = "strip" | "top" | "top-strip" | "top_strip",
        Float = "float" | "floating" | "scratch",
        Corner = "corner",
    } default = Tab;
}

config_enum! {
    /// Which screen corner a `location = "corner"` pin docks in.
    pub enum PinCorner: "pin corner" {
        TopLeft = "top_left" | "top-left" | "tl",
        TopRight = "top_right" | "top-right" | "tr",
        BottomLeft = "bottom_left" | "bottom-left" | "bl",
        BottomRight = "bottom_right" | "bottom-right" | "br",
    } default = BottomRight;
}

config_enum! {
    /// Whether a pin is global (all workspaces) or workspace-scoped.
    pub enum PinScope: "pin scope" {
        Global = "global" | "everywhere" | "all",
        Workspace = "workspace" | "local",
    } default = Global;
}

config_enum! {
    /// `[merge_queue] conflict_handoff` — fate of a branch the fold can't land:
    /// `"agent"` (default) dispatches the agent to fix it, `"notify"`/`"manual"` don't.
    pub enum ConflictHandoff: "conflict handoff" {
        Agent = "agent",
        Notify = "notify",
        Manual = "manual" | "off" | "none",
    } default = Agent;
}
config_enum! {
    /// `[merge_queue] land_strategy` — how a branch's changes are committed onto
    /// the target during a fold. Every strategy advances the target ref only by
    /// object-DB fold + gate + CAS (never a working-tree merge), defers a whole
    /// branch on any conflict (no partial replays land), and is a no-op for a
    /// branch already an ancestor of the target.
    ///
    /// - `merge`  — today's behaviour: one 2-parent merge commit per branch.
    /// - `squash` — one single-parent commit carrying the merged tree.
    /// - `rebase` — the branch's own commits replayed one at a time in the object
    ///              database (linear history). Replayed commits keep their
    ///              original author; the committer is the ambient git identity,
    ///              exactly like `git rebase`.
    pub enum LandStrategy: "land strategy" {
        Merge = "merge",
        Squash = "squash",
        Rebase = "rebase" | "linear",
    } default = Merge;
}

config_enum! {
    /// `[merge_queue] on_landed` — what to do with a worktree whose branch just
    /// landed (only when `organize_folders = true`): `"off"` nothing, `"move"` file
    /// it into `merged_folder` and keep it there, `"expire"` the same but sweep it
    /// away once `merged_ttl_secs` has passed, `"detach"` remove the worktree but
    /// keep the branch, `"remove"` remove the worktree AND delete the branch now.
    pub enum OnLanded: "on landed" {
        Off = "off" | "none",
        Move = "move" | "folder",
        Expire = "expire" | "grace",
        Detach = "detach",
        Remove = "remove" | "cleanup" | "delete",
        // NB: `MergeQueueConfig::default()` sets `Expire`, which is the shipped
        // default; this enum-level default only applies where an `OnLanded` is
        // built standalone.
    } default = Off;
}

/// `[merge_queue]` — the local "fold-actor": fold worktree branches onto
/// `target_branch` in the object DB (no checkout); land clean, defer conflicts.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MergeQueueConfig {
    /// Master switch. When off, the `integrate`/`merge` commands are inert.
    pub enabled: bool,
    /// How a remote-host (sprite) worktree lands onto the target. See [`MergeRemoteMode`].
    pub remote_mode: MergeRemoteMode,
    /// Branch the fold advances. `"auto"` resolves it per repo (HEAD/default).
    pub target_branch: String,
    /// Shell command gating the CAS-advance. An empty command holds landing
    /// unless a commit- and target-bound trusted gate attestation matches.
    /// Keep it lean (e.g. `just test`): pre-push already ran clippy + test before enqueue.
    ///
    /// It runs in a **bare checkout of the folded tip with no dependencies
    /// installed** — no `node_modules`, no virtualenv, no `.direnv`. A command
    /// whose entry point is a project-local binary (`turbo`, `pytest` in a venv,
    /// a Go tool dir) will not resolve there; use `gate_setup_command` to
    /// provision it first. Rust works out of the box only because `cargo` is
    /// global.
    pub gate_command: String,
    /// Command run in the gate worktree BEFORE `gate_command`, to install the
    /// dependencies the gate needs (`pnpm install --frozen-lockfile`, `uv sync`,
    /// `bundle install`, …). Empty (default) skips it.
    ///
    /// It is **not** part of the pass/fail verdict: a non-zero exit is reported
    /// as a gate *environment* failure, never as "this branch breaks the build",
    /// so a broken setup can neither blame a branch nor wake the fixing agent.
    ///
    /// Runs on every gate invocation, including when a reused worktree is
    /// refreshed in place — so it must be idempotent and cheap when warm, which
    /// every real package manager's install command is. Running it only on
    /// worktree creation would silently rot the moment a lockfile changed.
    pub gate_setup_command: String,
    /// Maximum time allowed for `gate_setup_command`; defaults to 1800 seconds.
    /// Zero disables the deadline.
    /// Filesystem calls and uninterruptible process I/O cannot be preempted.
    pub gate_setup_timeout_secs: u64,
    /// Maximum time allowed for `gate_command`; defaults to 3600 seconds.
    /// Zero disables the deadline. A timeout is an infrastructure hold
    /// (`gate_error`), never a red build attributed to the branch.
    /// Filesystem calls and uninterruptible process I/O cannot be preempted.
    pub gate_timeout_secs: u64,
    /// Whether to run `gate_command` automatically. Disabling it does not
    /// authorize an ungated landing; only a matching trusted attestation can
    /// take the gate-skip path.
    pub gate_on: bool,
    /// Where the gate's commands run: `"off"` (default) on the host, or
    /// `"sealed"` inside the repo's sealed sandbox (network `none`, no
    /// credentials). Honoured only from global or trusted config; the
    /// `[workspace.<slug>.merge_queue]` layer may only raise it (THE-2200).
    pub gate_sandbox: GateSandbox,
    /// Reuse a stable per-repo gate worktree + `target/` between folds (warm rebuild); `false` ⇒ throwaway `/tmp` (always cold).
    pub gate_reuse_worktree: bool,
    /// `CARGO_TARGET_DIR` for the gate. Empty ⇒ `$XDG_STATE_HOME/thegn/gate/<repo>/target`.
    pub gate_target_dir: String,
    /// On a red gate, bisect to defer just the offending branch, not the batch.
    pub bisect_on_red: bool,
    /// Maximum number of gate attempts used to localize a red batch (zero disables diagnosis).
    pub diagnosis_max_gates: usize,
    /// Maximum aggregate wall time in seconds for red-batch diagnosis (zero disables diagnosis).
    pub diagnosis_timeout_secs: u64,
    /// Fold ONLY branches that were explicitly enqueued (`thegn merge add`),
    /// rather than every eligible worktree branch in the repo.
    ///
    /// On by default, because "eligible" is a far wider net than it reads: a
    /// worktree qualifies merely by being clean and not on the target, so
    /// finished work and a branch you are actively building are indistinguishable
    /// to the fold. Landing the latter is unrecoverable in the ways that matter —
    /// `on_landed = "remove"` then deletes the worktree, taking gitignored local
    /// state (`target/`, `.direnv`, env files) with it, and a branch nobody
    /// nominated has by definition not passed whatever review its author intended.
    ///
    /// This is also what every description of `thegn integrate` already promises:
    /// "drain the local merge queue". Off restores the historical fold-everything
    /// behavior; `thegn integrate --all` does it for one run without a config edit.
    pub require_enqueue: bool,
    /// Auto-commit uncommitted worktree work before folding (else skip dirty ones).
    pub snapshot_dirty: bool,
    /// Conflicts confined to these paths are regenerable, not handed to a human:
    /// an exact repo-relative path, or `**/<path>` for that path in any directory.
    /// A bare name matches only the repo root.
    ///
    /// Defaults to the common lockfiles across ecosystems, not just Rust's: a
    /// name costs nothing in a repo that doesn't have that file, and lockfile
    /// skew is precisely the conflict class worth automating — two branches that
    /// both touched the lockfile conflict textually while agreeing semantically.
    pub regenerate_paths: Vec<String>,
    /// Throwaway-worktree command rebuilding `regenerate_paths` to auto-land a
    /// lockfile-only conflict. Empty defers instead.
    pub regenerate_command: String,
    /// Paths removed from every folded tree, including clean merges. Conflicts
    /// confined to these paths fold clean. Uses exact paths, `**/<path>`, and
    /// `<dir>/**` for paths strictly under a directory. Empty disables stripping.
    pub strip_paths: Vec<String>,
    /// What to do with a deferred (conflicting) branch.
    pub conflict_handoff: ConflictHandoff,
    /// Headless CLI agent the driver runs in the branch's worktree to rebase/fix,
    /// then re-folds. Template `{prompt}`/`{branch}`/`{target}`; empty ⇒ notify.
    ///
    /// Placeholders are shell-quoted during substitution, so write them **bare**
    /// (`claude -p {prompt}`) — quoting one yourself delivers the value to the
    /// agent with literal quote characters attached.
    pub agent_command: String,
    /// A configured `[[agents]]`/`[[tools]]` entry to run headlessly, named
    /// instead of restating a command line. Its provider supplies the
    /// non-interactive flags (`claude` ⇒ `-p … --permission-mode acceptEdits`),
    /// so the agent is declared once. `agent_command` overrides this; with
    /// neither set the handoff degrades to notifying.
    pub agent: String,
    /// Queue driver: CAS-advance on green; off ⇒ stop at `ready` for a `merge land`.
    pub auto_land: bool,
    /// Agent-dispatch → re-fold cycles per branch before it's `needs_human`.
    pub agent_max_attempts: u32,
    /// Watchdog (seconds) for one agent invocation. 0 means the 6-hour ceiling, not unbounded; values over 30 days clamp to 30 days. After the agent process exits, its leftover group members get 15 s before being terminated.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub agent_timeout_secs: u64,
    /// Run the fixing agent INSIDE a sealed, credential-free sandbox. Set this
    /// to false only as an explicit trusted operator opt-out; the resulting
    /// host run is still credential-free but loses the filesystem/network
    /// boundary. See [`Self::agent_isolation_floor`].
    pub agent_sandbox: bool,
    /// Minimum honest isolation class the task must enter (default:
    /// `shared-kernel`, refusing on a miss). The queue floor can raise, but
    /// never weaken, the `[sandbox]` floor in force. A fail-closed miss is an
    /// infrastructure failure — the entry is held, never the branch blamed.
    pub agent_isolation_floor: crate::config::IsolationFloor,
    /// What happens when `agent_isolation_floor` can't be met. Autonomous
    /// handoffs default to `fail`; this cannot weaken the `[sandbox]` floor's
    /// miss policy.
    pub agent_on_floor_miss: crate::config::OnFloorMiss,
    /// Master switch for the merge-queue sidebar lifecycle — filing worktrees
    /// into folders as branches move through the queue, and removing a worktree
    /// once its branch lands cleanly (see `on_landed`). On by default; `false` ⇒
    /// fields below inert (today's manual behavior).
    pub organize_folders: bool,
    /// Folder for an enqueued (`queued`) worktree. Empty ⇒ don't file on enqueue.
    pub queued_folder: String,
    /// What to do with a worktree whose branch just landed (only when
    /// `organize_folders = true`):
    ///
    /// - `"off"` (aliases `"none"`) — nothing.
    /// - `"move"` (alias `"folder"`) — file the worktree into `merged_folder`
    ///   and leave it there indefinitely.
    /// - `"expire"` (alias `"grace"`) — file it into `merged_folder`, then remove
    ///   it (and its branch) once `merged_ttl_secs` has elapsed. **The default.**
    /// - `"detach"` — remove the worktree immediately, **keep** the branch.
    /// - `"remove"` (aliases `"cleanup"`, `"delete"`) — remove the worktree AND
    ///   delete the merged branch, immediately.
    ///
    /// Spelled out here rather than deferred to the enum, because this doc is
    /// what the generated JSON schema shows and a `[OnLanded]` rustdoc link is
    /// dead there. Worth knowing: removal deletes the branch ref (and its reflog
    /// with it) — the one irreversible-feeling step in an otherwise recoverable
    /// pipeline. The commits survive as ancestors of the target; choose `detach`
    /// to keep the branch name too. A worktree with uncommitted changes is never
    /// removed, and keeps its branch.
    ///
    /// `expire` is the default because the genuinely unrecoverable loss is not
    /// the branch ref — that is the merge commit's second parent — but the
    /// worktree DIRECTORY, whose gitignored contents (`target/`, `.direnv`, env
    /// files) exist nowhere else. A grace period makes a wrong land survivable.
    pub on_landed: OnLanded,
    /// How long a landed worktree survives in `merged_folder` before the sweep
    /// removes it, under `on_landed = "expire"`. `0` disables expiry (equivalent
    /// to `"move"`).
    ///
    /// The clock starts at the landing, read from the queue row's `updated_at` —
    /// no separate bookkeeping to drift. The sweep runs at startup and after each
    /// land, and on demand via `thegn merge sweep` / the `sweep-merged` action; it
    /// never removes a worktree that has become dirty again, so resuming work in a
    /// merged worktree keeps it.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub merged_ttl_secs: u64,
    /// Folder for a landed branch under `on_landed = "move"`/`"expire"`.
    /// Empty ⇒ don't file.
    pub merged_folder: String,
    /// Folder for a branch that fails to land. Empty ⇒ leave it in place.
    pub failed_folder: String,
    /// `[merge_queue.prompts]` — what the fixing agent is told, per blocker kind.
    pub prompts: MergeQueuePrompts,
    /// How a branch's changes are committed onto the target — `merge` (default),
    /// `squash`, or `rebase`. See [`LandStrategy`]. Overridable per workspace.
    pub land_strategy: LandStrategy,
    /// Template for the fold/land commit message (`merge`/`squash` only — `rebase`
    /// preserves each replayed commit's own message). Empty ⇒ the built-in
    /// `Merge branch '<b>' (fold-actor)`. Vars: `{branch}`, `{target}`,
    /// `{subjects}` (one `- subject` line per landed commit). Rendered by the same
    /// brace-var engine the agent prompts use; validated by `config validate`.
    pub land_message: String,
    /// Sign the fold/land commits thegn creates (`commit-tree -S`, honoring the
    /// active identity's `gpg.format`/`user.signingkey`). Off by default. Signing
    /// is always non-interactive: a would-prompt/agent-locked/missing-key failure
    /// stops the drain as an infrastructure error and never blames the branch.
    pub sign_commits: bool,
    /// Enable queue-private git rerere, trained from conflict-resolving merge
    /// commits and imported read-only from the repository's rr-cache. Off by
    /// default. A rerere-resolved merge still runs the gate before landing.
    pub rerere: bool,
    /// Resolved host-local heavy-gate policy. This is runtime plumbing from
    /// `[sandbox.limits]`, not a serialised `[merge_queue]` setting.
    #[serde(skip)]
    #[schemars(skip)]
    pub heavy_gate: crate::heavy_gate::Config,
}

/// `[merge_queue.prompts]` — the task prompt handed to the fixing agent, one
/// template per blocker kind. An empty template means "use thegn's built-in
/// instructions for that kind", so the whole table is optional and unsetting a
/// key restores the default rather than sending the agent an empty prompt.
///
/// Templates take `{var}` placeholders and are **not** shell-quoted (the prompt
/// is prose; the *command* template is what gets quoted). Unknown placeholders
/// are a configuration error — see `thegn config validate`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MergeQueuePrompts {
    /// Branch conflicts textually with the target. Vars: `{branch}`, `{target}`,
    /// `{worktree}`, `{paths}` (one `  - path` line each).
    pub conflict: String,
    /// Branch merges clean but the test gate is red. Vars: `{branch}`,
    /// `{target}`, `{worktree}`, `{log}` (the gate output tail).
    pub gate_failure: String,
}

impl MergeQueuePrompts {
    /// The configured template for a kind, or `None` to use the built-in.
    pub fn for_kind(&self, kind: crate::agent_task::TaskKind) -> Option<&str> {
        let t = match kind {
            crate::agent_task::TaskKind::MergeConflict => &self.conflict,
            crate::agent_task::TaskKind::GateFailure => &self.gate_failure,
            // The PR kinds belong to `[pr_queue.prompts]`; this table has no
            // opinion on them, so they always fall through to the built-in.
            k if k.is_pr() => return None,
            _ => return None,
        };
        (!t.trim().is_empty()).then_some(t.as_str())
    }

    /// The template actually used for a kind: the configured one, else built-in.
    pub fn resolve(&self, kind: crate::agent_task::TaskKind) -> &str {
        self.for_kind(kind)
            .unwrap_or_else(|| crate::agent_task::default_prompt(kind))
    }
}

impl Default for MergeQueueConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            remote_mode: MergeRemoteMode::default(),
            target_branch: "auto".to_string(),
            gate_command: String::new(),
            gate_setup_command: String::new(),
            gate_setup_timeout_secs: 1800,
            gate_timeout_secs: 3600,
            gate_on: true,
            gate_sandbox: GateSandbox::Sealed,
            gate_reuse_worktree: true,
            gate_target_dir: String::new(),
            bisect_on_red: true,
            diagnosis_max_gates: 8,
            diagnosis_timeout_secs: 3600,
            require_enqueue: true,
            snapshot_dirty: false,
            regenerate_paths: [
                // Rust
                "**/Cargo.lock",
                // JS/TS
                "**/pnpm-lock.yaml",
                "**/package-lock.json",
                "**/yarn.lock",
                "**/bun.lockb",
                // Python
                "**/poetry.lock",
                "**/uv.lock",
                "**/Pipfile.lock",
                // Go / Ruby / PHP
                "**/go.sum",
                "**/Gemfile.lock",
                "**/composer.lock",
            ]
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
            regenerate_command: String::new(),
            strip_paths: vec![".lane/**".to_string()],
            conflict_handoff: ConflictHandoff::default(),
            agent_command: String::new(),
            agent: String::new(),
            auto_land: true,
            agent_max_attempts: 2,
            agent_timeout_secs: 900,
            agent_sandbox: true,
            agent_isolation_floor: crate::config::IsolationFloor::SharedKernel,
            agent_on_floor_miss: crate::config::OnFloorMiss::Fail,
            organize_folders: true,
            queued_folder: "Merging".to_string(),
            on_landed: OnLanded::Expire,
            merged_ttl_secs: 7 * 24 * 60 * 60,
            merged_folder: "Merged".to_string(),
            failed_folder: "Needs attention".to_string(),
            prompts: MergeQueuePrompts::default(),
            land_strategy: LandStrategy::Merge,
            land_message: String::new(),
            sign_commits: false,
            rerere: false,
            heavy_gate: crate::heavy_gate::Config::default(),
        }
    }
}

/// A registered path's filesystem IDENTITY iff it is a live MAIN checkout (a
/// `.git` directory, or a bare `*.git` repository). Linked worktrees (`.git`
/// file), plain dir workspaces and removed clones are not repositories that
/// can make a trusted block ambiguous, and every spelling of one checkout
/// (symlink, bind mount, case-insensitive mount) shares one identity.
///
/// Metadata only — no Git subprocess — but it does `stat` a registered path,
/// so it runs ONLY for rows that derive the same key as the repository being
/// resolved (normally none). A dead network mount could block that stat; the
/// probe is therefore never run just to display something.
fn live_main_checkout(path: &str) -> Option<String> {
    #[cfg(test)]
    LIVE_CHECKOUT_PROBES.with(|probes| probes.set(probes.get() + 1));
    let path = Path::new(path);
    let git_dir = path.join(".git");
    if git_dir.is_dir() {
        let root_identity = crate::util::file_identity(path)?;
        let git_identity = crate::util::file_identity(&git_dir)?;
        return Some(format!("{root_identity}|{git_identity}"));
    }
    if path.extension().is_some_and(|ext| ext == "git") && path.join("HEAD").is_file() {
        let root_identity = crate::util::file_identity(path)?;
        return Some(format!("{root_identity}|{root_identity}"));
    }
    None
}

/// The legacy `[workspace.<slug>]` label for a repo, for display and UI
/// scoping only (runs `git rev-parse --show-toplevel`, with a `"repo"`
/// fallback).
///
/// **Not an authority selector.** Trusted overlay selection goes through
/// [`Config::workspace_overlay`] / [`Config::workspace_overlay_for_key`]
/// (THE-515), which refuse ambiguous keys and never fall back to `"repo"`.
pub fn workspace_slug(repo_root: &Path) -> String {
    let base = crate::util::slugify(&crate::repo::repo_name(repo_root));
    if base.is_empty() {
        "repo".to_string()
    } else {
        base
    }
}

/// An `Option`-per-field overlay of `[merge_queue]`, for the layers that refine
/// it per repo: `[workspace.<slug>] merge_queue` in the user's own config
/// (trusted) and a repo-root `.thegn.*` `[merge_queue]` (untrusted, clamped).
///
/// Every key in `[merge_queue]` describes a *repository* — its build tool, its
/// integration branch, its lockfiles — yet the table could only be set once for
/// every repo at once, so a repo that differed from the user's defaults could
/// only be handled with `--set` flags on every invocation.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MergeQueueOverlay {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_mode: Option<MergeRemoteMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_setup_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_setup_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_on: Option<bool>,
    /// May only raise `off` to `sealed` (see [`effective_gate_sandbox`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_sandbox: Option<GateSandbox>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_reuse_worktree: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_target_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bisect_on_red: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnosis_max_gates: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnosis_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_enqueue: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_dirty: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regenerate_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regenerate_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_handoff: Option<ConflictHandoff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_land: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub agent_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_sandbox: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_isolation_floor: Option<crate::config::IsolationFloor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_on_floor_miss: Option<crate::config::OnFloorMiss>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organize_folders: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_landed: Option<OnLanded>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub merged_ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_folder: Option<String>,
    /// Merged **field-wise**, not wholesale: a repo that overrides only the
    /// conflict prompt keeps the global gate-failure one. (An empty string means
    /// "built-in", so a wholesale replace would silently discard the other key.)
    #[serde(skip_serializing_if = "MergeQueuePromptsOverlay::is_empty")]
    pub prompts: MergeQueuePromptsOverlay,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub land_strategy: Option<LandStrategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub land_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sign_commits: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerere: Option<bool>,
}

/// The `Option`-per-field overlay of `[merge_queue.prompts]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MergeQueuePromptsOverlay {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_failure: Option<String>,
}

impl MergeQueuePromptsOverlay {
    pub fn is_empty(&self) -> bool {
        self.conflict.is_none() && self.gate_failure.is_none()
    }

    /// Apply present fields onto `base`. Exhaustively destructured for the same
    /// reason [`MergeQueueOverlay::apply`] is.
    pub fn apply(self, base: &mut MergeQueuePrompts) {
        let MergeQueuePromptsOverlay {
            conflict,
            gate_failure,
        } = self;
        if let Some(v) = conflict {
            base.conflict = v;
        }
        if let Some(v) = gate_failure {
            base.gate_failure = v;
        }
    }
}

impl MergeQueueOverlay {
    /// True when nothing is set (lets the carrying struct skip serialization).
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.remote_mode.is_none()
            && self.target_branch.is_none()
            && self.gate_command.is_none()
            && self.gate_setup_command.is_none()
            && self.gate_setup_timeout_secs.is_none()
            && self.gate_timeout_secs.is_none()
            && self.gate_on.is_none()
            && self.gate_sandbox.is_none()
            && self.gate_reuse_worktree.is_none()
            && self.gate_target_dir.is_none()
            && self.bisect_on_red.is_none()
            && self.diagnosis_max_gates.is_none()
            && self.diagnosis_timeout_secs.is_none()
            && self.require_enqueue.is_none()
            && self.snapshot_dirty.is_none()
            && self.regenerate_paths.is_none()
            && self.strip_paths.is_none()
            && self.regenerate_command.is_none()
            && self.conflict_handoff.is_none()
            && self.agent_command.is_none()
            && self.agent.is_none()
            && self.auto_land.is_none()
            && self.agent_max_attempts.is_none()
            && self.agent_timeout_secs.is_none()
            && self.agent_sandbox.is_none()
            && self.agent_isolation_floor.is_none()
            && self.agent_on_floor_miss.is_none()
            && self.organize_folders.is_none()
            && self.queued_folder.is_none()
            && self.on_landed.is_none()
            && self.merged_ttl_secs.is_none()
            && self.merged_folder.is_none()
            && self.failed_folder.is_none()
            && self.prompts.is_empty()
            && self.land_strategy.is_none()
            && self.land_message.is_none()
            && self.sign_commits.is_none()
            && self.rerere.is_none()
    }

    /// Apply present fields onto `base` (present wins, absent inherits).
    ///
    /// Destructured exhaustively on purpose — no `..`. A field added to
    /// `MergeQueueConfig` later must fail to compile here rather than be
    /// silently dropped from the per-repo layers, which is the same discipline
    /// `config_resolve::classify_repo_overlay` uses for the sandbox overlay.
    pub fn apply(self, base: &mut MergeQueueConfig) {
        let MergeQueueOverlay {
            enabled,
            remote_mode,
            target_branch,
            gate_command,
            gate_setup_command,
            gate_setup_timeout_secs,
            gate_timeout_secs,
            gate_on,
            gate_sandbox,
            gate_reuse_worktree,
            gate_target_dir,
            bisect_on_red,
            diagnosis_max_gates,
            diagnosis_timeout_secs,
            require_enqueue,
            snapshot_dirty,
            regenerate_paths,
            strip_paths,
            regenerate_command,
            conflict_handoff,
            agent_command,
            agent,
            auto_land,
            agent_max_attempts,
            agent_timeout_secs,
            agent_sandbox,
            agent_isolation_floor,
            agent_on_floor_miss,
            organize_folders,
            queued_folder,
            on_landed,
            merged_ttl_secs,
            merged_folder,
            failed_folder,
            prompts,
            land_strategy,
            land_message,
            sign_commits,
            rerere,
        } = self;
        prompts.apply(&mut base.prompts);
        if let Some(v) = agent {
            base.agent = v;
        }
        if let Some(v) = enabled {
            base.enabled = v;
        }
        if let Some(v) = remote_mode {
            base.remote_mode = v;
        }
        if let Some(v) = target_branch {
            base.target_branch = v;
        }
        if let Some(v) = gate_command {
            base.gate_command = v;
        }
        if let Some(v) = gate_setup_command {
            base.gate_setup_command = v;
        }
        if let Some(v) = gate_setup_timeout_secs {
            base.gate_setup_timeout_secs = v;
        }
        if let Some(v) = gate_timeout_secs {
            base.gate_timeout_secs = v;
        }
        if let Some(v) = gate_on {
            base.gate_on = v;
        }
        // Raise-only: a per-repo layer never lowers a sealed gate.
        base.gate_sandbox = effective_gate_sandbox(base.gate_sandbox, gate_sandbox);
        if let Some(v) = gate_reuse_worktree {
            base.gate_reuse_worktree = v;
        }
        if let Some(v) = gate_target_dir {
            base.gate_target_dir = v;
        }
        if let Some(v) = bisect_on_red {
            base.bisect_on_red = v;
        }
        if let Some(v) = diagnosis_max_gates {
            base.diagnosis_max_gates = v;
        }
        if let Some(v) = diagnosis_timeout_secs {
            base.diagnosis_timeout_secs = v;
        }
        if let Some(v) = require_enqueue {
            base.require_enqueue = v;
        }
        if let Some(v) = snapshot_dirty {
            base.snapshot_dirty = v;
        }
        if let Some(v) = regenerate_paths {
            base.regenerate_paths = v;
        }
        if let Some(v) = strip_paths {
            base.strip_paths = v;
        }
        if let Some(v) = regenerate_command {
            base.regenerate_command = v;
        }
        if let Some(v) = conflict_handoff {
            base.conflict_handoff = v;
        }
        if let Some(v) = agent_command {
            base.agent_command = v;
        }
        if let Some(v) = auto_land {
            base.auto_land = v;
        }
        if let Some(v) = agent_max_attempts {
            base.agent_max_attempts = v;
        }
        if let Some(v) = agent_timeout_secs {
            base.agent_timeout_secs = v;
        }
        if let Some(v) = agent_sandbox {
            base.agent_sandbox = v;
        }
        if let Some(v) = agent_isolation_floor {
            base.agent_isolation_floor = v;
        }
        if let Some(v) = agent_on_floor_miss {
            base.agent_on_floor_miss = v;
        }
        if let Some(v) = organize_folders {
            base.organize_folders = v;
        }
        if let Some(v) = queued_folder {
            base.queued_folder = v;
        }
        if let Some(v) = on_landed {
            base.on_landed = v;
        }
        if let Some(v) = merged_ttl_secs {
            base.merged_ttl_secs = v;
        }
        if let Some(v) = merged_folder {
            base.merged_folder = v;
        }
        if let Some(v) = failed_folder {
            base.failed_folder = v;
        }
        if let Some(v) = land_strategy {
            base.land_strategy = v;
        }
        if let Some(v) = land_message {
            base.land_message = v;
        }
        if let Some(v) = sign_commits {
            base.sign_commits = v;
        }
        if let Some(v) = rerere {
            base.rerere = v;
        }
    }
}

/// `[replay]` — per-pane time-travel recording. Every byte a pane emits is
/// appended to a bounded in-memory ring with periodic keyframe markers, so the
/// user can scrub a pane's history like a video (`Alt+r`) and search for any
/// string that ever appeared on screen — including inside full-screen apps
/// (vim/htop) whose output never reaches scrollback. On by default; bounded by
/// both a byte and a duration budget. When `enabled = false` no ring is
/// allocated and `PtyPane::feed` does a single null check (free when off).
/// Distinct from the whole-session asciinema `Recorder` (`Ctrl+Alt+r`).
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ReplayConfig {
    /// Master switch. Off ⇒ no recording ring, zero allocation.
    pub enabled: bool,
    /// Per-pane byte budget for the ring; oldest events (and any keyframe whose
    /// byte range no longer exists) are evicted past this. Each entry and each
    /// keyframe marker is charged 64 bytes of overhead on top of its payload, and
    /// the first chunk always needs a marker, so budgets below 2x that overhead
    /// (128 bytes) record nothing.
    pub max_bytes_per_pane: u64,
    /// Per-pane duration budget in seconds; events older than this are evicted.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub max_duration_secs: u64,
    /// Capture a keyframe marker after this many ms of activity …
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_MILLIS"))]
    pub keyframe_interval_ms: u64,
    /// … or after this many bytes, whichever comes first.
    pub keyframe_interval_bytes: u64,
    /// During playback, a gap larger than this (ms) between recorded events is
    /// collapsed to a short constant so idle stretches don't stall the scrub.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_MILLIS"))]
    pub idle_threshold_ms: u64,
    /// Mirror each pane's ring to `$XDG_STATE_HOME/thegn/replay/<session>/
    /// <pane>.tgr` on an off-loop writer thread, so scrubbing reaches into the
    /// previous run after a restart. Off by default — the one feature with real
    /// disk cost.
    pub persist: bool,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes_per_pane: 8 * 1024 * 1024,
            max_duration_secs: 1800,
            keyframe_interval_ms: 4000,
            keyframe_interval_bytes: 262144,
            idle_threshold_ms: 1000,
            persist: false,
        }
    }
}

/// `[recording]` — daemon-side asciicast recording of one session's PTY output
/// (`sessions.record` / `thegn session record`). Distinct from the client-side
/// whole-UI `Recorder` (`Ctrl+Alt+r`) and from the per-pane time-travel
/// `[replay]` ring: this records a single daemon session's raw output to a
/// `.cast` file that keeps growing while every client is detached. Nothing is
/// recorded until a write-scoped client explicitly starts it; the keys here are
/// paths and limits only (no credentials).
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RecordingConfig {
    /// Where `.cast` files are written. A nonblank value is trimmed and used
    /// as the directory, with a leading `~` or `~/` expanded against a real
    /// absolute `$HOME` in native path bytes. The remainder stays beneath that
    /// home even when separators repeat (`~//casts` is `$HOME/casts`). Empty
    /// or whitespace-only ⇒ the per-profile default
    /// `$XDG_STATE_HOME/thegn/recordings` (directory `0700`, files `0600`).
    pub dir: String,
    /// Size cap per recording, in bytes. When a recording reaches this the
    /// writer finalizes a valid `.cast` (status reports the cap was hit) rather
    /// than filling the disk; the session itself is unaffected. `0` ⇒ no cap.
    pub max_bytes: u64,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            dir: String::new(),
            max_bytes: 256 * 1024 * 1024,
        }
    }
}

impl RecordingConfig {
    /// The directory `.cast` files are written to: the configured `dir` if set,
    /// else the per-profile default `$XDG_STATE_HOME/thegn/recordings`. Shared by
    /// the daemon recorder and the replay-ring export so both land in one place.
    ///
    /// A leading `~` is expanded like every other path key, but against a real
    /// absolute home and in native path bytes. Left literal, `dir = "~/casts"`
    /// named a `~` directory under whatever directory the daemon was started
    /// in, so raw terminal output could land inside a repository checkout. A
    /// slash-prefixed suffix (`~//tmp`) must stay under the home prefix instead
    /// of letting `join` replace it with `/tmp`, and when no usable home is
    /// available (empty/unset HOME yields `/`) the per-profile default wins
    /// rather than chmod'ing or writing under a filesystem root.
    pub fn resolved_dir(&self) -> std::path::PathBuf {
        let home = util::home();
        let fallback = util::xdg_state_home().join("thegn").join("recordings");
        self.resolved_dir_for(recording_home(Some(&home)), fallback)
    }

    fn resolved_dir_for(&self, home: Option<&Path>, fallback: PathBuf) -> PathBuf {
        let configured = self.dir.trim();
        if configured.is_empty() {
            return fallback;
        }
        resolve_recording_dir(configured, home).unwrap_or(fallback)
    }
}

fn resolve_recording_dir(dir: &str, home: Option<&Path>) -> Option<PathBuf> {
    let Some(rest) = dir.strip_prefix("~/") else {
        if dir == "~" {
            return recording_home(home).map(|home| home.to_path_buf());
        }
        return Some(PathBuf::from(dir));
    };
    let home = recording_home(home)?;
    let rest = rest.trim_start_matches(['/', std::path::MAIN_SEPARATOR]);
    let mut path = home.to_path_buf();
    if !rest.is_empty() {
        path.push(rest);
    }
    Some(path)
}

/// A home a recording directory may be anchored to: absolute and not a
/// filesystem root. `util::home` falls back to `/` (or `C:\`) when HOME is
/// empty or unset, and joining onto that would spread casts over the root.
fn recording_home(home: Option<&Path>) -> Option<&Path> {
    home.filter(|home| {
        home.is_absolute()
            && home
                .components()
                .any(|component| matches!(component, std::path::Component::Normal(_)))
    })
}

#[cfg(test)]
mod recording_config_tests {
    use super::RecordingConfig;

    fn test_home() -> std::path::PathBuf {
        if cfg!(windows) {
            std::path::PathBuf::from(r"C:\Users\alice")
        } else {
            std::path::PathBuf::from("/home/alice")
        }
    }

    #[test]
    fn resolved_dir_uses_override_or_the_profile_default() {
        // An explicit dir wins (trimmed).
        let cfg = RecordingConfig {
            dir: "  /tmp/casts  ".to_string(),
            max_bytes: 0,
        };
        assert_eq!(cfg.resolved_dir(), std::path::PathBuf::from("/tmp/casts"));
        // Empty ⇒ the per-profile recordings dir.
        let cfg = RecordingConfig::default();
        assert!(cfg.resolved_dir().ends_with("thegn/recordings"));
    }
    #[test]
    fn resolved_dir_expands_a_leading_tilde() {
        // `~/casts` must not become a literal `~` directory relative to the
        // daemon's working directory (which may be a repository checkout).
        let home = test_home();
        let fallback = std::path::PathBuf::from("/fallback/recordings");
        for (dir, want) in [
            ("~/casts", home.join("casts")),
            ("  ~/casts  ", home.join("casts")),
            ("~//tmp", home.join("tmp")),
            ("~", home.clone()),
        ] {
            let cfg = RecordingConfig {
                dir: dir.to_string(),
                max_bytes: 0,
            };
            let got = cfg.resolved_dir_for(Some(&home), fallback.clone());
            assert_eq!(got, want, "{dir:?}");
            assert!(!got.starts_with("~"), "{dir:?} stayed literal: {got:?}");
        }
    }

    #[test]
    fn resolved_dir_expands_repeated_separators_beneath_home() {
        let home = test_home();
        let fallback = std::path::PathBuf::from("/fallback/recordings");
        let cfg = RecordingConfig {
            dir: " ~///casts/z ".to_string(),
            max_bytes: 0,
        };
        assert_eq!(
            cfg.resolved_dir_for(Some(&home), fallback),
            home.join("casts").join("z")
        );
    }

    #[test]
    fn resolved_dir_falls_back_when_home_is_not_usable() {
        let cfg = RecordingConfig {
            dir: "~".to_string(),
            max_bytes: 0,
        };
        let fallback = std::path::PathBuf::from("/fallback/recordings");
        for home in [
            None,
            Some(std::path::Path::new("/")),
            Some(std::path::Path::new("relative")),
        ] {
            assert_eq!(
                cfg.resolved_dir_for(home, fallback.clone()),
                fallback,
                "{home:?}"
            );
        }
    }

    #[test]
    fn resolved_dir_preserves_non_utf8_home_bytes() {
        let Some(home) = crate::testenv::path_from_bytes(b"/home/alice-\xff") else {
            return;
        };
        let fallback = std::path::PathBuf::from("/fallback/recordings");
        for (dir, want) in [("~", home.clone()), ("~/casts", home.join("casts"))] {
            let cfg = RecordingConfig {
                dir: dir.to_string(),
                max_bytes: 0,
            };
            assert_eq!(
                cfg.resolved_dir_for(Some(&home), fallback.clone()),
                want,
                "{dir:?}"
            );
        }
    }
}

/// `[clipboard]` — explicit-action clipboard **image** paste (THE-24). Copy a
/// screenshot, invoke `paste-image` (or the `"+` register when the clipboard
/// holds no text), and thegn reads the image **once**, size-gates it, drops it
/// as a generated-name PNG — locally, or streamed over the pane worktree's
/// existing ssh control channel for a remote pane — then pastes the file's
/// absolute path. The clipboard is read ONLY inside the explicit action: there
/// is no watcher, no timer, no read at startup/focus (a clipboard is a
/// cross-app secrets channel; silent reads are the exfil primitive). Text paste
/// is unaffected and always wins when both text and an image are present.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ClipboardConfig {
    /// Text included by the `copy-pane` action: the visible screen or full
    /// retained scrollback history. Scrollback copies use the clipboard payload cap.
    pub copy_pane: CopyPaneMode,
    /// Master switch for image paste. `false` ⇒ `paste-image` is inert and the
    /// `"+` register never falls back to an image read. Text paste is unchanged.
    pub image_paste: bool,
    /// Refuse a clipboard image larger than this many bytes (default 10 MiB).
    /// Enforced **before** any file is written or streamed — a hard gate that
    /// bounds how much one paste can move off the machine.
    pub max_image_bytes: u64,
    /// Confined remote drop directory (created mode 0700 in the target user's
    /// own account). A leading `~` is expanded via the remote `$HOME`.
    /// `$XDG_RUNTIME_DIR` is deliberately not the default — it is unreliable over
    /// non-login ssh.
    pub remote_dir: String,
    /// Age (hours) past which a drop file is swept on the next paste. The sweep
    /// is age-based and piggybacks each paste — no background timer (0%-idle).
    pub keep_hours: u64,
    /// Persist yank registers (copied text) to the state database so they
    /// survive a restart. Default `false`: registers live in memory only, and
    /// any register rows left by an earlier build are deleted at startup. Copied
    /// text can carry secrets, so retention on disk is opt-in.
    pub persist_registers: bool,
    /// Allow pane OSC 52 sets to write the outer terminal clipboard. Default
    /// `false`: enabling this is explicit user consent for pane output to
    /// change the clipboard; OSC 52 reads remain unsupported.
    pub allow_pane_writes: bool,
    /// Copy text as soon as a mouse selection ends (drag, double or triple
    /// click), to the clipboard and to the PRIMARY selection where there is
    /// one. `false`: selecting only highlights; the copy key copies.
    pub copy_on_select: bool,
    /// The characters that end a word when a double click selects one. Blank
    /// cells are spaces, so keep the space in this list.
    pub word_separators: String,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            copy_pane: CopyPaneMode::default(),
            image_paste: true,
            max_image_bytes: 10 * 1024 * 1024,
            remote_dir: "~/.cache/thegn/paste".to_string(),
            keep_hours: 24,
            persist_registers: false,
            allow_pane_writes: false,
            copy_on_select: true,
            word_separators: ",│`|:\"' ()[]{}<>\t".to_string(),
        }
    }
}

impl ClipboardConfig {
    /// Clamp nonsensical values (a per-field guard mirroring `[metrics]`). Kept
    /// separate so it is unit-testable and runs from [`Config::post_process`].
    pub(crate) fn normalize(&mut self) {
        // 0 would refuse every paste; the disable switch is `image_paste`, not a
        // silently-broken cap, so restore the shipped default.
        if self.max_image_bytes == 0 {
            self.max_image_bytes = ClipboardConfig::default().max_image_bytes;
        }
        // 0 would make the sweep eligible to delete the file we just wrote (and
        // `-mmin +0` on the remote deletes anything ≥1 min old); keep ≥ 1 hour.
        self.keep_hours = self.keep_hours.max(1);
        // An empty dir would `mkdir -p ""`; fall back to the default.
        if self.remote_dir.trim().is_empty() {
            self.remote_dir = ClipboardConfig::default().remote_dir;
        }
    }
}

config_enum! {
    /// `[media] backend` — how thegn talks to your player. `"auto"` (the
    /// default) picks the right backend for the current OS: Linux → MPRIS,
    /// Windows → SMTC, macOS → AppleScript. `"none"` disables. `"mpris"` is the
    /// Linux D-Bus standard (native `zbus`, `playerctl` CLI fallback) covering
    /// Spotify desktop, mpv, ncspot, VLC, cmus, …; `"mpd"` (alias `"mpc"`) talks
    /// MPD directly (mpd/mpc/rmpc/ncmpcpp, no `mpd-mpris` bridge); `"mpv"` drives
    /// one mpv over JSON IPC. `"smtc"` = Windows SMTC; `"applescript"` = macOS
    /// Music/Spotify. `"spotify"` and `"jellyfin"` are reserved. Spotify desktop
    /// and spotifyd remain supported through MPRIS/SMTC/AppleScript. `"auto"` composes every source on the
    /// OS (Linux: MPRIS + MPD + mpv) and shows whatever is actually playing; a
    /// backend on the wrong OS is inert.
    pub enum MediaBackendKind: "media backend" {
        Auto = "auto",
        None = "none" | "off",
        Mpris = "mpris" | "dbus" | "playerctl",
        Mpv = "mpv",
        Mpd = "mpd" | "mpc",
        Smtc = "smtc" | "windows" | "gsmtc",
        AppleScript = "applescript" | "macos" | "osascript",
        // Reserved: Spotify Web API/library support is not implemented.
        Spotify = "spotify" reserved,
        // Reserved: no Jellyfin backend exists yet.
        Jellyfin = "jellyfin" reserved,
    } default = Auto;
}

config_enum! {
    /// The action bound to a bare "media" key / the play-pause toggle's sibling.
    /// Mostly informational today (each transport op has its own action id); kept
    /// so a single configurable "media key" can be wired later.
    pub enum MediaDefaultAction: "media default action" {
        PlayPause = "play_pause" | "toggle",
        Next = "next",
        Previous = "previous" | "prev",
        VolumeUp = "volume_up",
        VolumeDown = "volume_down",
    } default = PlayPause;
}

/// `[media]` — media-player control. The shell never depends on this; it is
/// strictly additive. Defaults on with the `mpris` backend, which degrades to
/// inert (no badge, no watcher) wherever D-Bus and `playerctl` are both absent.
/// When `enabled`, the host resolves the configured `backend` and surfaces a
/// now-playing statusbar badge, a panel section, transport keybinds, and
/// playlist/player pickers. Only the selected backend's sub-table is consulted.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MediaConfig {
    /// Master switch. `false` ⇒ no watcher, no badge, no panel section, and all
    /// `media-*` actions are inert.
    pub enabled: bool,
    /// Which control backend to use.
    pub backend: MediaBackendKind,
    /// Preferred players (bus-name tails, e.g. `["spotify", "mpv"]`) when several
    /// expose MPRIS at once; the first match wins. Empty ⇒ pick the first player
    /// that is actively playing, else the first available.
    pub players_priority: Vec<String>,
    /// Reserved single-"media key" action (each transport op already has its own
    /// bindable action id).
    pub default_action: MediaDefaultAction,
    /// Volume step (0.0..=1.0) applied by `media-volume-up`/`-down`.
    pub volume_step: f64,
    /// Seek step (seconds) applied by `media-seek-forward`/`-back` for audio.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub seek_step_secs: u64,
    /// Larger seek step (seconds) used when the loaded media is a video, where
    /// coarser skipping is the norm.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub seek_step_video_secs: u64,
    /// Render cover art in the docked Now-Playing panel when the backend + terminal
    /// support it (kitty/sixel graphics; falls back to blocks otherwise).
    pub show_art: bool,
    /// Open the Now-Playing overlay when the statusbar media badge is clicked.
    pub overlay_on_badge_click: bool,
    /// Fallback poll cadence (seconds) for backends without a push-signal stream
    /// (mpv IPC / `playerctl`). The native MPRIS path uses D-Bus signals instead,
    /// so this never fires for it (preserving the ~0%-idle contract).
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub poll_interval_secs: u64,
    pub mpv: MpvMediaConfig,
    pub mpd: MpdMediaConfig,
}

impl Default for MediaConfig {
    fn default() -> Self {
        MediaConfig {
            enabled: true,
            backend: MediaBackendKind::Auto,
            players_priority: Vec::new(),
            default_action: MediaDefaultAction::PlayPause,
            volume_step: 0.05,
            seek_step_secs: 10,
            seek_step_video_secs: 30,
            show_art: true,
            overlay_on_badge_click: true,
            poll_interval_secs: 3,
            mpv: MpvMediaConfig::default(),
            mpd: MpdMediaConfig::default(),
        }
    }
}

/// `[usage]` — the AI-account usage tracker (roadmap V 300). A statusbar badge,
/// a detail overlay (`open-usage`), and a System-tab panel section showing each
/// configured account's rate-limit windows (session / weekly / …) as usage bars,
/// modeled on orca. Reads each harness's local state: Codex from its rollout
/// files (offline), Claude + Antigravity by reading the locally-stored OAuth
/// token and making a lightweight authenticated request, gated behind
/// `allow_network`. AI features are strictly additive; this never affects the
/// AI-free shell.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct UsageConfig {
    /// Master switch. On by default; set to `false` to turn off usage tracking.
    /// `false` ⇒ no badge, no panel section, no gathering, and the
    /// `open-usage` overlay reports the feature off.
    pub enabled: bool,
    /// Allow live usage fetches for Antigravity and the explicitly unsupported
    /// Claude OAuth fallback when no usable status-line snapshot exists. Claude's
    /// `/api/oauth/usage` endpoint is undocumented, and Anthropic documents
    /// subscription OAuth for native apps; enabling this path is explicit consent
    /// to use an unsupported third-party integration.
    ///
    /// **Off by default**: thegn does not read Claude or Antigravity OAuth
    /// tokens until the user opts in. Claude's documented status-line snapshot
    /// is read locally; without a usable snapshot Claude is unknown unless the
    /// user explicitly accepts the legacy token path. Codex quota comes from
    /// the local app-server and never contacts OpenAI directly.
    pub allow_network: bool,
    /// Account labels or credential-home paths omitted from the Usage overlay
    /// and statusbar badge. The overlay's `t` key can reveal them temporarily.
    pub hidden: Vec<String>,
    /// Show the statusbar badge. The badge is the always-on affordance; turn it
    /// off to keep the overlay and panel section without spending bar width.
    pub statusbar: bool,
    /// Which Claude window drives the statusbar gauge: `"general"` selects
    /// the all-model window, `"worst"` considers every window, and any other
    /// value selects a window by its exact provider label.
    pub statusbar_window: String,
    /// Account label to pin for the statusbar gauge. Empty prefers the Claude
    /// account matching the running profile name, then the first Claude account.
    pub statusbar_account: String,
    /// Percent used at which a window turns amber.
    pub warn_percent: f32,
    /// Percent used at which a window turns red.
    pub crit_percent: f32,
    /// Scan the profile roots for additional credential homes, so several logins
    /// are tracked without configuring each one. `false` ⇒ only the harness's
    /// own default homes, explicit `[usage] codex_homes` and
    /// `[[usage.accounts]]` / `[[accounts]]`.
    pub discover_profiles: bool,
    /// Aggregate token counts from the harnesses' local transcripts.
    ///
    /// Host-wide only, and deliberately so: transcript records carry no account
    /// field, and profiles routinely share one transcript directory — so these
    /// totals cannot honestly be attributed to an account, and the UI labels
    /// them as host-wide rather than filing them under a row.
    pub token_rollups: bool,
    /// Days of usage history to keep for the sparkline and the reset forecast.
    /// `0` disables history (and the forecast with it).
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_DAYS"))]
    pub history_days: u32,
    /// Poll cadence in seconds. Floored at 60 no matter what is written here, so
    /// a stray `0` can't spin a poll loop against the provider's own rate limit.
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub poll_interval_secs: u64,
    /// Which harnesses to track (`"codex"`, `"claude"`, `"antigravity"`). Order is
    /// the display order; an unknown id is ignored.
    pub providers: Vec<String>,
    /// Directories whose immediate children are scanned for credential homes
    /// when `discover_profiles` is on. `~` expanded. A child counts as a home
    /// when it contains the provider's auth marker, at the child itself or one
    /// level in (so both `<root>/work` and `<root>/work/.claude` are found).
    pub profile_roots: Vec<String>,
    /// Extra Codex credential homes (`CODEX_HOME` directories) to track, `~`
    /// expanded. Added to both `$CODEX_HOME` and `~/.codex` (each is tracked when
    /// it exists); a home with no `auth.json` is reported as signed out.
    pub codex_homes: Vec<String>,
    /// Extra credential homes to track, and overrides for discovered ones.
    /// See [`crate::usage::UsageAccount`].
    pub accounts: Vec<crate::usage::UsageAccount>,
    /// `[usage.alerts]` — warn when a window approaches its limit.
    pub alerts: crate::usage::UsageAlertsConfig,
}

impl Default for UsageConfig {
    fn default() -> Self {
        UsageConfig {
            enabled: true,
            allow_network: false,
            hidden: Vec::new(),
            statusbar: true,
            statusbar_window: "general".into(),
            statusbar_account: String::new(),
            warn_percent: crate::usage::DEFAULT_WARN_PERCENT,
            crit_percent: crate::usage::DEFAULT_CRIT_PERCENT,
            discover_profiles: true,
            token_rollups: true,
            history_days: 14,
            poll_interval_secs: 300,
            providers: vec!["codex".into(), "claude".into(), "antigravity".into()],
            // Claude Code's own multi-account convention. Harmless when absent.
            profile_roots: vec!["~/.claude-profiles".into()],
            codex_homes: Vec::new(),
            accounts: Vec::new(),
            alerts: crate::usage::UsageAlertsConfig::default(),
        }
    }
}

impl UsageConfig {
    /// The poll cadence actually used, floored so a `0` in config can't turn the
    /// ticker into a hot loop against the provider's endpoint. Mirrors the same
    /// guard on `[calendar] refresh_interval_secs`.
    pub fn effective_poll_secs(&self) -> u64 {
        self.poll_interval_secs.max(60)
    }

    /// Fold `[usage.alerts]` with the bar-coloring thresholds: an all-zero
    /// `used` rule inherits `warn_percent` / `crit_percent`, so those lines have
    /// exactly one place to be set and the alerts cannot disagree with the
    /// colors the user is looking at. Mirrors `StatsConfig::effective_alerts`.
    pub fn effective_alerts(&self) -> crate::usage::UsageAlertsConfig {
        let mut out = self.alerts.clone();
        if out.used.warn <= 0.0 && out.used.critical <= 0.0 {
            out.used = resource_alert::AlertRule {
                warn: self.warn_percent,
                critical: self.crit_percent,
            };
        }
        out
    }
}

// `MediaConfig`'s inherent impls (`resolve_opts`, `seek_step`) live in the
// `config_media` sibling module to keep this ratcheted god-file from growing.

/// `[media.mpv]` — mpv JSON-IPC backend. Point `socket` at the path mpv was
/// launched with via `--input-ipc-server=<path>`.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MpvMediaConfig {
    pub socket: String,
}

impl Default for MpvMediaConfig {
    fn default() -> Self {
        MpvMediaConfig {
            socket: "/tmp/mpvsocket".into(),
        }
    }
}

// `[media.mpd]`'s `MpdMediaConfig` lives in the `config_media` sibling module to
// keep this ratcheted god-file from growing.
pub use crate::config_media::MpdMediaConfig;

/// `[mcp.serve]` (and its `[profiles.<p>.mcp_serve]` / `[workspace.<slug>.mcp_serve]`
/// overlays) — the ceiling on the scopes `thegn mcp serve` grants its live-state
/// tools. Resolution is **clamp-only** and lives in one tested place,
/// [`crate::control::resolve_serve_scopes`]: the global ceiling, narrowed by the
/// profile overlay, narrowed by the workspace overlay, with `--scopes`
/// intersecting last — an inner level may only narrow the outer.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(default)]
pub struct McpServeConfig {
    /// The scopes this level grants (`["read"]`, `["read", "write"]`, or `[]` to
    /// serve docs tools only). **Absent** (the field omitted) means this level
    /// does not clamp; **present-but-unknown** entries fail closed to the empty
    /// set rather than widening.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    /// Named `[env.*]` environments that MCP callers may select for a
    /// worktree or agent dispatch. Empty is default-deny.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_envs: Vec<String>,
}

impl McpServeConfig {
    fn is_default(&self) -> bool {
        self.scopes.is_none() && self.allowed_envs.is_empty()
    }

    /// This level's contribution to scope resolution: `None` when absent (does
    /// not clamp), else the parsed set (an all-unknown list yields the empty
    /// set — fail-closed). Feeds [`crate::control::resolve_serve_scopes`].
    pub fn scope_set(&self) -> Option<crate::control::ScopeSet> {
        self.scopes
            .as_ref()
            .map(|v| crate::control::ScopeSet::parse(&v.join(",")))
    }
}
/// `[mcp]` — thegn's own MCP endpoint settings, distinct from the
/// `[mcp_servers.<name>]` list of servers thegn hands to agents.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(default)]
pub struct McpConfig {
    /// Explicitly allow the `sessions_search` tool to return redacted terminal
    /// history to MCP clients with `read` scope. Defaults to false because
    /// pane output can contain private text.
    #[serde(default)]
    pub terminal_search: bool,
    /// `[mcp.serve]` — the global scope ceiling for `thegn mcp serve`.
    #[serde(skip_serializing_if = "McpServeConfig::is_default")]
    pub serve: McpServeConfig,
}

impl McpConfig {
    fn is_default(&self) -> bool {
        !self.terminal_search && self.serve.is_default()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct NamedCommand {
    pub name: String,
    pub command: String,
    /// Ordered alternate harness/account/model choices for this agent role.
    /// An empty list preserves the historical single-backend launch shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backends: Vec<AgentBackend>,
    /// Role-level backend failover policy (`[agents.failover]`).
    #[serde(default)]
    pub failover: AgentFailoverConfig,
    /// Internal launch parameters carried after selecting a named backend.
    /// This is not a config key; effort is configured only on `AgentBackend`.
    #[serde(skip)]
    pub params: AgentBackendParams,
    /// Optional list of hint overrides for the statusbar when this tool is focused.
    #[serde(default)]
    pub hints: Vec<CommandHint>,
    /// Optional account-provider id (`"codex"`, `"claude"`) for client-side
    /// account switching. When unset, the provider is inferred from the
    /// command's program basename. See [`crate::account`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The harness id (`"claude"`, `"codex"`, `"pi"`, `"aider"`) that shapes
    /// this entry's launch: its headless form and its model flag. Takes
    /// precedence over `provider` (which it usually equals — set one); when
    /// both are set they must agree. Unset = `provider`, else the command's
    /// program basename. See [`crate::harness`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// The model this entry runs, appended through the harness's model flag
    /// (`claude --model X`, `codex -m X`, `pi --model provider/id`). Unset =
    /// the harness's own default. A `[[pipeline.stages]] model` overrides it
    /// per stage. A model on a harness with no model flag is a config error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Environment overlay for this entry's process, applied last (after the
    /// sandbox/identity env). Values expand through the secret indirection
    /// (`env:VAR` / `file:PATH`) — never store raw secrets. This is how one
    /// entry is pinned to an account (`CLAUDE_CONFIG_DIR = "…"`) or a pi home
    /// (`PI_CODING_AGENT_DIR`). A stage's `env` is layered on top, key by key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Tool allow-list granted to this entry's launches, command-scoped: it
    /// rides the harness's own per-process mechanism (claude: `--settings`
    /// with `permissions.allow`, merged with — never replacing — the user's
    /// and repository's settings) and is never written into the worktree. A
    /// harness with no such mechanism refuses the launch (fail closed). Empty
    /// = no grant. A stage's `permissions` replaces (not merges) this list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
    /// Resume this agent's most recent session on session resurrection, when its
    /// harness supports resume, instead of launching it cold. Off unless set; the
    /// built-in `claude` entry and the agents the welcome tour writes turn it on. If
    /// no session can be discovered for the worktree, resurrection falls back to
    /// a cold launch. See [`crate::harness`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume: bool,
    /// Opt in to routing this command's model traffic through the local model
    /// proxy (`[model_proxy]`). At spawn thegn probes the proxy and, if up,
    /// injects `ANTHROPIC_BASE_URL`/`OPENAI_BASE_URL` + a per-worktree
    /// attribution key; if the proxy is down the command launches unmodified.
    /// Off by default. See [`crate::config_model_proxy`].
    #[serde(default)]
    pub route_via_proxy: bool,
    /// Opt this tool into the bottom drawer as a worktree- or process-global
    /// occupant. Absent keeps the existing picker-only behavior.
    #[serde(
        default,
        deserialize_with = "crate::config_drawer::deserialize_scope",
        skip_serializing_if = "Option::is_none"
    )]
    pub drawer_scope: Option<DrawerScope>,
    /// Optional scope-relative working directory for a drawer occupant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drawer_cwd: Option<String>,
}

/// One ordered backend offered by an agent role. `account` matches an
/// AccountUsage key or credential-home path; omit it to match any account for
/// the selected harness. Credentials remain in the harness's own env/config.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentBackend {
    /// Stable selector used by `thegn agent run --backend` in the full
    /// failover path.
    pub name: String,
    /// Registered harness id (`claude`, `codex`, `pi`, …).
    pub harness: String,
    /// Optional harness model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Per-backend environment overlay, commonly a credential-home selector.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Optional account usage key or credential-home path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Typed launch parameters applied only when this backend is selected.
    #[serde(default)]
    pub params: AgentBackendParams,
    /// Policy for providers whose remaining quota cannot be tracked.
    #[serde(default)]
    pub headroom: BackendHeadroomPolicy,
    /// Per-attempt launch timeout override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Whether this backend consumes metered billing.
    #[serde(default)]
    pub cost_class: BackendCostClass,
    /// A metered backend is not eligible without this explicit opt-in.
    #[serde(default)]
    pub allow_metered: bool,
}

/// Typed native launch parameters for an agent backend.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct AgentBackendParams {
    /// Reasoning effort requested from a harness that supports it.
    pub effort: Option<AgentEffort>,
}

config_enum! {
    /// Common effort levels mapped to each harness's native CLI.
    pub enum AgentEffort: "agent effort" {
        Low = "low",
        Medium = "medium",
        High = "high",
        Xhigh = "xhigh",
    } default = Medium;
}

config_enum! {
    /// Handling for backends whose usage headroom is not tracked.
    pub enum BackendHeadroomPolicy: "backend headroom policy" {
        Require = "require",
        UnknownOk = "unknown_ok",
        Ignore = "ignore",
    } default = UnknownOk;
}

config_enum! {
    /// Billing class of a configured backend.
    pub enum BackendCostClass: "backend cost class" {
        Subscription = "subscription",
        Metered = "metered",
    } default = Subscription;
}

config_enum! {
    /// Failure classes that can trigger a backend switch.
    pub enum AgentFailoverTrigger: "agent failover trigger" {
        Quota = "quota",
        RateLimit = "rate_limit",
        AuthExpired = "auth_expired",
        ModelUnavailable = "model_unavailable",
        Timeout = "timeout",
    } default = Quota;
}

config_enum! {
    /// Cooldown behavior after a backend failure.
    pub enum AgentFailoverCooldown: "agent failover cooldown" {
        ProviderReset = "provider_reset",
        Fixed = "fixed",
        None = "none",
    } default = ProviderReset;
}

config_enum! {
    /// Recovery behavior after a cooldown expires.
    pub enum AgentFailoverRecover: "agent failover recover" {
        AfterCooldown = "after_cooldown",
        Manual = "manual",
    } default = AfterCooldown;
}

/// Role-level failover controls. Defaults keep the historical single retry
/// behavior bounded and do not opt into timeout-based switching.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct AgentFailoverConfig {
    pub enabled: bool,
    pub triggers: Vec<AgentFailoverTrigger>,
    pub max_switches: u32,
    pub cooldown: AgentFailoverCooldown,
    pub cooldown_secs: u64,
    pub recover: AgentFailoverRecover,
    pub carry_context: bool,
    pub signatures: bool,
}

impl Default for AgentFailoverConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            triggers: vec![
                AgentFailoverTrigger::Quota,
                AgentFailoverTrigger::RateLimit,
                AgentFailoverTrigger::AuthExpired,
                AgentFailoverTrigger::ModelUnavailable,
            ],
            max_switches: 1,
            cooldown: AgentFailoverCooldown::ProviderReset,
            cooldown_secs: 300,
            recover: AgentFailoverRecover::AfterCooldown,
            carry_context: false,
            signatures: true,
        }
    }
}

/// A statusbar hint override for a specific tool.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct CommandHint {
    pub key: String,
    pub label: String,
}

/// A `[[pins]]` entry — a named program that opens either as its own session
/// tab (`location = "tab"`, the default), as a tiled pane in the active layout
/// (`location = "layout"`), or as a small bordered overlay docked in a screen
/// **corner** (`location = "corner"`, e.g. a `mpv --vo=tct` video player in the
/// bottom-right). Pins are summoned via `Alt-1..9` / the tabbar's pin chips, and
/// can be global (all workspaces) or workspace-scoped. See `src/commands/pin.rs`.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Pin {
    pub name: String,
    pub command: String,
    /// Explicit argv. When non-empty it is launched directly (no shell); when
    /// empty, `command` is run via the login shell (`sh -lc`).
    #[serde(default)]
    pub args: Vec<String>,
    /// Working directory for the pin's pane. Tab pins default to `$HOME`; layout
    /// pins default to the focused repo/worktree when it can be resolved.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Where the pin appears when opened.
    #[serde(default)]
    pub location: PinLocation,
    /// Whether the pin is global (all workspaces) or workspace-scoped.
    #[serde(default)]
    pub scope: PinScope,
    /// Which workspace this pin belongs to (only used when `scope = "workspace"`).
    #[serde(default)]
    pub workspace: Option<String>,
    /// When to start this pin: "lazy" (on first access) or "eager" (when session starts).
    #[serde(default)]
    pub start: PinStart,
    /// When to restart this pin after it exits.
    #[serde(default)]
    pub restart: PinRestart,
    /// Whether to allow multiple instances or enforce singleton behavior.
    #[serde(default = "default_true")]
    pub singleton: bool,
    /// Per-program environment variables injected into the pin's process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Display label override for the strip/chip (defaults to `name`).
    #[serde(default)]
    pub label: Option<String>,
    /// Relative weight of this pin within the top strip (defaults to 1.0).
    #[serde(default)]
    pub ratio: Option<f32>,
    /// Which screen corner a `location = "corner"` pin docks in.
    #[serde(default)]
    pub corner: PinCorner,
    /// Corner-pin width: a percentage of screen columns (`"30%"`) or an absolute
    /// column count (`"40"`). Defaults to ~30% when unset.
    #[serde(default)]
    pub corner_width: Option<String>,
    /// Corner-pin height: a percentage of screen rows (`"30%"`) or an absolute
    /// row count (`"12"`). Defaults to ~30% when unset.
    #[serde(default)]
    pub corner_height: Option<String>,
}

impl Pin {
    /// The label shown on the strip/chip (falls back to `name`).
    pub fn display_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }

    /// This pin's strip weight (defaults to 1.0; non-positive values clamp to 1.0).
    pub fn strip_weight(&self) -> f32 {
        match self.ratio {
            Some(r) if r > 0.0 => r,
            _ => 1.0,
        }
    }
}

/// When to start a pin.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PinStart {
    #[default]
    Lazy,
    Eager,
}

/// When to restart a pin after it exits.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PinRestart {
    #[default]
    Never,
    Always,
    OnFailure,
}

/// A general task kind. Tests are the first first-class consumer; other kinds
/// feed Problems, Timeline, and Search Everywhere without inventing a second
/// command model.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    #[default]
    Custom,
    Test,
    Build,
    Lint,
    Run,
}

/// A `[[tasks]]` entry — a named command that can be run from the host and whose
/// output can be parsed by feature-specific consumers (Tests, Problems, Timeline).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Task {
    pub name: String,
    pub command: String,
    /// Extra argv fragments appended to `command` by the host runner.
    #[serde(default)]
    pub args: Vec<String>,
    /// Working directory, relative to the worktree when not absolute.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Environment overrides for the task process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Kind-specific routing; `test` tasks feed the Tests panel.
    #[serde(default)]
    pub kind: TaskKind,
    /// Optional output/discovery matcher (`cargo-test`, `pytest`, `go-test`, ...).
    #[serde(default)]
    pub matcher: Option<String>,
    /// Scope label (`worktree`, `workspace`, or custom); currently informational.
    #[serde(default)]
    pub scope: Option<String>,
}

/// A `[[worktree_templates]]` entry — a reusable preset applied when creating a
/// worktree (item 54): base branch + branch prefix + sandbox/agent defaults,
/// plus an optional initial pane layout and pins to start.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema, Default)]
#[serde(default)]
pub struct WorktreeTemplate {
    /// Template name (shown in the new-worktree wizard's template picker).
    pub name: String,
    /// Base-branch override (empty = the configured/auto-resolved base).
    pub base: Option<String>,
    /// Branch-prefix override for worktrees created from this template.
    pub branch_prefix: Option<String>,
    /// Sandbox backend to pre-select (`podman`/`docker`/`bwrap`/`none`).
    pub sandbox: Option<String>,
    /// Agent to pre-select (e.g. `claude`, or `shell` for none).
    pub agent: Option<String>,
    /// Pin names (from `[[pins]]`) to start in the new worktree.
    pub pins: Vec<String>,
    /// A saved named layout (item 115) to apply as the initial pane layout.
    /// Takes precedence over `commands`.
    pub layout: Option<String>,
    /// Shorthand initial layout: an even split running each command (a `None`
    /// command — empty string — is a plain shell). Ignored when `layout` is set.
    pub commands: Vec<String>,
    /// A `[[presets]]` name to apply as the initial layout (item 165). Exclusive
    /// with `layout`/`commands` — one definition serves creation and the runtime
    /// launch menu. See [`crate::config_presets`].
    pub preset: Option<String>,
}

/// A user-defined keybind action (`[[actions]]`): a chord bound to either a
/// shell command (`run`) or a built-in composite operation (`action` +
/// `params`), optionally surfaced in the Cmd+K menu. Exactly one of `run` /
/// `action` must be set; see `src/keymap.rs`.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct CustomAction {
    /// Stable id + default menu/hint label.
    pub name: String,
    /// Key chord (e.g. "Alt D"); validated by the host keymap.
    pub key: String,
    /// Shell command line run via `sh -c`. Mutually exclusive with `action`.
    #[serde(default)]
    pub run: Option<String>,
    /// Name of a built-in composite operation (e.g. `new-worktree`,
    /// `new-pane`) to invoke in-process. Mutually exclusive with `run`.
    #[serde(default)]
    pub action: Option<String>,
    /// String parameters for `action` (e.g. `sandbox`, `agent`, `name`).
    /// Meaningless without `action`; the host keymap validates the keys.
    #[serde(default)]
    pub params: std::collections::BTreeMap<String, String>,
    /// Show in the command palette.
    #[serde(default)]
    pub menu: bool,
    /// Short statusbar hint (defaults to `name`).
    #[serde(default)]
    pub hint: Option<String>,
}

config_enum! {
    /// Where a git custom command's output goes: discarded, shown in a
    /// popup overlay, or run in a floating terminal pane.
    pub enum GitCmdOutput: "git command output" {
        None = "none", Popup = "popup", Terminal = "terminal",
    } default = Popup;
}

/// An input collected before a git custom command runs; the response is
/// referenced in the command template as `{{ .Form.<key> }}`.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct GitPrompt {
    /// Template lookup key (`{{ .Form.<key> }}`).
    pub key: String,
    /// Prompt title shown to the user (defaults to `key`).
    #[serde(default)]
    pub title: Option<String>,
    /// Prompt kind; only `input` exists today.
    #[serde(default = "default_prompt_kind", rename = "type")]
    pub kind: String,
}

/// A user-defined git custom command (`[[git_commands]]`), lazygit-style: a
/// key reachable from the git panel's custom-commands menu, whose command
/// line expands `{{ .SelectedCommit.Sha }}`-style template variables against
/// the current selection (see `custom_cmd`).
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct GitCommand {
    /// Menu hotkey (single character) inside the custom-commands menu.
    pub key: String,
    /// Which git view offers it: `commits`, `branches`, `files`, `stash`,
    /// or `global` (every git view).
    #[serde(default = "default_git_context")]
    pub context: String,
    /// Trusted shell template. Placeholders require explicit template_policy.
    /// Mutually exclusive with argv.
    #[serde(default)]
    pub command: String,
    /// Argument templates; each element stays one argument after expansion.
    #[serde(default)]
    pub argv: Vec<String>,
    /// Required migration acknowledgement for shell placeholders: safe, or
    /// dangerously_allow_raw for explicit dangerously_unquoted_shell filters.
    #[serde(default)]
    pub template_policy: Option<String>,
    /// Menu label (defaults to the command text).
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub output: GitCmdOutput,
    /// Wall-clock limit in seconds for `none` and `popup` output modes. These
    /// captured modes accept 1..=86400; terminal-mode commands run in a pane
    /// and are not timed by this setting.
    #[serde(default = "default_custom_command_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub prompts: Vec<GitPrompt>,
}

// UI and sidebar presentation settings live in the `config_ui` sibling module;
// re-exported so the canonical `config::UiConfig` path keeps working.
pub use crate::config_ui::{
    DetailEntry, DetailField, DetailWhen, FocusDetail, HarnessWorktrees, InactiveWorkspaces,
    SidebarConfig, SidebarEmphasis, TerminalsSection, UiConfig, WorkspaceSort,
};
/// Git behavior knobs for the panel's write operations (`[git]`).
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct GitConfig {
    /// Which git read engine serves the sidebar/panel reads: `auto` (the
    /// gix-native engine with CLI fallback), `gix`, or `cli` (every read via
    /// the `git` binary — the escape hatch if native reads misbehave on a
    /// repo). Writes always go through the CLI.
    pub backend: GitBackendKind,
    /// Pass `-c commit.gpgSign=false -c tag.gpgSign=false` to
    /// history-rewriting operations (rebase, amend, cherry-pick) so a gpg
    /// passphrase prompt can never hang a background op. Off by default: a
    /// working gpg-agent signs headlessly.
    pub override_gpg: bool,
    /// Offer a `pre-merge-commit` hook that refuses a `git merge` run against
    /// the canonical (primary) checkout from *inside* a thegn sandbox, where
    /// the canonical worktree's filesystem view can be incoherent and silently
    /// corrupt the merge. On by default; points at `thegn integrate` (an
    /// object-DB fold with no checkout). The hook is only installed after the
    /// owner records `yes` in the git dir's `thegn-merge-guard`; startup never
    /// prompts on the raw terminal, and an unanswered repo is left untouched.
    /// No-op outside a sandbox, in linked worktrees, and when a foreign hook is
    /// already present. Per-merge escape hatch: `THEGN_MERGE_GUARD_OFF=1`.
    pub merge_guard: bool,
    /// Poll the remote in the background (`git fetch --prune`, never a merge) so
    /// the sidebar's `↓N` badge and the panel header's `⇣N` reflect the remote
    /// without a manual fetch. On by default; the fetch is a pure read — it only
    /// writes `refs/remotes/…`, never the working tree. Skipped while offline.
    /// Set `false` to keep thegn fully hands-off.
    pub auto_fetch: bool,
    /// Background-fetch cadence in seconds. `0` disables the periodic poll while
    /// leaving the event-driven ones (startup, worktree switch) alive. Clamped to
    /// ≥ 30s — each poll is a network round trip per repo.
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub auto_fetch_interval_secs: u64,
    /// Floor between two background fetches of the SAME repo, whatever triggered
    /// them (ticker, startup, switching to a worktree). Keeps rapid worktree
    /// switching from turning into a fetch storm — worktrees of one repo share
    /// an object store, so one fetch serves them all.
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub auto_fetch_min_interval_secs: u64,
    /// Also raise an inbox notification when a background fetch finds new
    /// upstream commits on a worktree's branch. **Off by default**: the ambient
    /// surface for "you are behind" is the `↓N` badge on the sidebar row (and
    /// `⇣N` in the panel header), which the poll keeps current on its own — an
    /// interrupting notification for a routine upstream commit is noise. Opt in
    /// for an inbox entry; a transient toast additionally needs a
    /// `[[notifications.rules]]` with `route = ["inbox", "toast"]`.
    pub auto_fetch_notify: bool,
    /// How the read-only diff surfaces render — `off` (internal unified view,
    /// the default), `auto`, or `difft` (difftastic). See [`StructuralDiff`].
    /// Stageable diffs always keep the sanitized internal flags regardless of
    /// this key.
    pub structural_diff: StructuralDiff,
    /// Also run background `auto_fetch` in repos colocated with jujutsu (a `.jj/`
    /// directory beside `.git/`). Off by default: jj's own docs warn that a
    /// background `git fetch` can interleave badly with jj's auto-snapshot, so
    /// thegn stays out of a colocated repo's way unless you opt in here.
    pub auto_fetch_colocated: bool,
    /// Whether worktree/clone lifecycle operations initialize submodules.
    /// `auto` requires a root-level `.gitmodules`; `off` never initializes or
    /// recursively queries submodule state.
    pub submodules: SubmoduleMode,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            backend: GitBackendKind::Auto,
            override_gpg: false,
            merge_guard: true,
            auto_fetch: true,
            auto_fetch_interval_secs: 300,
            auto_fetch_min_interval_secs: 60,
            auto_fetch_notify: false,
            structural_diff: StructuralDiff::Off,
            auto_fetch_colocated: false,
            submodules: SubmoduleMode::Auto,
        }
    }
}

/// An `Option`-per-field overlay of `[git]`, for the trusted per-repo layer
/// `[workspace.<slug>.git]` (mirroring [`MergeQueueOverlay`]). Lives in the
/// user's own config, so it needs no clamping; the untrusted repo-root
/// `.thegn.*` overlay MUST NOT carry `[git]` keys (rejected as unknown).
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct GitOverlay {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<GitBackendKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_gpg: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_guard: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_fetch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub auto_fetch_interval_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub auto_fetch_min_interval_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_fetch_notify: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structural_diff: Option<StructuralDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_fetch_colocated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submodules: Option<SubmoduleMode>,
}

impl GitOverlay {
    /// True when nothing is set (lets the carrying struct skip serialization).
    pub fn is_empty(&self) -> bool {
        self.backend.is_none()
            && self.override_gpg.is_none()
            && self.merge_guard.is_none()
            && self.auto_fetch.is_none()
            && self.auto_fetch_interval_secs.is_none()
            && self.auto_fetch_min_interval_secs.is_none()
            && self.auto_fetch_notify.is_none()
            && self.structural_diff.is_none()
            && self.auto_fetch_colocated.is_none()
            && self.submodules.is_none()
    }

    /// Apply present fields onto `base` (present wins, absent inherits).
    /// Exhaustively destructured — a field added to [`GitConfig`] later must fail
    /// to compile here rather than be silently dropped from the per-repo layer.
    pub fn apply(self, base: &mut GitConfig) {
        let GitOverlay {
            backend,
            override_gpg,
            merge_guard,
            auto_fetch,
            auto_fetch_interval_secs,
            auto_fetch_min_interval_secs,
            auto_fetch_notify,
            structural_diff,
            auto_fetch_colocated,
            submodules,
        } = self;
        if let Some(v) = backend {
            base.backend = v;
        }
        if let Some(v) = override_gpg {
            base.override_gpg = v;
        }
        if let Some(v) = merge_guard {
            base.merge_guard = v;
        }
        if let Some(v) = auto_fetch {
            base.auto_fetch = v;
        }
        if let Some(v) = auto_fetch_interval_secs {
            base.auto_fetch_interval_secs = v;
        }
        if let Some(v) = auto_fetch_min_interval_secs {
            base.auto_fetch_min_interval_secs = v;
        }
        if let Some(v) = auto_fetch_notify {
            base.auto_fetch_notify = v;
        }
        if let Some(v) = structural_diff {
            base.structural_diff = v;
        }
        if let Some(v) = auto_fetch_colocated {
            base.auto_fetch_colocated = v;
        }
        if let Some(v) = submodules {
            base.submodules = v;
        }
    }
}

/// Host keybinding overrides. The flat `[keybinds]` table remains the
/// default/global layer for backwards compatibility; nested tables such as
/// `[keybinds.vim_normal]` override only the native host's named modes.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct KeybindConfig {
    /// Backwards-compatible flat `[keybinds] action-id = "Chord"` entries.
    #[serde(flatten)]
    pub normal: BTreeMap<String, String>,
    /// Native host vim-normal-mode overrides.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub vim_normal: BTreeMap<String, String>,
    /// Native host vim-insert-mode overrides.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub vim_insert: BTreeMap<String, String>,
    /// Native host emacs-mode overrides.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub emacs: BTreeMap<String, String>,
}

// Schemars loses the flattened map's additionalProperties when it coexists
// with named mode maps. Describe the actual serde shape explicitly.
impl schemars::JsonSchema for KeybindConfig {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "KeybindConfig".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "vim_normal": { "type": "object", "additionalProperties": { "type": "string" } },
                "vim_insert": { "type": "object", "additionalProperties": { "type": "string" } },
                "emacs": { "type": "object", "additionalProperties": { "type": "string" } }
            },
            "additionalProperties": { "type": "string" }
        })
    }
}

impl KeybindConfig {
    pub fn insert(&mut self, key: String, value: String) -> Option<String> {
        self.normal.insert(key, value)
    }

    pub fn get(&self, key: &str) -> Option<&String> {
        self.normal.get(key)
    }

    pub fn iter(&self) -> std::collections::btree_map::Iter<'_, String, String> {
        self.normal.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.normal.is_empty()
            && self.vim_normal.is_empty()
            && self.vim_insert.is_empty()
            && self.emacs.is_empty()
    }
}

impl<'a> IntoIterator for &'a KeybindConfig {
    type Item = (&'a String, &'a String);
    type IntoIter = std::collections::btree_map::Iter<'a, String, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.normal.iter()
    }
}

/// A named keybind profile (`[profiles.<name>]`). Selected by the top-level
/// `profile` key (or `THEGN_PROFILE` / `--profile`). A profile may set the
/// default native-host mode (`default_mode = "vim-normal" | "emacs" | "normal"`)
/// and carries its own [`KeybindConfig`] layer, applied under the global
/// `[keybinds]` table. The built-in `vim`/`emacs` presets live in `keymap.rs`;
/// a config-defined profile of the same name overrides the preset.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ProfileConfig {
    /// Native-host mode this profile starts in (`""` ⇒ leave at Normal).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default_mode: String,
    /// Keybind overrides applied as this profile's layer.
    #[serde(skip_serializing_if = "KeybindConfig::is_empty")]
    pub keybinds: KeybindConfig,
    /// Sandbox policy overrides for this profile (network_allow, network_block,
    /// network_audit, env_passthrough, etc.). Applied after the global `[sandbox]`
    /// and before the repo-root overlay, so per-profile restrictions take effect
    /// without touching per-repo config.
    #[serde(skip_serializing_if = "SandboxOverlay::is_empty")]
    pub sandbox: SandboxOverlay,
    /// Notification routing overrides for this profile (item 427). Applied after
    /// the global `[notifications]` and before any repo-root overlay, so
    /// per-profile rules/DND/sound take effect without touching per-repo config.
    #[serde(skip_serializing_if = "NotificationsOverlay::is_empty")]
    pub notifications: NotificationsOverlay,
    /// Trusted automation refinements for this named profile. Repo overlays
    /// deliberately have no corresponding field.
    #[serde(skip_serializing_if = "AutomationsOverlay::is_empty")]
    pub automations: AutomationsOverlay,
    /// Named identity this profile resolves its credentials from
    /// (`[profiles.<p>] identity = "school"` → `[identities.school]`). Each tool
    /// (git config, git SSH key, `gh` config, GnuPG home, agent accounts) the
    /// identity sets overrides the profile-root default independently; tools it
    /// leaves unset fall back to `<profile_root>/…`. Empty ⇒ the profile-root
    /// paths (today's behavior). See [`crate::identity`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub identity: String,
    /// Scope ceiling this profile imposes on `thegn mcp serve`
    /// (`[profiles.<p>.mcp_serve] scopes`). Clamp-only: it may only narrow the
    /// global `[mcp.serve]` ceiling. See [`crate::control::resolve_serve_scopes`].
    #[serde(skip_serializing_if = "McpServeConfig::is_default")]
    pub mcp_serve: McpServeConfig,
}

/// Per-workspace config (`[workspace.<slug>.keybinds]`), keyed by repo slug.
/// Layered above the global + profile keybinds but below a repo-root
/// `.thegn.*` overlay. See [`Config::effective_keybinds`].
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct WorkspaceConfig {
    /// Bind this trusted block to one checkout (an absolute path; `~` is
    /// expanded). A bound block is selected by path, never by its key, and is
    /// refused for every other checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<String>,
    /// The configured spelling expanded against this generation's captured
    /// HOME and normalized without filesystem access.
    #[serde(skip)]
    #[schemars(skip)]
    pub repo_path_normalized: Option<std::path::PathBuf>,
    /// The canonical (symlink-resolved) form of the normalized `repo_path`,
    /// captured by the host after pure config admission and off the UI event
    /// loop, so root lookups stay free of binding-path filesystem I/O. `None`
    /// when unbound, invalid, or not resolvable when the config was captured.
    /// Never read from or written to the config file.
    #[serde(skip)]
    #[schemars(skip)]
    pub repo_identity: Option<std::path::PathBuf>,
    /// Trusted per-workspace logical editor provider. `None` inherits
    /// `[editor] provider`; an explicit `auto` selects the custom-program
    /// ladder for this workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor: Option<EditorProvider>,
    /// Keybind overrides applied when this workspace is focused.
    #[serde(skip_serializing_if = "KeybindConfig::is_empty")]
    pub keybinds: KeybindConfig,
    /// Default coding-agent account per provider for this workspace
    /// (`[workspace.<slug>] accounts = { codex = "work" }`). Maps a provider id
    /// to an account name; consulted below a worktree override and above the
    /// global active account. See [`crate::account`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub accounts: std::collections::BTreeMap<String, String>,
    /// Lifecycle hooks for worktrees in this workspace. Entries accumulate
    /// after global hooks and before a repo overlay's hooks.
    pub hooks: HooksConfig,
    /// Extra sandbox bind mounts for this workspace, same format as
    /// `[sandbox] mounts` (`"host"`, `"host:dest"`, `"host:dest:ro|rw|cache"`;
    /// `~` is expanded). These **extend** the global `[sandbox] mounts` (plus
    /// any profile / repo-root `.thegn.*` overlay) for every worktree of
    /// this workspace — the per-workspace half of "bind dirs by default".
    /// (`[workspace.<slug>] sandbox_mounts = ["~/datasets:ro"]`.) Keyed by the
    /// repo slug, like the other `[workspace.<slug>]` keys.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sandbox_mounts: Vec<String>,
    /// Default env-bundle for this workspace (`[workspace.<slug>] env_bundle =
    /// "work"`). Consulted below a worktree override and above the global active
    /// bundle — the same precedence shape as `accounts`. See [`crate::bundle`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_bundle: Option<String>,
    /// Per-repo `[merge_queue]` refinements (`[workspace.<slug>.merge_queue]`).
    ///
    /// The TRUSTED per-repo layer: it lives in the user's own config, so unlike
    /// a repo-root `.thegn.*` it needs no clamping and never blocks a
    /// non-interactive drain. This is where a repo whose gate differs from your
    /// global default belongs (`gate_command = "pnpm test"`), and the only place
    /// the command-shaped keys can be set without an approval step.
    #[serde(skip_serializing_if = "MergeQueueOverlay::is_empty")]
    pub merge_queue: MergeQueueOverlay,
    /// Trusted per-repository path merge strategies (`[workspace.<slug>.merge]`).
    #[serde(skip_serializing_if = "crate::config_merge::MergeConfig::is_empty")]
    pub merge: crate::config_merge::MergeConfig,
    /// Per-repo `[pr_queue]`. A repo's review rules, merge method, and base
    /// conventions are repository facts, exactly like the merge queue's gate.
    #[serde(skip_serializing_if = "PrQueueOverlay::is_empty")]
    pub pr_queue: PrQueueOverlay,
    /// Trusted per-repo CI autofix policy (`[workspace.<slug>.ci]`).
    /// Repo-authored `.thegn.*` files cannot set this field.
    #[serde(skip_serializing_if = "CiAutofixOverlay::is_empty")]
    pub ci: CiAutofixOverlay,
    /// Trusted per-repo issue autopilot policy (`[workspace.<slug>.autopilot]`).
    /// This is the only repo-scoped layer allowed to enable the supervisor.
    #[serde(skip_serializing_if = "AutopilotOverlay::is_empty")]
    pub autopilot: AutopilotOverlay,
    /// Trusted per-project build/test runner (`[workspace.<slug>.jobs]
    /// runner`). Repo-authored `.thegn.*` files cannot set this field.
    /// Resolved by [`Config::repo_job_runner`].
    #[serde(skip_serializing_if = "JobsOverlay::is_empty")]
    pub jobs: JobsOverlay,
    /// Per-repo `[git]` refinements (`[workspace.<slug>.git]`). The TRUSTED
    /// per-repo layer for signing / fetch / diff-view policy — a work repo that
    /// wants `structural_diff` or different `auto_fetch` behaviour than your
    /// global default belongs here. Resolved by [`Config::repo_git`].
    #[serde(skip_serializing_if = "GitOverlay::is_empty")]
    pub git: GitOverlay,
    /// Scope ceiling this workspace imposes on `thegn mcp serve`
    /// (`[workspace.<slug>.mcp_serve] scopes`). Clamp-only: it may only narrow
    /// the profile/global ceiling — a repo-local overlay can never widen what
    /// the operator granted. See [`crate::control::resolve_serve_scopes`].
    #[serde(skip_serializing_if = "McpServeConfig::is_default")]
    pub mcp_serve: McpServeConfig,
    /// Extra directories whose worktrees count as this project's own in the
    /// sidebar (`[project.<slug>] worktree_roots = ["~/wt/app"]`; `~` is
    /// expanded). A git worktree outside thegn's checkout layout and outside
    /// every root here is "external" and follows `[ui]
    /// sidebar_external_worktrees` (grouped under "Other" by default).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub worktree_roots: Vec<String>,
}

/// A named **environment bundle** (`[bundle.<name>]`) — a composable unit of env
/// vars + credential/config-dir redirection + per-provider account selection +
/// optional dotfiles, bound at any scope (global/workspace/worktree) and injected
/// at the pane-spawn seam for **every** pane. The "soft" work/personal identity
/// layer (roadmap AU): lighter than a whole-process profile (roadmap H), heavier
/// than the single-var account switch it generalizes. All fields optional; an
/// empty bundle is the no-op identity. Resolution lives in [`crate::bundle`].
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Bundle {
    /// Names of other bundles merged first (low precedence), for composition
    /// (`extends = ["base"]`). Cycles are broken defensively.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extends: Vec<String>,
    /// Arbitrary env vars. Values support `env:`/`file:` indirection and
    /// `<scheme>:<ref>` secret resolvers (see `[secrets.resolvers]`).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    /// Per-provider account selection (`accounts = { claude = "work" }`).
    /// Resolved through [`crate::account`] to the credential-home env var +
    /// path-preserving mount — how `account.rs` becomes a bundle consumer.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub accounts: std::collections::BTreeMap<String, String>,
    /// Tier-1 config-dir redirection (`config_dirs = { GIT_CONFIG_GLOBAL =
    /// "~/.config/git/work" }`). Just env vars pointing well-known tools at an
    /// alternate config dir; no file operations. `~` is expanded.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub config_dirs: std::collections::BTreeMap<String, String>,
    /// Tier-2 materialized dotfiles (opt-in) — a source tree symlinked/templated
    /// into the bundle's managed HOME. See [`crate::bundle`] (materialized
    /// off-loop).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dotfiles: Option<DotfilesSpec>,
    /// Tier-3 synthetic HOME (opt-in): `"managed"` roots panes at the bundle's
    /// managed HOME; `"<path>"` roots them at an explicit dir; absent ⇒ inherit
    /// the real HOME.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub home: String,
    /// Opt into loading the worktree's `.env` on top of this bundle
    /// (allowlisted + credential-key-filtered; see [`crate::bundle`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dotenv: bool,
    /// Owning zone (`[bundle.<n>] zone = "clientA"`): a credential sub-vault only
    /// worktrees in that zone may compose. Empty ⇒ global. See [`crate::zone`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub zone: String,
    /// Named identity this bundle resolves credentials from (`[bundle.<n>]
    /// identity = "work"` → `[identities.work]`), folded before the bundle's own
    /// `env`/`config_dirs`/`accounts` (so the explicit fields override the
    /// referenced identity) and honoring the usual scope precedence. The named,
    /// reusable form of `config_dirs` + `accounts`. See [`crate::identity`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub identity: String,
}

/// A named, decoupled **identity** (`[identities.<name>]`) — a reusable set of
/// per-tool credential locations plus per-provider agent accounts, referenced by
/// name from a profile or a bundle. Every field is optional so an identity may
/// set some tools and leave others to fall through (mix-and-match: `git` from one
/// identity, `gh` from another, `gpg` shared). Resolution lives in
/// [`crate::identity`]; folding into a pane's env lives in [`crate::bundle`].
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct IdentityConfig {
    /// git bindings (`git.config` → `GIT_CONFIG_GLOBAL`, `git.ssh_key` →
    /// `GIT_SSH_COMMAND` with `IdentitiesOnly=yes`).
    #[serde(skip_serializing_if = "IdentityGit::is_empty")]
    pub git: IdentityGit,
    /// GitHub/forge binding (`gh.config` → `GH_CONFIG_DIR`).
    #[serde(skip_serializing_if = "IdentityGh::is_empty")]
    pub gh: IdentityGh,
    /// GnuPG binding (`gpg.home` → `GNUPGHOME`).
    #[serde(skip_serializing_if = "IdentityGpg::is_empty")]
    pub gpg: IdentityGpg,
    /// Commit-signing binding (`[identities.<name>.signing]` → `gpg.format` +
    /// `user.signingKey`). This block is parsed and validated, but is not yet
    /// applied to panes or git commands; runtime binding is tracked by THE-149.
    #[serde(skip_serializing_if = "IdentitySigning::is_empty")]
    pub signing: IdentitySigning,
    /// Per-provider agent account selection (`accounts = { claude = "school" }`),
    /// resolved through [`crate::account`] exactly like a bundle's `accounts`.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub accounts: std::collections::BTreeMap<String, String>,
}

/// git half of an [`IdentityConfig`] (`~` expanded at fold time).
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct IdentityGit {
    /// Path to a git config file → `GIT_CONFIG_GLOBAL`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub config: String,
    /// Path to an SSH private key → `GIT_SSH_COMMAND -i <key> -o IdentitiesOnly=yes`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ssh_key: String,
}

impl IdentityGit {
    /// True when neither git binding is set (so serialization skips the table).
    pub fn is_empty(&self) -> bool {
        self.config.is_empty() && self.ssh_key.is_empty()
    }
}

/// GitHub/forge half of an [`IdentityConfig`].
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct IdentityGh {
    /// Path to a `gh` config dir → `GH_CONFIG_DIR`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub config: String,
}

impl IdentityGh {
    /// True when the `gh` binding is unset.
    pub fn is_empty(&self) -> bool {
        self.config.is_empty()
    }
}

/// GnuPG half of an [`IdentityConfig`].
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct IdentityGpg {
    /// Path to a GnuPG home dir → `GNUPGHOME`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub home: String,
}

impl IdentityGpg {
    /// True when the GnuPG binding is unset.
    pub fn is_empty(&self) -> bool {
        self.home.is_empty()
    }
}

config_enum! {
    /// The signing key format for `[identities.<name>.signing]` — the value of
    /// git's `gpg.format`. `openpgp` (a GPG key id) or `ssh` (a public-key path
    /// or literal, reusing the SSH identity manager's key custody).
    pub enum SigningFormat : "signing format" {
        Openpgp = "openpgp" | "gpg" | "pgp",
        Ssh = "ssh",
    } default = Openpgp;
}

/// Commit-signing half of an [`IdentityConfig`] (`[identities.<name>.signing]`).
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct IdentitySigning {
    /// `gpg.format` — `openpgp` (default) or `ssh`.
    #[serde(skip_serializing_if = "SigningFormat::is_default_openpgp")]
    pub format: SigningFormat,
    /// `user.signingKey` — a GPG key id, or (ssh format) a key path/literal.
    /// Empty ⇒ signing unset for this identity (falls through the scope chain).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
}

impl SigningFormat {
    /// Serialization helper — the default format is omitted when no key is set.
    fn is_default_openpgp(&self) -> bool {
        matches!(self, SigningFormat::Openpgp)
    }
}

impl IdentitySigning {
    /// True when no signing key is set (so serialization skips the table).
    pub fn is_empty(&self) -> bool {
        self.key.is_empty()
    }
}

/// Tier-2 dotfile materialization spec (`[bundle.<n>.dotfiles]`).
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DotfilesSpec {
    /// Source tree to materialize into the managed HOME (`~` expanded).
    pub source: String,
    /// Symlink (default) or template/copy.
    pub mode: DotfileMode,
}

/// `[secrets.resolvers]` — pluggable external secret-resolver commands, keyed by
/// scheme. A bundle value like `ANTHROPIC_API_KEY = "pass:work/anthropic"` runs
/// the `pass` resolver at launch, off the event loop; values are never persisted.
/// The command template may contain `{ref}` (the part after `<scheme>:`),
/// `{key}` and `{file}` (for `sops`-style refs). See [`crate::bundle`].
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SecretsConfig {
    /// scheme → command template (`pass = "pass show {ref}"`).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub resolvers: std::collections::BTreeMap<String, String>,
    /// Optional managed-store key source: `env:NAME`, `file:PATH`,
    /// `systemd-creds:NAME`, `aws-secretsmanager:SECRET_ID` or `aws-kms:PATH`.
    /// Environment sources are removed from the host process after startup
    /// reads them; file and systemd credential sources must be owner-only.
    /// Optional managed-store key source (`env:NAME` or `file:PATH`).
    /// Environment sources are removed from the host process after startup
    /// reads them; file sources must be owner-only.
    /// Optional managed-store key source (`env:NAME`, `file:PATH` or
    /// `keychain:ACCOUNT`). Environment sources are removed from the host
    /// process after startup reads them; file sources must be owner-only;
    /// keychain sources read the macOS login Keychain item `thegn-seal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_source: Option<String>,
}

impl SecretsConfig {
    /// True when no resolvers or managed-store key source are configured.
    pub fn is_empty(&self) -> bool {
        self.resolvers.is_empty() && self.key_source.is_none()
    }
}

config_enum! {
    /// How thegn-managed SSH keys are scoped across managed remotes
    /// (`[credentials.ssh] managed_key_scope`). `shared` = one key authorizes
    /// every managed remote (the historic single `sprite_ed25519`; a leak grants
    /// every instance). `per-account` (default) = a key private to each provider
    /// account, so rotating/retiring it cannot affect other accounts while
    /// existing shared-key instances keep working. See [`crate::hostkey`] and
    /// the credential-broker design.
    pub enum ManagedKeyScope : "managed key scope" {
        Shared = "shared",
        PerAccount = "per-account" | "per_account",
    } default = PerAccount;
}

impl ManagedKeyScope {
    /// The basename (under `$XDG_STATE/thegn/ssh/`) of the managed private key a
    /// newly provisioned instance authorizes. `shared` keeps the historic single
    /// `sprite_ed25519`; `per-account` scopes the key to `provider`/`account`,
    /// so one account's key can be rotated or retired without touching any
    /// other account's live instances. Pure (unit-tested).
    pub fn managed_key_basename(self, provider: &str, account: &str) -> String {
        let sanitize = |s: &str| -> String {
            s.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .trim_matches('-')
                .chars()
                .take(32)
                .collect::<String>()
        };
        match self {
            ManagedKeyScope::Shared => "sprite_ed25519".to_string(),
            ManagedKeyScope::PerAccount => {
                let p = sanitize(provider);
                let a = sanitize(account);
                let p = if p.is_empty() {
                    "managed".to_string()
                } else {
                    p
                };
                let a = if a.is_empty() {
                    "default".to_string()
                } else {
                    a
                };
                // The readable slug alone is not an identity: `env:A/B` and
                // `env:A-B` sanitize to the same text (and case-folding file
                // systems add more aliases). Bind the filename to the exact,
                // value-free provider/account tuple with a stable suffix.
                let identity = crate::util::short_hash(&format!("{provider}\0{account}"), 16);
                format!("{p}-{a}-{identity}_ed25519")
            }
        }
    }
}

/// `[credentials]` — custody + policy for thegn-managed secret material (THE-66).
/// Additive: every field has a safe default, so an absent table is today's
/// behavior for everything except the deliberately-tightened defaults noted on
/// each field.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct CredentialsConfig {
    /// SSH managed-key custody.
    #[serde(skip_serializing_if = "CredentialsSshConfig::is_default")]
    pub ssh: CredentialsSshConfig,
}

impl CredentialsConfig {
    /// True when nothing is set (so serialization skips the table).
    pub fn is_default(&self) -> bool {
        self.ssh.is_default()
    }
}

/// `[credentials.ssh]` — managed SSH key custody. The field default
/// (`ManagedKeyScope::PerAccount`) rides the enum's own `Default`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct CredentialsSshConfig {
    /// Managed-key scoping for newly provisioned instances. Defaults to
    /// `per-account` (THE-66 tightening): a compromise of one provider
    /// account's instances can be cut off by rotating that account's key alone,
    /// instead of every managed remote sharing one key.
    pub managed_key_scope: ManagedKeyScope,
}

impl CredentialsSshConfig {
    /// True when every field is at its default (so serialization skips it).
    pub fn is_default(&self) -> bool {
        self.managed_key_scope == ManagedKeyScope::default()
    }
}

/// `[theme]` — visual tuning: the accent, the focus frame color, and optional
/// per-surface overrides of the whole chrome palette (`[theme.colors]`).
/// Invalid hex values warn-and-default; they never block startup.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ThemeConfig {
    /// Named palette preset: "prism" (default), "storm", "light", "abyss",
    /// "ember", "aurora". `[theme.colors]` / `[theme.hues]` overrides apply
    /// on top.
    pub preset: String,
    /// Focus accent as "#rrggbb" (default the signature teal).
    pub accent: String,
    /// Frame/highlight color of the focused pane, tab, and chrome edge
    /// (default the accent teal).
    pub focus_border: String,
    /// Horizontal breathing room (cells) between a pane's frame and its
    /// content, each side.
    pub pane_padding: u16,
    /// Curly-underline support: "auto" (sniff the terminal), "on", "off".
    pub undercurl: UndercurlMode,
    /// Color fidelity: "auto" (sniff + degrade), "truecolor", "256", "16",
    /// "none"/"mono". `NO_COLOR` forces "none" unless an explicit value is set.
    pub color: ColorMode,
    /// Glyph fidelity: "auto" (sniff locale/terminal), "unicode", "ascii".
    pub glyphs: GlyphMode,
    /// Sidebar agent marker style: "letter" (universal), "symbol" (Nerd-Font),
    /// "auto" (symbols on confirmed-modern emulators only).
    pub agent_glyphs: AgentGlyphs,
    /// Loading-splash mascot: "owl" (default), "knight" (Sutton Hoo bust),
    /// "off". The sprite recolors with the active `preset`.
    pub mascot: MascotKind,
    /// Splash-mascot motion: "blink" (default; only redraws on wakes that
    /// already repaint — idle stays 0%) or "still".
    pub mascot_motion: MascotMotion,
    /// Optional overrides for every chrome surface/text color.
    pub colors: ThemeColors,
    /// Optional overrides for the eight semantic hues.
    pub hues: ThemeHues,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        ThemeConfig {
            preset: "prism".into(),
            accent: "#6ee7d8".into(),
            focus_border: "#6ee7d8".into(),
            pane_padding: 0,
            undercurl: UndercurlMode::Auto,
            color: ColorMode::Auto,
            glyphs: GlyphMode::Auto,
            agent_glyphs: AgentGlyphs::Letter,
            mascot: MascotKind::Owl,
            mascot_motion: MascotMotion::Blink,
            colors: ThemeColors::default(),
            hues: ThemeHues::default(),
        }
    }
}

/// `[monitor]` — the resource managers opened from the top-bar stats widget
/// (highlight a stat with Super+Alt+Up, then Enter). Each is a shell command
/// run in an embedded tiled pane. `system` backs the CPU and MEM segments; `gpu`
/// backs the GPU segment.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MonitorConfig {
    /// CPU/RAM monitor (default `btm`, ClementTsang/bottom).
    pub system: String,
    /// GPU monitor (default `nvtop`).
    pub gpu: String,
    /// The time-window rungs `[`/`]` step through in the built-in monitor.
    ///
    /// Each entry is a duration (`30s`, `5m`, `24h`) or `all` (everything
    /// retained). Unparseable entries are ignored rather than fatal — one typo
    /// must not cost the whole ladder — and an empty list falls back to the
    /// default. A rung wider than collected history shows what it has and says so.
    pub window_ladder: Vec<String>,
    /// Starting time window for the built-in monitor's graphs. Snapped to the
    /// nearest `window_ladder` rung.
    pub default_window: String,
    /// Starting graph style: `area` / `line` / `spark`.
    pub default_style: String,
    /// Starting scale: `window` (relative to the visible max), `fixed` (the
    /// metric's natural full scale), or `log`.
    pub default_scale: String,
    /// Rows on the Processes tab.
    pub proc_rows: usize,
    /// Enable the Processes tab at all.
    ///
    /// Enumerating every process is the one genuinely expensive sample thegn
    /// takes, so it only runs while that tab is open — but this is the kill
    /// switch for a machine where even that is too much.
    pub processes: bool,
    /// Also read per-process disk IO. One extra `/proc/<pid>/io` open per
    /// process, frequently permission-denied for other users' processes, so it
    /// is opt-in.
    pub process_io: bool,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        MonitorConfig {
            system: "btm".into(),
            gpu: "nvtop".into(),
            window_ladder: crate::series_window::WindowLadder::DEFAULT_KEYS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            // `1m`, not the old `2m`: 2m is no longer a rung on the shipped
            // ladder, and a default that sits between two rungs would snap on
            // the first `[`/`]` press.
            default_window: "1m".into(),
            default_style: "area".into(),
            default_scale: "window".into(),
            proc_rows: 20,
            processes: true,
            process_io: false,
        }
    }
}

/// `[stats]` — icons and refresh rate for the top-bar stats widget.
/// Icons can be text ("CPU") or unicode symbols ("⚡"). GPU shows only if detected.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct StatsConfig {
    /// Polling interval in seconds.
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub refresh_secs: f64,
    /// Icon for CPU stat.
    pub cpu_icon: String,
    /// Icon for memory stat.
    pub mem_icon: String,
    /// Icon for network stat. The shipped default auto-selects the per-medium
    /// glyph from `[stats.net_icons]` (or the built-in glyph); any other value
    /// is a fixed icon override that ignores `[stats.net_icons]`.
    pub net_icon: String,
    /// Icon for GPU stat.
    pub gpu_icon: String,
    /// Icon for the CPU/package temperature stat.
    pub temp_icon: String,
    /// Icon for the swap-usage stat.
    pub swap_icon: String,
    /// Icon for the CPU-frequency stat.
    pub freq_icon: String,
    /// Icon for the load-average stat.
    pub load_icon: String,
    /// Icon for the uptime stat.
    pub uptime_icon: String,
    /// Icon for the battery stat (discharging).
    pub battery_icon: String,
    /// Icon shown while the battery is charging / on AC.
    pub battery_charging_icon: String,
    /// Battery percentage at/below which the widget turns red.
    pub battery_warn: u8,
    /// Icon for the disk (free-space) stat.
    pub disk_icon: String,
    /// Free-disk percentage at/below which the `disk` widget turns amber.
    pub disk_free_warn: u8,
    /// Free-disk percentage at/below which the `disk` widget turns red.
    pub disk_free_critical: u8,
    /// Filesystem the `disk` masthead widget measures (any path on it).
    /// Empty = the filesystem holding `worktrees_dir`. `~` expands to home.
    pub disk_path: String,
    /// Available refresh rates for keybind cycling (seconds).
    pub refresh_rates: Vec<f64>,
    /// `[stats.alerts]` — threshold alerts on the sampled metrics.
    pub alerts: StatsAlertsConfig,
    /// `[stats.net_icons]` — per-medium glyphs used only in network auto mode.
    pub net_icons: NetIconsConfig,
}

/// `[stats.net_icons]` — optional per-medium network glyphs.
///
/// Used only while `stats.net_icon` is its shipped default (automatic mode).
/// An empty value uses the built-in glyph, which degrades to ASCII on limited
/// terminals. Non-empty values are printed as-is and should be single-width
/// PUA glyphs (U+E000–U+F8FF) to keep the icon aligned with its value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct NetIconsConfig {
    pub wifi: String,
    pub ethernet: String,
    pub generic: String,
}

/// `[stats.alerts]` — threshold alerts on system metrics.
///
/// Sits under `[stats]` rather than in its own table because `[stats]` already
/// owns `battery_warn` / `disk_free_warn` / `disk_free_critical`; splitting the
/// thresholds across two tables is how they drift apart.
/// [`StatsConfig::effective_alerts`] folds the two into one resolved set.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct StatsAlertsConfig {
    pub enabled: bool,
    /// Pop a transient in-app toast when an alert fires. **Off by default.**
    ///
    /// A resource threshold is a *standing condition*, not an event, and a toast
    /// is the wrong shape for one: it interrupts, it covers the screen, and it
    /// says nothing the widget beside it is not already showing. During the long
    /// builds that trip these thresholds it is pure noise — the state persists
    /// for minutes and the popup adds nothing to it.
    ///
    /// So the quiet surfaces carry it instead: the `[stats]` widget colours at
    /// threshold for as long as the condition lasts, and every event is logged
    /// under `thegn::alert`. Turn this on to get the popup back.
    pub toast: bool,
    /// Also record to the notification inbox (and thus the attention chip /
    /// desktop, per `[notifications]` routing). Off by default: a pegged CPU
    /// during a build is not something to be told about twice.
    pub notify: bool,
    /// Seconds past a threshold before firing, so a one-sample spike is silent.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub sustain_secs: u32,
    /// Minimum seconds between repeats of the same metric at the same level.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub repeat_secs: u32,
    /// Fractional retreat past the threshold required before an alert clears,
    /// so a value hovering on the line cannot flap.
    pub clear_margin: f32,
    /// Emit an event when an alert clears.
    pub notify_clear: bool,
    /// Percent. `0` disables that level.
    pub cpu: resource_alert::AlertRule,
    pub mem: resource_alert::AlertRule,
    pub swap: resource_alert::AlertRule,
    pub gpu: resource_alert::AlertRule,
    /// Degrees Celsius.
    pub temp: resource_alert::AlertRule,
    /// Load average per core (1.0 == fully loaded). Unix only.
    pub load: resource_alert::AlertRule,
    /// Percent free, fires when falling BELOW. Left at 0, inherits
    /// `disk_free_warn` / `disk_free_critical`.
    pub disk_free: resource_alert::AlertRule,
    /// Percent charge, fires when falling BELOW. Left at 0, inherits
    /// `battery_warn`.
    pub battery: resource_alert::AlertRule,
    /// Pages/second reclaimed synchronously (`pgsteal_direct`). Linux only.
    pub reclaim: resource_alert::AlertRule,
    /// Projected **hours** until the worktrees filesystem fills, fires when the
    /// runway falls BELOW the threshold. Off by default (`0`): it only fires
    /// when the free-space trend is clearly downward and history is deep enough
    /// to extrapolate, so a stable disk never trips it.
    #[serde(alias = "disk-eta")]
    pub disk_eta: resource_alert::AlertRule,
}

impl Default for StatsAlertsConfig {
    fn default() -> Self {
        StatsAlertsConfig {
            enabled: true,
            toast: false,
            notify: false,
            sustain_secs: 15,
            repeat_secs: 900,
            clear_margin: 0.05,
            notify_clear: false,
            cpu: rule(90.0, 98.0),
            mem: rule(85.0, 95.0),
            swap: rule(50.0, 80.0),
            gpu: rule(0.0, 0.0),
            temp: rule(85.0, 95.0),
            // Load per CORE, so one threshold means the same thing on a laptop
            // and a build box. On by default because it is the only metric that
            // models OVERSUBSCRIPTION: a box at load 78 on 24 cores (3.25x) had
            // cpu% under its 90% threshold and swap under its 50%, so every
            // other rule stayed green while the machine stalled in direct
            // reclaim. 1.5 is "more runnable work than cores and it is being
            // felt"; 3.0 is "nothing will finish on time".
            load: rule(1.5, 3.0),
            // Direct reclaim is not a resource level, it is a symptom: any
            // sustained rate means threads are being stalled to free memory.
            // Thresholds are deliberately generous — a brief burst under a big
            // allocation is normal; thousands of pages/second for 15s is the
            // machine grinding.
            reclaim: rule(20_000.0, 100_000.0),
            // Zero = inherit the `[stats]` widget-coloring keys; see
            // `effective_alerts`.
            disk_free: rule(0.0, 0.0),
            battery: rule(0.0, 0.0),
            // Off by default: an opt-in early warning for a filling worktrees
            // disk, in hours of projected runway.
            disk_eta: rule(0.0, 0.0),
        }
    }
}

const fn rule(warn: f32, critical: f32) -> resource_alert::AlertRule {
    resource_alert::AlertRule { warn, critical }
}

impl StatsConfig {
    /// Fold `[stats.alerts]` with the widget-coloring keys into one resolved
    /// set: a zero `disk_free` / `battery` rule inherits `disk_free_warn` /
    /// `disk_free_critical` / `battery_warn`, so those thresholds have exactly
    /// one place to be set and cannot disagree with the bar colors.
    pub fn effective_alerts(&self) -> resource_alert::ResolvedAlerts {
        use resource_alert::AlertMetric as M;
        let a = &self.alerts;
        let mut out = resource_alert::ResolvedAlerts {
            enabled: a.enabled,
            toast: a.toast,
            notify: a.notify,
            sustain_secs: a.sustain_secs,
            repeat_secs: a.repeat_secs,
            clear_margin: a.clear_margin,
            notify_clear: a.notify_clear,
            ..Default::default()
        };
        out.set(M::Cpu, a.cpu);
        out.set(M::Mem, a.mem);
        out.set(M::Swap, a.swap);
        out.set(M::Gpu, a.gpu);
        out.set(M::Temp, a.temp);
        out.set(M::Load, a.load);
        out.set(M::Reclaim, a.reclaim);
        out.set(M::DiskEta, a.disk_eta);
        // An explicitly-set rule wins; an all-zero one inherits.
        out.set(
            M::DiskFree,
            if a.disk_free == rule(0.0, 0.0) {
                rule(
                    f32::from(self.disk_free_warn),
                    f32::from(self.disk_free_critical),
                )
            } else {
                a.disk_free
            },
        );
        out.set(
            M::Battery,
            if a.battery == rule(0.0, 0.0) {
                rule(f32::from(self.battery_warn), 0.0)
            } else {
                a.battery
            },
        );
        out
    }
}

impl Default for StatsConfig {
    fn default() -> Self {
        StatsConfig {
            refresh_secs: 2.0,
            // Nerd Font glyphs by default (the bundled alacritty profile ships
            // a Nerd Font); set plain text ("CPU") if your font lacks them.
            //
            // All stat icons MUST come from the single-width PUA sets
            // (U+E000–U+F8FF, e.g. nf-fa-*). The cell math here and in chrome is
            // `chars().count()` == 1 per glyph, and these glyphs advance exactly
            // one cell. The plane-15 Material Design Icon set (`nf-md-*`,
            // U+F0000+) advances TWO cells in most Nerd Fonts, so an MDI icon
            // shoves its value ~1 cell right and breaks icon/value alignment —
            // do not use them here.
            cpu_icon: "\u{f4bc}".into(),
            mem_icon: "\u{efc5}".into(),
            net_icon: "\u{f1eb}".into(),              // nf-fa-wifi
            gpu_icon: "\u{f2db}".into(),              // nf-fa-microchip
            temp_icon: "\u{f2c7}".into(),             // nf-fa-thermometer_full
            swap_icon: "\u{f0ec}".into(),             // nf-fa-exchange
            freq_icon: "\u{f0e4}".into(),             // nf-fa-tachometer
            load_icon: "\u{f201}".into(),             // nf-fa-line_chart
            uptime_icon: "\u{f017}".into(),           // nf-fa-clock_o
            battery_icon: "\u{f240}".into(),          // nf-fa-battery_full
            battery_charging_icon: "\u{f0e7}".into(), // nf-fa-bolt — lightning bolt
            battery_warn: 25,
            disk_icon: "\u{f0a0}".into(), // nf-fa-hdd_o — hard drive
            disk_free_warn: 15,
            disk_free_critical: 10,
            disk_path: String::new(),
            refresh_rates: vec![1.0, 2.0, 5.0, 10.0],
            alerts: StatsAlertsConfig::default(),
            net_icons: NetIconsConfig::default(),
        }
    }
}

/// `[bars]` — the customizable widget bars framing the workspace. Each slot is
/// an ordered widget-id list; unknown ids warn and are skipped. Built-ins:
/// `brand` (thegn + version), `cpu`, `mem`, `gpu`, `temp` (CPU °C), `net`,
/// `swap`, `freq` (CPU GHz), `load` (1-min load avg, unix), `uptime`, `disk`
/// (free %), `battery`, `weather` (needs `[weather] enabled = true`), `fleet`
/// (provider-VM burn estimate; needs an API-provider `[env.*]`), `date`,
/// `clock` (top bar), `mq` (opt-in merge-queue summary) and `keyhints`
/// (context-dependent keybinds), `pr` (forge + PR number/state), `status`
/// (transient messages + the keybind-lock badge) for the bottom bar.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct BarsConfig {
    pub top_left: Vec<String>,
    pub top_right: Vec<String>,
    pub bottom_left: Vec<String>,
    pub bottom_right: Vec<String>,
    /// chrono format string for the `date` widget.
    pub date_format: String,
    /// chrono format string for the `clock` widget.
    pub clock_format: String,
    /// Keep the `fleet` $/h meter on the bar while its burn is zero. Off by
    /// default: a zero burn with nothing to flag (no VM running, or no provider
    /// usage yet) hides the widget so the cluster shows only live numbers.
    pub fleet_always_show: bool,
}

impl Default for BarsConfig {
    fn default() -> Self {
        BarsConfig {
            top_left: vec!["brand".into()],
            top_right: vec![
                "cpu".into(),
                "mem".into(),
                "disk".into(),
                "gpu".into(),
                "temp".into(),
                "net".into(),
                "battery".into(),
                // Shipped in the default list but INERT until `[weather]
                // enabled = true`: with no reading the widget arm returns
                // `None` and the id occupies no columns, exactly as `gpu` does
                // on a machine with no GPU. Don't "fix" this by removing it —
                // it is what makes enabling `[weather]` a one-line change.
                "weather".into(),
                // Same arrangement: the provider-VM burn badge is INERT (no
                // ticker slot, no columns) until an `[env.*]` names an API
                // provider and a read lists something.
                "fleet".into(),
                "date".into(),
                "clock".into(),
            ],
            // `help` is the clickable `?` chip — the one always-visible pointer
            // at the help system. Drop it from the list to hide it.
            bottom_left: vec!["help".into(), "drawer".into(), "keyhints".into()],
            bottom_right: vec![
                "pr".into(),
                "tests".into(),
                "loc".into(),
                "disk".into(),
                "status".into(),
            ],
            date_format: "%a %b %-d".into(),
            clock_format: "%H:%M".into(),
            fleet_always_show: false,
        }
    }
}

/// `[limits]` — resource ceilings for thegn-spawned `cargo` test/discovery
/// runs. When `systemd-run` is available, an explicit run executes in a
/// transient `--user --scope` with these caps so a heavy suite can't pin the
/// machine or trigger a global OOM that takes the terminal session down; the
/// scope teardown on exit also reaps orphaned children. (The yazi files-drawer
/// has its own containment under `[drawer]`.)
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct LimitsConfig {
    /// `CPUQuota` for test/discovery runs (e.g. "150%" = 1.5 cores). Empty =
    /// uncapped. thegn never auto-runs tests, but an explicit run is still
    /// capped so a heavy suite can't pin the machine.
    pub test_cpu_quota: String,
    /// `MemoryMax` for test/discovery runs (e.g. "4G"). Empty = uncapped.
    pub test_mem_max: String,
    /// `nice` increment applied to test/discovery runs when no systemd scope is
    /// available (and as `Nice=` inside the scope when it is). 0 disables.
    pub test_nice: i32,
    /// Max concurrent test/discovery jobs across all worktrees. 1 keeps an
    /// explicit run from competing with another worktree's run for cores.
    pub test_max_parallel: usize,
    /// Wall-clock ceiling (seconds) for an explicit test run or named job
    /// before its process group is killed. Generous, since suites legitimately
    /// take a while; the point is that a wedged run (e.g. blocked on a build
    /// lock) can't hang the panel forever. 0 disables the deadline.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub test_timeout_secs: u64,
    /// Wall-clock ceiling (seconds) for test *discovery*. Discovery should be
    /// near-instant (we use no-compile listing where possible), so a short cap
    /// surfaces "another build holds the cargo lock" instead of spinning. 0
    /// disables the deadline.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub discover_timeout_secs: u64,
    /// Run thegn-spawned `cargo` (test + discovery) under a private
    /// `CARGO_TARGET_DIR` (`<worktree>/target/thegn`) so it never blocks on
    /// the build-directory lock held by the user's own `cargo`/rust-analyzer.
    /// Costs a separate artifact cache; set false to share the default `target`.
    pub isolated_target_dir: bool,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        LimitsConfig {
            test_cpu_quota: "150%".into(),
            test_mem_max: "4G".into(),
            test_nice: 10,
            test_max_parallel: 1,
            test_timeout_secs: 1800,
            discover_timeout_secs: 45,
            isolated_target_dir: true,
        }
    }
}

/// `[disk]` — per-worktree disk-usage visibility, cleanup, and shared
/// build-cache knobs. Per-worktree `target/` dirs are the dominant disk cost
/// when developing across many worktrees; these surface it, reclaim it, and
/// dedup compilation. All off by default except visibility.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DiskConfig {
    /// Show per-worktree size badges in the sidebar and the statusbar total.
    /// `false` also hides already-cached sizes, not just future scans.
    pub show_sizes: bool,
    /// `thegn disk` prints a warning line once total worktree disk exceeds this
    /// many GiB, along with the reclaimable figure. 0 disables the line.
    ///
    /// **This is a reporting threshold only.** The statusbar's disk badge is a
    /// *free-space* alert (`[stats] disk_free_warn` / `disk_free_critical`), and
    /// so is the automatic `reclaim_on_low_disk` eviction: an absolute GiB total
    /// is permanently tripped on a machine that runs many worktrees, and a
    /// threshold that is always red is indistinguishable from no threshold. Keep
    /// this for `thegn disk` reports; drive behaviour off free space.
    pub warn_threshold_gb: u64,
    /// Per-worktree size TTL (seconds): the background scan skips entries
    /// measured more recently, and pumps at a quarter of this so a
    /// budget-bounded round still sweeps everything inside one window. The scan
    /// runs off the event loop (never blocks it) and is cached in the DB.
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub scan_interval_secs: u64,
    /// Worktrees `du`'d per background round; the active worktree and any
    /// never-measured one go first, so a freshly created worktree is never stuck
    /// behind a queue of stale multi-GB re-measurements. `0` = unlimited.
    pub max_scan_per_round: u32,
    /// Automatically `cargo clean` a worktree's `target/` when its branch is
    /// merged (PR → MERGED). The checkout is kept; only build artifacts go. The
    /// active worktree and any with a running build are never touched.
    pub auto_clean_on_merge: bool,
    /// Also auto-clean when a PR is closed without merging (open → CLOSED).
    pub clean_on_pr_closed: bool,
    /// Reclaim a worktree's `target/` once nothing in it — source *or* build
    /// output — has been touched for this many days. 0 disables the rule.
    ///
    /// The merge/close rules above cover *completion*; this covers
    /// **abandonment**, which is the case that actually fills a disk: a worktree
    /// with no PR, or one the work drifted away from, holding GiB forever. It is
    /// deliberately timid — the active worktree, one with a running build, one
    /// with uncommitted changes, and any `target/` under
    /// [`crate::disk_reclaim::MIN_RECLAIM_BYTES`] are all exempt — because
    /// an unexpected cold rebuild costs an agent mid-task real wall-clock.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_DAYS"))]
    pub idle_clean_days: u32,
    /// Reap Cargo fingerprint generations beyond the two newest per package and
    /// unit kind after this many untouched days, capped at a three-day safety
    /// floor. Defaults to two weeks; the newest two footprints for each group
    /// are always kept. This applies to active and dirty worktrees too; a
    /// running slot or held `.cargo-lock` still skips that profile.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_DAYS"))]
    pub generation_min_age_days: u32,
    /// Under genuine disk pressure, evict least-recently-touched `target/` dirs
    /// until the planned free-space target of `[stats] disk_free_warn` plus
    /// `LOW_DISK_OVERSHOOT_PCT` is reached, bounded by eligible candidates.
    ///
    /// Engages only at or below `[stats] disk_free_critical`, so it is silent on
    /// a roomy disk and needs no absolute GiB figure of its own (an absolute
    /// total is permanently tripped on a machine that runs many worktrees, and a
    /// permanently-tripped threshold carries no information). Unlike the idle
    /// rule this does NOT exempt uncommitted work — pressure is a real
    /// emergency — but it still never touches the active worktree, a running
    /// build, or anything touched within the last hour.
    pub reclaim_on_low_disk: bool,
    /// Inject `RUSTC_WRAPPER=sccache` into interactive panes so dependency
    /// compilation is shared across worktrees. No-op if `sccache` isn't on PATH.
    pub sccache: bool,
    /// `SCCACHE_DIR` for the shared cache. Empty = sccache's own default.
    /// `~` expands to home; a relative path resolves against the repo root.
    pub sccache_dir: String,
    /// Shared target root for interactive panes. Each worktree receives a
    /// stable private subdirectory so Cargo cannot reuse local crates compiled
    /// from another checkout; sccache can share compatible compiler results.
    /// Empty = off.
    /// `~` expands to home; a relative path resolves against the repo root.
    pub shared_target_dir: String,
}

impl Default for DiskConfig {
    fn default() -> Self {
        DiskConfig {
            show_sizes: true,
            warn_threshold_gb: 100,
            scan_interval_secs: 45,
            max_scan_per_round: 4,
            auto_clean_on_merge: true,
            clean_on_pr_closed: false,
            idle_clean_days: 14,
            generation_min_age_days: 14,
            reclaim_on_low_disk: true,
            sccache: false,
            sccache_dir: String::new(),
            shared_target_dir: String::new(),
        }
    }
}

/// `[session]` — snapshot/restore hardening plus worktree-create UX: scrollback
/// capture/repaint, restore-time stale-agent-dot grace, jump-to-new-worktree.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SessionConfig {
    /// Max plain-text scrollback lines captured per pane on snapshot and
    /// repainted on restore. 0 disables scrollback capture (panes restore blank,
    /// exactly the pre-feature behavior).
    pub scrollback_lines: u32,
    /// Restore-time stale-state grace (seconds). A persisted `active`/`running`
    /// activity dot whose last live signal is older than this at resurrection is
    /// downgraded to a settled state. Applied once at restore; the live activity
    /// FSM is untouched.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub restore_grace_secs: u64,
    /// Whether creating a worktree (Alt+w) jumps to its new tab vs. background.
    pub focus_on_create: bool,
    /// Max **parked** workspaces kept resident (panes alive) for instant
    /// switch-back, beyond the active one. Past this the least-recently-used
    /// parked workspace is evicted and its panes reaped (it re-resurrects on the
    /// next visit), bounding PTY fd/thread growth over a long multi-workspace
    /// session. `0` = no pooling (reap on every switch); default is generous.
    pub resident_pool_limit: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        SessionConfig {
            scrollback_lines: 500,
            restore_grace_secs: 600,
            focus_on_create: true,
            resident_pool_limit: 16,
        }
    }
}

/// `[pr]` — GitHub PR data feeding the right panel.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct PrConfig {
    /// Cache TTL (seconds) before a live `gh` re-fetch.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub ttl_secs: u64,
}

impl Default for PrConfig {
    fn default() -> Self {
        PrConfig { ttl_secs: 30 }
    }
}

// The `[ci]` provider config family lives in the `config_ci` sibling module
// (kept flat); re-exported so `crate::config::*` paths are unchanged.
pub use crate::config_ci::{
    CiAutofixConfig, CiAutofixMode, CiAutofixOverlay, CiConfig, CiProviderKind, GitLabCiConfig,
};

pub use crate::config_forge::{ForgeConfig, ForgeKind};
// The `[[presets]]` launch-configuration family lives in `config_presets` to
// keep this god-file flat; re-exported so `config::{Preset, PresetMode}` paths
// keep working.
pub use crate::config_issues::{
    GitHubIssuesConfig, IssueAccount, IssueProviderKind, IssueStartConfig, IssuesConfig,
    JiraApiVersion, JiraConfig, LinearConfig,
};
pub use crate::config_loc::LocConfig;
// The `[pipeline]` / `[[pipeline.stages]]` family lives in `config_pipeline`
// (pure module, coverage-gated); re-exported so `config::{Pipeline, ...}` paths
// work like every other family here.
pub use crate::config_pipeline::{OnBlocked, Pipeline, PipelineStage};
pub use crate::config_presets::{Preset, PresetCommand, PresetMode};
pub use crate::config_push::{PushConfig, PushInboxConfig, PushKind};

pub use crate::config_calendar::{
    CalendarAccount, CalendarConfig, CalendarProviderKind, TimeFormat, WeekStart, WorldClock,
};
// `[weather]` is the other half of the date/time surfaces (the masthead widget
// and the popup's weather block), and lives in its own module for the same
// reason `[calendar]` does.
pub use crate::config_weather::{WeatherConfig, WeatherProviderKind, WeatherUnits};
// `[inbox]` (THE-2214): global-only, in no overlay; its own module.
pub use crate::config_inbox::{InboxAccount, InboxConfig, InboxKind, SlackSocketConfig};

/// `[apps]` — top-level sub-app tab ordering and startup focus.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct AppsConfig {
    /// Tab focused on startup: a built-in id or `plugin:<plugin>:<contribution>`.
    #[schemars(with = "AppTabId")]
    pub default_tab: String,
    /// Order for `work` and plugin app tabs. Unlisted tabs are appended; duplicates are ignored.
    #[schemars(with = "Vec<AppTabId>")]
    pub tab_order: Vec<String>,
}

impl Default for AppsConfig {
    fn default() -> Self {
        AppsConfig {
            default_tab: "work".into(),
            tab_order: vec!["work".into()],
        }
    }
}

impl AppsConfig {
    /// Built-in app tab ids. Only `work` remains; every other tab is a plugin
    /// contribution (`plugin:<plugin>:<contribution>`) resolved by the host
    /// after plugin discovery.
    pub const BUILTIN_TABS: [&'static str; 1] = ["work"];

    /// Retired built-in tab ids. Configs written for an older build may still
    /// name them in `[apps]`; they are accepted and ignored so such a config
    /// keeps loading.
    pub const RETIRED_TABS: [&'static str; 1] = ["observe"];

    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let known = Self::BUILTIN_TABS.join(", ");
        let accepted = |id: &str| {
            Self::BUILTIN_TABS.contains(&id)
                || Self::RETIRED_TABS.contains(&id)
                || Self::is_plugin_tab_id(id)
        };
        let default = self.default_tab.trim();
        if !accepted(default) {
            errors.push(format!(
                "unknown app tab {:?}; known tabs are {known} or plugin:<plugin>:<contribution>",
                default
            ));
        }
        for (index, id) in self.tab_order.iter().enumerate() {
            let id = id.trim();
            if !accepted(id) {
                errors.push(format!(
                    "apps.tab_order[{index}]: unknown app tab {id:?}; known tabs are {known} or plugin:<plugin>:<contribution>"
                ));
            }
        }
        errors
    }

    /// Whether `id` is a syntactically valid namespaced plugin contribution id.
    pub fn is_plugin_tab_id(id: &str) -> bool {
        let mut parts = id.split(':');
        let (Some("plugin"), Some(plugin), Some(contribution), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        [plugin, contribution].iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
    }
}

/// Schema-only built-in enum and plugin-id pattern for public string ids.
struct AppTabId;

impl schemars::JsonSchema for AppTabId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "AppTabId".into()
    }

    // Keep this tiny schema inline at each use site, as it was before the
    // Schemars 1.x API migration.
    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "anyOf": [
                { "enum": ["work"] },
                { "pattern": "^plugin:[A-Za-z0-9._-]+:[A-Za-z0-9._-]+$" }
            ]
        })
    }
}

/// `[watch]` — the per-session daemon that pushes live panel updates.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct WatchConfig {
    /// Seconds between PR refreshes (back-off applies on rate limits).
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub pr_interval_secs: u64,
}

impl Default for WatchConfig {
    fn default() -> Self {
        WatchConfig {
            pr_interval_secs: 20,
        }
    }
}

/// `[log]` — diagnostics. The stderr sink is always on (level-gated); the file
/// sink under `dir` is opt-in. `THEGN_LOG` (env) is a `tracing`-style filter
/// that overrides `level` per-module.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct LogConfig {
    pub level: LogLevel,
    /// Mirror diagnostics to a rotating file under `dir`.
    pub file: bool,
    /// Log directory ("" => `$XDG_STATE_HOME/thegn/logs`). Tilde-expanded.
    pub dir: String,
    /// Rotate the active log once it exceeds this many MiB.
    pub rotation_size_mb: u64,
    /// How many rotated files to keep.
    pub max_files: usize,
    pub format: LogFormat,
    /// Rotate `thegn-stderr.log` aside at startup when it exceeds this many MiB
    /// (the compositor's captured stderr is uncapped in-session; this bounds it
    /// across restarts). The audit log is bounded by the same cap.
    pub stderr_cap_mb: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig {
            level: LogLevel::Info,
            file: false,
            dir: String::new(),
            rotation_size_mb: 5,
            max_files: 5,
            format: LogFormat::Text,
            stderr_cap_mb: 5,
        }
    }
}

impl LogConfig {
    /// Whether `[log] level` is set by a source other than the built-in default:
    /// the config file (`path`, else the default location), the active profile
    /// overlay, or a `--set` override. The loaded `level` alone cannot say,
    /// because an explicit `info` equals the default. Environment variables are
    /// not consulted here. A source that cannot be read counts as not set.
    pub fn level_configured(path: Option<PathBuf>, overrides: &[String]) -> bool {
        if overrides.iter().any(|ov| {
            ov.split_once('=')
                .is_some_and(|(key, _)| crate::config_compat::canonical_key(key) == "log.level")
        }) {
            return true;
        }
        let sets_level = |file: &Path| {
            matches!(read_tolerant_config_source(file), Ok(Some(body))
                if toml::from_str::<toml::Value>(&body)
                    .ok()
                    .and_then(|raw| raw.get("log")?.get("level").cloned())
                    .is_some())
        };
        sets_level(&path.unwrap_or_else(Config::path))
            || Config::profile_overlay_path(&ProcessEnv).is_some_and(|file| sets_level(&file))
    }

    /// The resolved log directory (default under `$XDG_STATE_HOME/thegn`).
    /// A nonblank `dir` is used literally, trailing whitespace included, so an
    /// existing destination keeps naming the same directory.
    pub fn dir_path(&self) -> PathBuf {
        if self.dir.trim().is_empty() {
            util::xdg_state_home().join("thegn/logs")
        } else {
            PathBuf::from(util::expand_tilde(&self.dir))
        }
    }
}

/// `[diagnostics]` — crash-report capture and the reserved crash-forwarding
/// sink. Crash reports are local-first and always on; nothing is forwarded off
/// the machine by default (`crash_sink` is a reserved provider-seam kind).
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DiagnosticsConfig {
    /// Write a crash report on every panic (under `$XDG_STATE_HOME/thegn/crash`).
    pub crash_reports: bool,
    /// How many crash reports to retain (oldest pruned).
    pub crash_retention: usize,
    /// In-memory WARN+ ring size (events) captured for crash reports / bundles.
    pub ring_size: usize,
    /// Forward crash reports to an external Sentry-protocol tracker. RESERVED —
    /// not implemented; a non-empty value is rejected at load, never silently
    /// ignored. Leave empty (the default) for zero network I/O.
    pub crash_sink: String,
}

/// `[update]` — automatic release notices. The release check is an
/// unauthenticated request to the GitHub releases API and is cached daily.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct UpdateConfig {
    /// Check GitHub once per day for a newer release and show a notice.
    /// Unset: on for stable builds, off for dev builds. An explicit `true` or
    /// `false` applies on every channel. `THEGN_UPDATE_CHECK=false` is a final
    /// opt-out, including over `--set`; `true` overrides the file, while an
    /// explicit `--set` takes precedence over `true`.
    pub check: Option<bool>,
}

impl UpdateConfig {
    /// Whether the release check runs on this channel.
    pub fn check_enabled(&self, dev_channel: bool) -> bool {
        self.check.unwrap_or(!dev_channel)
    }
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        DiagnosticsConfig {
            crash_reports: true,
            crash_retention: crate::diagnostics::DEFAULT_CRASH_RETENTION,
            ring_size: crate::diagnostics::DEFAULT_RING_CAPACITY,
            crash_sink: String::new(),
        }
    }
}

impl DiagnosticsConfig {
    /// Validate the reserved crash-sink kind: any non-empty value is rejected
    /// (implemented-or-`reserved` house rule) so a typo/aspiration fails loudly
    /// instead of silently performing no forwarding.
    pub fn validate_crash_sink(&self) -> Result<(), String> {
        if self.crash_sink.trim().is_empty() {
            Ok(())
        } else {
            Err(format!(
                "[diagnostics] crash_sink = {:?} is reserved (crash forwarding is not yet \
                 implemented); leave it empty",
                self.crash_sink
            ))
        }
    }
}

/// `[sandbox.remote]` — optionally run a worktree on a remote machine. Empty
/// `host` means local (the default); set it (e.g. `user@devbox`) to enable.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RemoteConfig {
    pub host: String, // "" => local
    pub port: u16,
    pub transport: RemoteTransport,
    pub mode: RemoteMode,
    pub remote_dir: String,  // where remote worktrees live (mode=remote)
    pub forward_agent: bool, // ssh -A so remote git push uses the host agent
}

impl Default for RemoteConfig {
    fn default() -> Self {
        RemoteConfig {
            host: String::new(),
            port: 22,
            transport: RemoteTransport::Mosh,
            mode: RemoteMode::Remote,
            remote_dir: "~/thegn-worktrees".into(),
            // THE-66: agent forwarding is OFF by default. A remote that must
            // `git push` with the host agent sets `forward_agent = true`
            // explicitly. Managed/loopback classes force it off regardless
            // (see `crate::hostkey::HostKeyClass::forward_agent_allowed`).
            forward_agent: false,
        }
    }
}

impl RemoteConfig {
    /// Whether a remote host is configured (otherwise everything is local).
    pub fn is_remote(&self) -> bool {
        !self.host.trim().is_empty()
    }
}

/// `[env.<name>]` — a named, reusable execution environment. Selected per
/// workspace/repo/worktree (DB `env_name`, repo `.thegn.*` `env =`, or the
/// global `[sandbox] default_env`) and resolved by [`Config::resolve_env`].
///
/// An env bundles *placement* (where it runs), an isolation *overlay* (applied
/// on top of the base `[sandbox]`), and a *data* mode (where files live), plus
/// placement-specific `[env.<name>.{ssh,k8s,provider}]` sub-tables.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct EnvConfig {
    /// Where this env's processes run.
    pub placement: PlacementMode,
    /// `[host.<name>]` this env lands on (host lifecycle is paid once and
    /// shared across every env/worktree that references it). Empty ⇒ derived
    /// from the inline ssh/provider tables. See [`crate::host_config`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// Where the worktree files live (defaults to "in the env").
    pub data: DataMode,
    /// Isolation overlay applied on top of the base `[sandbox]` (+ profile +
    /// repo overlay). e.g. `backend = "podman"`, `image = "..."`, `profile`.
    #[serde(skip_serializing_if = "SandboxOverlay::is_empty")]
    pub sandbox: SandboxOverlay,
    /// `[env.<name>.ssh]` — SSH/mosh connection knobs (placement = ssh).
    #[serde(skip_serializing_if = "EnvSshConfig::is_default")]
    pub ssh: EnvSshConfig,
    /// `[env.<name>.builder]` — capacity gates for this SSH build host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builder: Option<EnvBuilderConfig>,
    /// `[env.<name>.k8s]` — Kubernetes pod target (placement = k8s).
    #[serde(skip_serializing_if = "EnvK8sConfig::is_default")]
    pub k8s: EnvK8sConfig,
    /// `[env.<name>.provider]` — managed-sandbox provider (placement = provider).
    #[serde(skip_serializing_if = "EnvProviderConfig::is_default")]
    pub provider: EnvProviderConfig,
    /// Per-env override of `[sandbox] failover`; `None` ⇒ inherit.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_failover_opt"
    )]
    pub failover: Option<FailoverMode>,
    /// Opt-in fallback for headless agent launches when this env cannot start.
    /// `local` retries in the configured local sandbox; unset preserves halt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_failover: Option<AgentFailover>,
    /// Requested placement class (`None` ⇒ inherit `[placement] mode`); clamped by the resolved mode floor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement_mode: Option<PlacementModePref>,
    /// `[env.<name>.resources]` — the declared resource ask the placement
    /// engine reserves (fields fall back to `[placement.default_resources]`).
    #[serde(skip_serializing_if = "ResourcesDecl::is_empty")]
    pub resources: ResourcesDecl,
    /// Record (and route — toast/sound per `[notifications]`) a
    /// `worktree_created` "worktree `<branch>` ready" notification when a
    /// worktree on this env finishes bring-up. Off by default: a local
    /// worktree is ready before you look up, so the row is noise. Opt in per
    /// env where bring-up is slow enough to walk away from (a provider
    /// sandbox, a remote host). The status line reports readiness either way.
    #[serde(skip_serializing_if = "is_false")]
    pub notify_ready: bool,
}

impl Config {
    /// Whether a worktree that just came up on env `env_name` should emit the
    /// "worktree ready" notification — the env's `notify_ready`, `false` for
    /// an unknown/empty env (the ambient local default never notifies).
    pub fn notify_ready_for_env(&self, env_name: &str) -> bool {
        self.env.get(env_name).is_some_and(|e| e.notify_ready)
    }
}

pub use crate::config_env_tables::{
    EnvBuilderConfig, EnvK8sConfig, EnvProviderConfig, EnvProviderKind, EnvSshConfig,
    MetricsConfig, MetricsTarget, MetricsTargetKind, ModelCredentials,
    NativePaneCredentialCategory, NativePaneCredentialGrant, NixInstaller, OpenAiNetwork,
    ProviderConnect, ProviderExecMode, SandboxEgress, provider_scale_to_zero,
    provider_self_suspends, ssh_reached_provider_kind, vps_provider_kind,
};

/// `[sandbox]` — containerize/sandbox a worktree's interactive process. On by
/// default; `backend = "auto"` walks `backend_chain` and lands on the host only
/// when that chain itself names `host` — otherwise it refuses to become a host
/// shell when no sandbox is available.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FileAccess {
    Worktree,
    #[default]
    WorktreePlusCaches,
    Custom,
    All,
    Host,
    None,
}

pub use crate::config_sandbox::{
    GitCredential, GitTransport, SandboxGitConfig, SandboxGitMode, SandboxGitOverlay, SandboxLimits,
};

// The `[sandbox.vpn]` config family lives in the `config_vpn` sibling module
// (kept flat); re-exported so `crate::config::*` paths are unchanged.
pub use crate::config_vpn::{
    CustomVpnConfig, NetbirdConfig, OpenvpnConfig, TailscaleConfig, VpnConfig, VpnDnsMode, VpnMode,
    VpnOnError, VpnProviderKind, WireguardConfig, ZerotierConfig,
};

// ── Ingress sharing (`[share]`) ─────────────────────────────────────────────
// The *inbound* sibling of `[sandbox.vpn]`: expose a service running inside a
// worktree (a dev server, a PR preview, a webhook/OAuth callback) at a public
// URL. Like the VPN seam this is provider-pluggable; `bore` is the first
// backend. Worktree-level, not a sandbox-network attribute, so it lives at the
// top level rather than under `[sandbox]`.

config_enum! {
    /// `[share] provider` — which tunnel backend gives a worktree port a URL.
    /// `none` (default) disables sharing. The other values are the built-in
    /// backends; there are no plugin backends.
    pub enum ShareProviderKind: "share provider" {
        None = "none" | "off",
        Bore = "bore",
        Frp = "frp",
        Tailscale = "tailscale" | "ts",
        Iroh = "iroh" | "dumbpipe",
    } default = None;
}
config_enum! {
    /// `[share.frp] proxy_type` — how frp exposes the port. `https`/`http` get a
    /// vhost subdomain URL; `tcp`/`udp` get a `host:port` address.
    pub enum FrpProxyType: "frp proxy_type" {
        Https = "https",
        Http = "http",
        Tcp = "tcp",
        Udp = "udp",
    } default = Https;
}
config_enum! {
    /// `[share] visibility` — who can reach the share. `bore` only does
    /// `public` (anyone with the URL); `private` (identity-scoped) is reserved
    /// for the iroh/zrok backends.
    pub enum ShareVisibility: "share visibility" {
        Public = "public",
        Private = "private",
    } default = Public;
}
config_enum! {
    /// `[share] on_error` — what to do when a share can't be brought up.
    ///  - `fail` (default): surface the error; the share does not start.
    ///  - `warn`: log a warning and carry on (no URL).
    pub enum ShareOnError: "share on_error" {
        Fail = "fail",
        Warn = "warn",
    } default = Fail;
}
impl std::error::Error for ShareOnError {}
config_enum! {
    /// Who a share is for — the intent the reach-picker offers. Each maps to a
    /// provider via the `[share] public`/`team`/`peer` keys.
    ///  - `public` — anyone with the link (the internet).
    ///  - `team`   — your tailnet / a teammate (identity-scoped).
    ///  - `peer`   — a specific machine you hand a ticket to (P2P).
    pub enum ShareReach: "share reach" {
        Public = "public",
        Team = "team",
        Peer = "peer",
    } default = Public;
}

/// `[share]` — expose a worktree-local port at a public URL. Disabled by
/// default (`provider = "none"`). Only the selected provider's sub-table is
/// consulted.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ShareConfig {
    pub provider: ShareProviderKind,
    pub visibility: ShareVisibility,
    pub on_error: ShareOnError,
    /// Seconds to wait for the share's URL to appear before applying `on_error`.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub ready_timeout_secs: u64,
    /// Safety guard: when `false`, refuse any share reachable from the public
    /// internet (frp http(s), tailscale `funnel`). Private/team/peer shares are
    /// unaffected. Default `true`.
    pub allow_public: bool,
    /// Intent-first reach → provider mapping for the reach picker. Each defaults
    /// to `none` (unset); when ≥2 are set, `Alt+Shift+S` offers a picker. When
    /// all are unset, the single `provider` is used (no picker).
    pub public: ShareProviderKind,
    pub team: ShareProviderKind,
    pub peer: ShareProviderKind,
    pub bore: BoreConfig,
    pub frp: FrpConfig,
    pub tailscale: TailscaleShareConfig,
    pub iroh: IrohShareConfig,
}

impl Default for ShareConfig {
    fn default() -> Self {
        ShareConfig {
            provider: ShareProviderKind::None,
            visibility: ShareVisibility::Public,
            on_error: ShareOnError::Fail,
            ready_timeout_secs: 20,
            allow_public: true,
            public: ShareProviderKind::None,
            team: ShareProviderKind::None,
            peer: ShareProviderKind::None,
            bore: BoreConfig::default(),
            frp: FrpConfig::default(),
            tailscale: TailscaleShareConfig::default(),
            iroh: IrohShareConfig::default(),
        }
    }
}

impl ShareConfig {
    /// Whether sharing is requested at all (a default `provider` or any reach key).
    pub fn is_enabled(&self) -> bool {
        self.provider != ShareProviderKind::None || !self.configured_reaches().is_empty()
    }

    /// The provider mapped to a reach (`none` if that reach is unset).
    pub fn reach_provider(&self, reach: ShareReach) -> ShareProviderKind {
        match reach {
            ShareReach::Public => self.public,
            ShareReach::Team => self.team,
            ShareReach::Peer => self.peer,
        }
    }

    /// Reaches that map to a real provider, in public→team→peer order. `Public`
    /// is omitted when `allow_public` is off, so the picker never offers a
    /// reach the safety guard would refuse.
    pub fn configured_reaches(&self) -> Vec<ShareReach> {
        [ShareReach::Public, ShareReach::Team, ShareReach::Peer]
            .into_iter()
            .filter(|&r| self.reach_provider(r) != ShareProviderKind::None)
            .filter(|&r| r != ShareReach::Public || self.allow_public)
            .collect()
    }
}
/// `[forward]` — automatically forward dev-server ports bound *inside* a
/// worktree's local container sandbox to the host for browser preview. The
/// *outbound-localhost* sibling of [`ShareConfig`]: `[share]` exposes a port at a
/// public URL; `[forward]` makes a sandbox-internal port reachable on the host.
/// Forwards bind loopback by default; non-loopback binds are refused unless
/// `allow_external_bind` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ForwardConfig {
    /// Auto-detect newly-bound ports inside the worktree's sandbox and forward
    /// them to the host. When `false`, only an explicit `thegn forward` acts.
    pub auto: bool,
    /// Host-port allocation range (`"lo-hi"`, inclusive) used when a detected
    /// port's own number is already taken on the host. Malformed ⇒ `8000-8999`.
    pub range: String,
    /// Maximum concurrent connections per reverse tunnel run. `0` rejects all
    /// connections; values above Tokio's permit limit are clamped.
    pub reverse_max_connections: usize,
    /// Process-wide maximum concurrent reverse-tunnel host connections. `0`
    /// rejects all connections; values above Tokio's permit limit are clamped.
    /// Read when the first reverse tunnel starts; restart the process to change.
    pub reverse_max_connections_total: usize,
    /// Seconds before a stalled reverse-tunnel write closes its connection and
    /// shared tunnel run. Zero uses the 60-second default. Read when a tunnel
    /// starts or reconnects; a running tunnel keeps its starting value.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub reverse_write_stall_secs: u64,
    /// Seconds without tunnel traffic before closing a connection. Zero
    /// disables this deadline. Read when a tunnel starts or reconnects; a
    /// running tunnel keeps its starting value.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub reverse_idle_secs: u64,
    /// Maximum total seconds for a tunnelled connection. Zero disables this
    /// deadline. Read when a tunnel starts or reconnects; a running tunnel
    /// keeps its starting value.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub reverse_lifetime_secs: u64,
    /// Container ports never to forward (e.g. an in-sandbox database or sshd).
    pub ignore: Vec<u16>,
    /// If non-empty, an allowlist: ONLY these container ports are forwarded.
    pub only: Vec<u16>,
    /// Host interface to bind forwards on. Non-loopback binds are refused by
    /// default; enabling `allow_external_bind` exposes forwarded ports there.
    pub bind: String,
    /// Detector poll cadence in seconds (how often the sandbox is scanned for
    /// newly-bound listening ports).
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub poll_secs: u64,
    /// Browser command for the "open in browser" action and `open_on_detect`:
    /// an argv template with quoted args and a `%s` placeholder (the URL is
    /// appended if absent); no shell. An explicit value is final (no fallback).
    /// Empty ⇒ `$BROWSER` (a ':'-separated fallback list), then the OS opener
    /// (`xdg-open`/`open`/`rundll32`). Only http/https URLs are opened.
    pub browser: String,
    /// Open the browser automatically when a new forward comes up.
    pub open_on_detect: bool,
    /// Permit a non-loopback `bind`. Off by default: a non-loopback bind exposes
    /// every forwarded sandbox port on that interface.
    pub allow_external_bind: bool,
}

impl Default for ForwardConfig {
    fn default() -> Self {
        ForwardConfig {
            auto: true,
            range: "8000-8999".into(),
            reverse_max_connections: 256,
            reverse_max_connections_total: 1024,
            reverse_write_stall_secs: 60,
            reverse_idle_secs: 7200,
            reverse_lifetime_secs: 86400,
            ignore: Vec::new(),
            only: Vec::new(),
            bind: "127.0.0.1".into(),
            poll_secs: 2,
            browser: String::new(),
            open_on_detect: false,
            allow_external_bind: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Normalized reverse-tunnel deadline settings in seconds; write-stall zero is
/// 60 seconds, while idle and lifetime zero are disabled (`None`).
pub struct TunnelDeadlineSecs {
    /// Write-stall limit; zero is normalized to 60 seconds.
    pub write_stall: u64,
    /// Idle limit; `None` means disabled (configured zero).
    pub idle: Option<u64>,
    /// Lifetime limit; `None` means disabled (configured zero).
    pub lifetime: Option<u64>,
}

impl ForwardConfig {
    /// Return normalized tunnel deadlines: write-stall zero becomes 60, while
    /// idle and lifetime zero become `None` (disabled).
    pub fn tunnel_deadlines(&self) -> TunnelDeadlineSecs {
        TunnelDeadlineSecs {
            write_stall: if self.reverse_write_stall_secs == 0 {
                60
            } else {
                self.reverse_write_stall_secs
            },
            idle: (self.reverse_idle_secs != 0).then_some(self.reverse_idle_secs),
            lifetime: (self.reverse_lifetime_secs != 0).then_some(self.reverse_lifetime_secs),
        }
    }
}

/// `[share.bore]` — <https://github.com/ekzhang/bore>, a tiny TCP tunnel. The
/// client connects out to a relay (`to`) and exposes the local port at
/// `to:<remote_port>`. Run your own `bore server` and set `to`/`secret`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct BoreConfig {
    /// Relay server host (the machine running `bore server`). `""` falls back to
    /// the public `bore.pub` instance (no secret, best-effort).
    pub to: String,
    /// Optional shared HMAC secret (secrets-ref `"env:BORE_SECRET"` /
    /// `"file:~/.bore/secret"`); must match the server's `--secret`.
    pub secret: String,
    /// Remote port to bind on the relay. `0` = let the relay choose.
    pub remote_port: u16,
    /// Local interface the dev server listens on (forwarded to the relay).
    pub local_host: String,
    /// Extra `bore local` flags for anything not modeled here.
    pub extra_args: Vec<String>,
}

impl Default for BoreConfig {
    fn default() -> Self {
        BoreConfig {
            to: String::new(),
            secret: String::new(),
            remote_port: 0,
            local_host: "127.0.0.1".into(),
            extra_args: Vec::new(),
        }
    }
}

/// `[share.frp]` — <https://github.com/fatedier/frp>, a self-hosted reverse
/// proxy. The client (`frpc`) connects out to your `frps` server and exposes the
/// worktree port; `https`/`http` get a vhost subdomain, `tcp`/`udp` a remote
/// port. The public address is derived from config (frpc never prints it).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct FrpConfig {
    /// `frps` server host (required). Empty ⇒ the provider errors at start.
    pub server_addr: String,
    /// `frps` control port.
    pub server_port: u16,
    /// Shared token (secrets-ref `"env:FRP_TOKEN"` / `"file:~/.frp/token"`);
    /// must match the server's `auth.token`.
    pub token: String,
    pub proxy_type: FrpProxyType,
    /// The base domain the server serves subdomains under (its `subDomainHost`),
    /// e.g. `share.example.com` — used to derive the `https`/`http` URL.
    pub subdomain_host: String,
    /// Subdomain label for `https`/`http`. Empty ⇒ a deterministic per-worktree
    /// slug (`<worktree>-<port>`), so a worktree's preview URL is stable.
    pub subdomain: String,
    /// Remote port for `tcp`/`udp`. Must be nonzero because Thegn publishes a
    /// fixed address and does not implement server-assigned-port discovery.
    pub remote_port: u16,
    /// Match the server's `vhostHTTPPort` (default 80) for the derived HTTP URL.
    pub vhost_http_port: u16,
    /// Match the server's `vhostHTTPSPort` (default 443) for the derived HTTPS URL.
    pub vhost_https_port: u16,
    /// Reserved for forward compatibility. Nonempty values are rejected until
    /// each field has a typed, audited representation.
    pub extra: Vec<String>,
}

impl Default for FrpConfig {
    fn default() -> Self {
        FrpConfig {
            server_addr: String::new(),
            server_port: 7000,
            token: "env:FRP_TOKEN".into(),
            proxy_type: FrpProxyType::Https,
            subdomain_host: String::new(),
            subdomain: String::new(),
            remote_port: 0,
            vhost_http_port: 80,
            vhost_https_port: 443,
            extra: Vec::new(),
        }
    }
}

/// `[share.tailscale]` — expose the worktree port over the worktree's existing
/// `[sandbox.vpn]` tailscale tunnel. `serve` (default) keeps it tailnet-private;
/// `funnel = true` publishes it to the public internet. Requires
/// `[sandbox.vpn] provider = "tailscale"` (or `headscale`) on the worktree.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct TailscaleShareConfig {
    /// `false` (default) ⇒ `tailscale serve` (tailnet-only). `true` ⇒
    /// `tailscale funnel` (public internet; ports limited to 443/8443/10000).
    pub funnel: bool,
    /// HTTPS port to expose on (serve/funnel default 443).
    pub https_port: u16,
}

impl Default for TailscaleShareConfig {
    fn default() -> Self {
        TailscaleShareConfig {
            funnel: false,
            https_port: 443,
        }
    }
}

/// `[share.iroh]` — a peer-to-peer TCP tunnel over iroh via `dumbpipe`
/// (<https://github.com/n0-computer/dumbpipe>). NAT-traversing, relay-fallback;
/// the consumer connects with `dumbpipe connect-tcp <ticket>` (not a browser),
/// so the "address" is a ticket. For a self-hosted `iroh-relay`, pass dumbpipe's
/// relay flag/env via `extra_args`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct IrohShareConfig {
    /// Extra `dumbpipe listen-tcp` flags (e.g. a custom relay).
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SandboxConfig {
    pub enabled: bool,
    pub backend: SandboxBackend,
    /// Default selection for new worktrees; `auto` means use `backend_chain`.
    pub default_backend: SandboxBackend,
    /// Name of the `[env.<name>]` execution environment to use by default when a
    /// worktree/workspace/repo hasn't selected one. Empty ⇒ the implicit
    /// `"default"` env (this `[sandbox]` block + `[sandbox.remote]`, today's
    /// behavior). See [`Config::resolve_env`].
    pub default_env: String,
    /// Name of the `[env.<name>]` env to default to for a worktree on the repo's
    /// PRIMARY branch (origin/HEAD, e.g. `main`/`master`), when it hasn't selected
    /// one explicitly. Empty ⇒ the branch is never consulted and `default_env`
    /// applies to every branch (today's behavior). Set both (e.g. `main_env =
    /// "host"`, `default_env = "machine0"`) to run the main checkout locally and
    /// feature branches on a remote provider. See [`Config::resolve_env`].
    pub main_env: String,
    pub backend_chain: Vec<String>, // auto detection order; "host" = host fallback
    /// Whether repo-authored devcontainer files are considered.
    pub devcontainer: DevcontainerMode,
    pub image: String, // "" => host-toolchain mode
    /// Hardening preset for the worktree's interactive container (shell panes).
    pub profile: SandboxProfile,
    pub network: Network,
    pub file_access: FileAccess,
    pub ports: Vec<String>, // e.g. ["8080:8080"]
    pub gpu: Option<String>,
    pub limits: SandboxLimits,
    /// Named OCI volumes (`name = destination`). Names use the sandbox
    /// admission grammar: ASCII alphanumeric first byte, minimum two bytes,
    /// then only ASCII alphanumeric/`_`/`-`/`.`; path-like keys are refused.
    pub volumes: std::collections::HashMap<String, String>,
    pub compose: Option<String>,
    /// Programmatic Dockerfile build (set by the devcontainer overlay from a
    /// `build` block; never from TOML). When present, the sandbox builds the
    /// image to `image` before create instead of pulling. See [`crate::sandbox_build`].
    #[serde(skip)]
    pub build: Option<crate::sandbox_build::SandboxBuild>,
    /// devcontainer volume name -> owning devcontainer id; set by the overlay, never from TOML.
    #[serde(skip)]
    pub volume_owners: std::collections::BTreeMap<String, String>,
    pub env_passthrough: Vec<String>,
    /// Add common language build caches to `worktree_plus_caches` sandboxes.
    pub auto_caches: bool,
    /// Whether a compiler cache wrapper may run inside the sandbox. This is
    /// independent of `[disk].sccache`, which only supplies host-side inputs.
    pub compiler_cache: SandboxCompilerCache,
    pub mounts: Vec<String>, // extra binds ("host:dest[:ro|rw|cache]" or "host"); suffix allowed
    pub init_script: String, // runs inside before the agent/shell
    /// Host-side setup commands run (off-loop, via `sh -lc` in the worktree)
    /// once when a worktree is created, before its first pane spawns — for
    /// heavyweight prep that benefits from the host's writable store/daemon and
    /// network (e.g. `mise install`). Repository `.envrc` evaluation is not part
    /// of this lifecycle path.
    pub prepare: Vec<String>,
    /// Deprecated compatibility policy for the removed host-side `direnv` warm.
    /// Every value is inert; see [`WarmDirenv`].
    pub warm_direnv: WarmDirenv,
    pub devenv: bool, // wrap inner cmd with `devenv shell --`
    /// Inject the repo's Nix flake `devShell` toolchain (its `PATH` + safe
    /// exported vars) into worktree panes from an already-existing cache. Off
    /// by default; opt in in user config or approve a repo's request with
    /// `thegn repo trust . --approve <id>`. A cold cache is a no-op; this
    /// setting never evaluates a repository on the host. See [`crate::devenv`].
    pub inject_devshell: bool,
    /// Which flake devShell attribute a sandbox/sprite enters, e.g. `"sandbox"`
    /// for a lean build-only shell (`.#devShells.sandbox`). Empty ⇒ `default`.
    /// Exported as `THEGN_DEVSHELL` into the sandbox, which the repo `.envrc`
    /// reads to `use flake ".#$THEGN_DEVSHELL"` — a smaller closure than full
    /// host dev (the host, with it unset, uses devenv instead).
    pub devshell: String,
    /// Bind-mount the host Nix daemon socket into the sandbox for full in-sandbox
    /// `nix develop`/`build`/`fmt`. `None` lets local interactive terminal panes
    /// auto-enable it on NixOS; `Some(true)` enables it and `Some(false)` disables
    /// it. Other sandbox launch paths treat `None` as off.
    pub nix_daemon: Option<bool>,
    /// Shell to use inside the sandbox. `""` = resolve from the host's `$SHELL`
    /// at pane-spawn time; else an absolute path or name (e.g. `"zsh"`).
    pub shell: String,
    pub on_missing: OnMissing,
    /// When a *selected* non-local env can't be brought up: `halt` (default,
    /// blocks+warns), `ask` (prompt: retry/run-on-host), `auto` (legacy
    /// compatibility; sandbox resolution still halts rather than silently
    /// becoming a host shell). Legacy bool: `true`⇒`auto`, `false`⇒`halt`.
    /// Per-env overridable.
    #[serde(deserialize_with = "de_failover")]
    pub failover: FailoverMode,
    /// What to do when a launch would degrade because a container runtime is
    /// installed but **not running** (stopped `dockerd`, no `podman machine`,
    /// colima down) — see [`OnDormant`]. Default `ask`: a runtime that is one
    /// command from working should be a question, not a silent host shell.
    #[serde(default)]
    pub on_dormant: OnDormant,
    /// Drive the OCI runtime against a **remote daemon** instead of SSH-wrapping
    /// the whole backend argv: a podman connection URL/name or a docker host
    /// (e.g. `ssh://user@host`). Empty ⇒ local daemon (the default). Injected as
    /// `podman --url`/`--connection` or `docker -H` before every container
    /// subcommand. An alternative reach to `[env.<name>] placement = "ssh"`,
    /// useful when the daemon (not just the shell) lives on another box.
    pub oci_host: String,
    /// OCI runtime for worktree containers (`--runtime`): `"runsc"` (gVisor) / `"krun"`
    /// (libkrun microVM); empty ⇒ default. Only podman, podman-rootful and docker
    /// accept the flag; other backends ignore it and warn. See config.toml.example.
    pub oci_runtime: String,
    /// Minimum honest isolation class a launch may enter. Omitted means
    /// `shared-kernel` for enabled launches except deliberate host choices
    /// (`enabled = false`, `backend = "none"`, or run-on-host); explicit values
    /// always win. A set floor demands the *resolved* launch
    /// meet or exceed it (compared over the honest class, after any runtime
    /// degrade). A repo overlay may only RAISE it. See [`crate::sandbox_floor`].
    pub isolation_floor: Option<IsolationFloor>,
    /// What happens when the effective isolation floor cannot be met: `fail`
    /// (default — refuse before any host spawn) or `degrade` (warn and launch
    /// with a degraded flag). A repo overlay may only HARDEN it
    /// (`degrade` → `fail`). `degrade` applies only to an explicitly configured
    /// `isolation_floor`; the default floor always refuses.
    pub on_floor_miss: OnFloorMiss,
    pub remote: RemoteConfig,
    /// Advisory hostname allow-list (empty = allow all). Not enforced by any
    /// local backend; only the Sprites and Vercel providers lower it to their
    /// own policy API. Block-list is checked first when both lists are non-empty.
    pub network_allow: Vec<String>,
    /// Advisory hostname block-list; takes priority over network_allow when a
    /// hostname matches both. `"*"` lowers the sandbox to `network = "none"`.
    pub network_block: Vec<String>,
    /// Subscribe the podman `network` event stream (container network
    /// attach/detach) into the sandbox audit table. Podman backends only; not a
    /// DNS-query or connection log. `config validate` warns when no selectable
    /// backend delivers the stream.
    pub network_audit: bool,
    /// `[sandbox.vpn]` — attach the worktree to its own overlay/tunnel.
    pub vpn: VpnConfig,
    /// `[sandbox.home]` — the generic, declarative *personal* environment layer
    /// reproduced in every sandbox/remote (CLI tools, dotfiles, bring-your-own
    /// setup) so a sandbox feels like local. See [`HomeConfig`].
    pub home: HomeConfig,
    /// `[sandbox.git]` — what a sandboxed pane may write in the git common
    /// dir (refs, objects, hooks) and how commits come back. Policy types and
    /// the pure mount planner live in [`crate::config_sandbox::git_policy`].
    pub git: SandboxGitConfig,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        SandboxConfig {
            enabled: true,
            on_dormant: OnDormant::default(),
            backend: SandboxBackend::Auto,
            default_backend: SandboxBackend::Auto,
            default_env: String::new(),
            main_env: String::new(),
            backend_chain: crate::config_defaults::default_backend_chain(),
            devcontainer: DevcontainerMode::Auto,
            image: String::new(),
            profile: SandboxProfile::Hardened,
            network: Network::Nat,
            file_access: FileAccess::default(),
            ports: Vec::new(),
            gpu: None,
            limits: SandboxLimits::default(),
            volumes: std::collections::HashMap::new(),
            compose: None,
            build: None,
            volume_owners: std::collections::BTreeMap::new(),
            env_passthrough: [
                "SSH_AUTH_SOCK",
                // Withheld unless `[sandbox.git]` mode = "full" with
                // credential = "repo-token" | "user-token" (see
                // `SandboxGitConfig::admits_git_token`).
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "ANTHROPIC_API_KEY",
                "TERM",
                "COLORTERM",
                "GPG_AGENT_INFO",
                "GNUPGHOME",
                "GPG_TTY",
                // Profile git identity into the sandbox (H): the profile reroot
                // points these at the profile config dirs, path-preservingly
                // mounted via `profile::sandbox_cred_mounts`. Unset on the
                // default profile ⇒ no-op there.
                "GIT_CONFIG_GLOBAL",
                "GH_CONFIG_DIR",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            auto_caches: true,
            compiler_cache: SandboxCompilerCache::Off,
            // THE-66 tightening: `/run/user` is NO LONGER mounted by default.
            // It carries the user session bus (⇒ Secret Service ⇒ the OS keyring)
            // and the ssh-agent socket, so mounting it made the keyring and the
            // agent reachable from inside every sandboxed pane — contradicting
            // the sandbox's promise. Re-add `mounts = ["/run/user", …]`
            // explicitly if a pane genuinely needs the session bus / agent /
            // wayland / audio sockets. `thegn doctor` flags it when you do.
            // THE-807/SD-1: no default GPG grant; add `"~/.gnupg:rw"` yourself if a pane must sign.
            mounts: vec!["~/.gitconfig:ro".into()],
            init_script: String::new(),
            prepare: Vec::new(),
            warm_direnv: WarmDirenv::Off,
            devenv: false,
            inject_devshell: false,
            devshell: String::new(),
            nix_daemon: None,
            shell: String::new(),
            on_missing: OnMissing::Warn,
            failover: FailoverMode::Halt,
            oci_host: String::new(),
            oci_runtime: String::new(),
            isolation_floor: None,
            on_floor_miss: OnFloorMiss::Fail,
            remote: RemoteConfig::default(),
            network_allow: Vec::new(),
            network_block: Vec::new(),
            network_audit: false,
            vpn: VpnConfig::default(),
            home: HomeConfig::default(),
            git: SandboxGitConfig::default(),
        }
    }
}

impl SandboxConfig {
    /// Resolve admitted `env_passthrough` names into present `(KEY, VALUE)`
    /// pairs. Shared by sandbox and provider/remote native-exec placements.
    pub fn passthrough_env(&self) -> Vec<(String, String)> {
        self.passthrough_env_for(&crate::profile::CredentialFirewall::active())
    }

    /// Resolve admitted `env_passthrough` names into present host values.
    pub fn passthrough_env_for(
        &self,
        firewall: &crate::profile::CredentialFirewall,
    ) -> Vec<(String, String)> {
        self.env_passthrough
            .iter()
            .filter(|key| firewall.admits(key))
            .filter(|key| self.git.admits_env(key))
            .filter_map(|k| std::env::var(k).ok().map(|v| (k.clone(), v)))
            .collect()
    }

    /// Like [`passthrough_env`](Self::passthrough_env) but for a **remote**
    /// placement (provider sprite / ssh exec into a different host): drops
    /// host-local socket/path vars and provider credential-home paths that
    /// would dangle remotely. Those need a remote-side account/home setup, not
    /// raw passthrough.
    pub fn passthrough_env_remote(&self) -> Vec<(String, String)> {
        const HOST_LOCAL: &[&str] = &["SSH_AUTH_SOCK", "GPG_AGENT_INFO", "GNUPGHOME", "GPG_TTY"];
        let mut env: Vec<(String, String)> = self
            .passthrough_env()
            .into_iter()
            .filter(|(k, _)| {
                !HOST_LOCAL.contains(&k.as_str())
                    && !crate::account::providers()
                        .iter()
                        .any(|provider| provider.home_env == k.as_str())
            })
            // Normalize an exotic host TERM (xterm-ghostty/kitty/alacritty) to a
            // type the remote's terminfo DB actually has — otherwise `clear`/`tput`/
            // curses fail "unknown terminal type" in a fresh sandbox.
            .map(|(k, v)| {
                if k == "TERM" {
                    (k, remote_safe_term(&v))
                } else {
                    (k, v)
                }
            })
            .collect();
        // Tell the sandbox which flake devShell to enter (`[sandbox] devshell`).
        // The repo `.envrc` reads `THEGN_DEVSHELL` (`use flake ".#$THEGN_DEVSHELL"`),
        // so a fresh sprite enters the lean build shell instead of the full dev
        // closure. Unset on the host → devenv (the host default), unchanged here.
        let attr = self.devshell.trim();
        if !attr.is_empty() {
            env.push(("THEGN_DEVSHELL".to_string(), attr.to_string()));
        }
        env
    }
}

/// Map a host `TERM` to a value a fresh remote/sandbox terminfo DB is sure to
/// have. Exotic terminal types (`xterm-ghostty`, `xterm-kitty`, `alacritty`, …)
/// aren't usually installed remotely, so `clear`/`tput`/ncurses error with
/// "unknown terminal type". They're all `xterm-256color`-compatible, so downgrade
/// to that; pass universally-shipped types through unchanged.
pub fn remote_safe_term(term: &str) -> String {
    const KNOWN: &[&str] = &[
        "xterm",
        "xterm-256color",
        "xterm-color",
        "screen",
        "screen-256color",
        "tmux",
        "tmux-256color",
        "vt100",
        "vt220",
        "linux",
        "ansi",
        "dumb",
    ];
    let t = term.trim();
    if t.is_empty() || KNOWN.contains(&t) {
        if t.is_empty() {
            "xterm-256color".to_string()
        } else {
            t.to_string()
        }
    } else {
        "xterm-256color".to_string()
    }
}

/// `[sandbox.home]` — the **personal environment layer**: a generic, declarative
/// description of *your* setup (independent of any repo) that thegn reproduces
/// in every sandbox/remote so it works like local. NOT Nix-coupled — tools
/// install Nix-first (consistent names) with a native package-manager fallback;
/// anything bespoke (e.g. an agent CLI, internal tooling) goes in `setup`/
/// `setup_script`. Applied by the env provisioner (see `crate::envplan`).
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct HomeConfig {
    /// CLI tools to install in every sandbox (e.g. `["fd", "fzf", "atuin"]`).
    /// Installed `nix profile install nixpkgs#<tool>` when Nix is present, else
    /// via the sandbox's native package manager (apt/apk/dnf, best-effort).
    pub tools: Vec<String>,
    /// Host dotfile basenames (relative to your `$HOME`) to upload into the
    /// sandbox home, e.g. `[".zshrc", ".gitconfig"]`. Missing files are skipped.
    pub dotfiles: Vec<String>,
    /// Optional dotfiles repo URL to clone in the sandbox and bootstrap (runs its
    /// `install.sh`/`bootstrap.sh`/`setup.sh` if present). Empty = disabled.
    pub dotfiles_repo: String,
    /// Inline bring-your-own setup commands run (in order) in every sandbox after
    /// the tools/dotfiles — e.g. install an agent CLI or internal tooling.
    pub setup: Vec<String>,
    /// Alternatively, a setup script (a host path uploaded + run, or an absolute
    /// in-sandbox path) executed after `setup`. Empty = disabled.
    pub setup_script: String,
    /// Coding-agent CLIs to make work out-of-the-box inside the sandbox (e.g.
    /// `["claude", "codex"]`). Known agents get installed; every listed agent's
    /// host config/credential dirs are uploaded so it's logged-in in the sandbox.
    /// Carries credentials into the remote — list only agents you trust there.
    pub agents: Vec<String>,
    /// Host services to expose INSIDE the sandbox via a reverse tunnel, so an
    /// in-sandbox process/agent reaching `127.0.0.1:<port>` hits the host's
    /// service (a host `localhost` DB/API, or a host-bound MCP server). Each entry
    /// is a [`crate::revtunnel::parse_reverse_forward`] spec: `"5432"` (same port
    /// both sides), `"8080:5432"` (host loopback port), or `"8080:db.lan:5432"`.
    pub reverse_forwards: Vec<String>,
    /// How hard to reproduce your host shell here. See [`ShellStrategy`]. Default
    /// `portable`: install tools + portable dotfiles, but SKIP (with a warning) a
    /// dotfile that hard-codes paths absent in the sandbox (e.g. a home-manager rc
    /// full of `/nix/store/…`) rather than uploading it broken.
    pub strategy: ShellStrategy,
    /// When `true` (the default), under `portable`/`tool-parity` a host dotfile
    /// that references absent store paths is skipped + warned instead of uploaded.
    /// Set `false` to force-upload every declared dotfile verbatim (you accept the
    /// breakage; a warning is still logged). `host-parity` ignores this (it makes
    /// the paths exist).
    pub portable_dotfiles_only: bool,
    /// `host-parity` only: the user's home-manager flake ref + attr (e.g.
    /// `"github:me/dotfiles#me@host"`) for the in-sandbox `home-manager switch`
    /// fallback when no binary cache is available. Empty = disabled. (Experimental;
    /// the cache-first closure copy reuses `[env.<name>.provider] binary_cache_*`.)
    pub nix_home_flake: String,
    /// Opt-in (default `false`): carry the host's atuin shell-history credentials
    /// and config into every sandbox so its history joins your atuin sync across the
    /// host and sprites, via atuin's own auto-sync. Uploads the dereferenced
    /// `~/.config/atuin/config.toml` plus the `key`/`session` auth files under
    /// `~/.local/share/atuin`, but not the history databases (the sync server
    /// reconciles those). A no-op when atuin is not installed or the host has no
    /// atuin config. Carries credentials into the remote, so enable only where
    /// you trust it.
    pub atuin: bool,
}

impl Default for HomeConfig {
    fn default() -> Self {
        HomeConfig {
            tools: Vec::new(),
            dotfiles: Vec::new(),
            dotfiles_repo: String::new(),
            setup: Vec::new(),
            setup_script: String::new(),
            agents: Vec::new(),
            reverse_forwards: Vec::new(),
            strategy: ShellStrategy::default(),
            // Safe default: drop a non-portable rc rather than ship a broken shell.
            portable_dotfiles_only: true,
            nix_home_flake: String::new(),
            atuin: false,
        }
    }
}

impl HomeConfig {
    /// Any personal-layer work declared at all? (`strategy`/`portable_dotfiles_only`
    /// alone don't count — they only shape how the declared work is applied.)
    pub fn is_enabled(&self) -> bool {
        !self.tools.is_empty()
            || !self.dotfiles.is_empty()
            || !self.dotfiles_repo.trim().is_empty()
            || !self.setup.is_empty()
            || !self.setup_script.trim().is_empty()
            || !self.agents.is_empty()
            || !self.reverse_forwards.is_empty()
            || self.atuin
    }
}

/// Per-env overlay of [`HomeConfig`] — `[env.<name>.sandbox.home]`. Only the keys
/// present override the global `[sandbox.home]`; absent keys inherit it. Lets a
/// big ssh box run `strategy = "host-parity"` while an ephemeral sprite runs
/// `strategy = "clean"`, all from one global base. Field-merged in
/// `SandboxOverlay::apply`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct HomeOverlay {
    pub tools: Option<Vec<String>>,
    pub dotfiles: Option<Vec<String>>,
    pub dotfiles_repo: Option<String>,
    pub setup: Option<Vec<String>>,
    pub setup_script: Option<String>,
    pub agents: Option<Vec<String>>,
    pub reverse_forwards: Option<Vec<String>>,
    pub strategy: Option<ShellStrategy>,
    pub portable_dotfiles_only: Option<bool>,
    pub nix_home_flake: Option<String>,
    pub atuin: Option<bool>,
}

impl HomeOverlay {
    /// No keys present? (so `SandboxOverlay::is_empty` stays accurate.)
    pub fn is_empty(&self) -> bool {
        self.tools.is_none()
            && self.dotfiles.is_none()
            && self.dotfiles_repo.is_none()
            && self.setup.is_none()
            && self.setup_script.is_none()
            && self.agents.is_none()
            && self.reverse_forwards.is_none()
            && self.strategy.is_none()
            && self.portable_dotfiles_only.is_none()
            && self.nix_home_flake.is_none()
            && self.atuin.is_none()
    }
    /// Field-merge present keys into a resolved [`HomeConfig`].
    pub fn apply(&self, base: &mut HomeConfig) {
        if let Some(v) = &self.tools {
            base.tools = v.clone();
        }
        if let Some(v) = &self.dotfiles {
            base.dotfiles = v.clone();
        }
        if let Some(v) = &self.dotfiles_repo {
            base.dotfiles_repo = v.clone();
        }
        if let Some(v) = &self.setup {
            base.setup = v.clone();
        }
        if let Some(v) = &self.setup_script {
            base.setup_script = v.clone();
        }
        if let Some(v) = &self.agents {
            base.agents = v.clone();
        }
        if let Some(v) = &self.reverse_forwards {
            base.reverse_forwards = v.clone();
        }
        if let Some(v) = self.strategy {
            base.strategy = v;
        }
        if let Some(v) = self.portable_dotfiles_only {
            base.portable_dotfiles_only = v;
        }
        if let Some(v) = &self.nix_home_flake {
            base.nix_home_flake = v.clone();
        }
        if let Some(v) = self.atuin {
            base.atuin = v;
        }
    }
}

/// Partial overlay deserialized from a repo-root `.thegn.{toml,yaml,yml,json}`
/// — only the keys present override the global `[sandbox]`. Also reused for the
/// `THEGN_SANDBOX_*` env layer.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SandboxOverlay {
    pub enabled: Option<bool>,
    pub backend: Option<SandboxBackend>,
    pub default_backend: Option<SandboxBackend>,
    pub default_env: Option<String>,
    pub main_env: Option<String>,
    pub backend_chain: Option<Vec<String>>,
    pub devcontainer: Option<DevcontainerMode>,
    pub image: Option<String>,
    pub profile: Option<SandboxProfile>,
    pub on_dormant: Option<OnDormant>,
    pub network: Option<Network>,
    pub file_access: Option<FileAccess>,
    pub ports: Option<Vec<String>>,
    pub gpu: Option<String>,
    pub limits: Option<SandboxLimits>,
    pub volumes: Option<std::collections::HashMap<String, String>>,
    pub compose: Option<String>,
    pub env_passthrough: Option<Vec<String>>,
    pub auto_caches: Option<bool>,
    pub compiler_cache: Option<SandboxCompilerCache>,
    pub mounts: Option<Vec<String>>,
    pub init_script: Option<String>,
    pub prepare: Option<Vec<String>>,
    pub warm_direnv: Option<WarmDirenv>,
    pub devenv: Option<bool>,
    pub inject_devshell: Option<bool>,
    /// Per-env override of `[sandbox] devshell` (the flake devShell attr a
    /// sandbox/sprite enters, e.g. `"sprite-full"`), via `THEGN_DEVSHELL`.
    pub devshell: Option<String>,
    pub nix_daemon: Option<bool>,
    pub shell: Option<String>,
    pub on_missing: Option<OnMissing>,
    /// Repo overlays may only RAISE the floor; env/profile overlays are trusted
    /// and apply unclamped. See [`crate::config_resolve::classify_repo_overlay`].
    pub isolation_floor: Option<IsolationFloor>,
    /// Repo overlays may only HARDEN this (`degrade` → `fail`).
    pub on_floor_miss: Option<OnFloorMiss>,
    pub remote: Option<RemoteOverlay>,
    pub network_allow: Option<Vec<String>>,
    pub network_block: Option<Vec<String>>,
    pub network_audit: Option<bool>,
    /// Whole-table replace (matching `remote`/`limits`): a `[sandbox.vpn]` in an
    /// overlay replaces the global VPN config wholesale rather than field-merging.
    pub vpn: Option<VpnConfig>,
    /// Per-env personal layer (`[env.<name>.sandbox.home]`). Field-merged into the
    /// global `[sandbox.home]` (present keys win, absent inherit). See [`HomeOverlay`].
    pub home: Option<HomeOverlay>,
    /// Per-env/profile `[env.<name>.sandbox.git]`: field-merged into the global
    /// `[sandbox.git]` (present keys win). Forbidden from a repo overlay.
    pub git: Option<SandboxGitOverlay>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RemoteOverlay {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub transport: Option<RemoteTransport>,
    pub mode: Option<RemoteMode>,
    pub remote_dir: Option<String>,
    pub forward_agent: Option<bool>,
}

impl RemoteOverlay {
    pub(crate) fn apply(self, base: &mut RemoteConfig) {
        if let Some(v) = self.host {
            base.host = v;
        }
        if let Some(v) = self.port {
            base.port = v;
        }
        if let Some(v) = self.transport {
            base.transport = v;
        }
        if let Some(v) = self.mode {
            base.mode = v;
        }
        if let Some(v) = self.remote_dir {
            base.remote_dir = v;
        }
        if let Some(v) = self.forward_agent {
            base.forward_agent = v;
        }
    }
}

/// `[drawer]` — the bottom file-manager drawer (hidden by default, toggled with
/// Ctrl+Alt+f). Runs yazi by default, with its config kept separate from the
/// system under a private `config_home`.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DrawerConfig {
    /// File-manager provider (the seam `kind`): `yazi` (default), `custom`
    /// (runs `command` with no integrations), or the reserved `lf` / `broot`.
    /// Unset (`None`) means "infer": a non-empty `command` ⇒ `custom`, else the
    /// pinned yazi — so existing configs keep today's behavior. An explicit
    /// `kind = "yazi"` beside a `command` is ambiguous (the command wins;
    /// `thegn doctor` says so). See `thegn_core::file_manager::effective_kind`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<DrawerKind>,
    /// File manager to run. Empty ⇒ the pinned yazi (`THEGN_YAZI_BIN`).
    pub command: String,
    /// `YAZI_CONFIG_HOME` for the drawer's yazi. Empty (default) ⇒ a private
    /// `<thegn-dir>/yazi`, fully separate from the user's `~/.config/yazi` and
    /// seeded with thegn's bundled config. "system" (or "none") ⇒ use the
    /// user's own yazi config (no isolation, no seeding). Any other value is used
    /// verbatim (tilde-expanded).
    pub config_home: String,
    /// Drawer height as a percentage ("35%") or a row count.
    pub height: String,
    /// Drawer width: "full" (span the terminal) or "center" (narrower, centered).
    pub width: String,
    /// Whether the bundled/private yazi config allows image preview backends.
    pub image_previews: bool,
    /// Whether the drawer shows git status as a linemode (item 606). When true,
    /// the bundled `git.yazi` plugin is seeded and registered as a fetcher in the
    /// private config; false removes the managed block. No effect on a "system"
    /// `config_home` (thegn never edits the user's own yazi config).
    pub git_status: bool,
    /// Whether drawer yazi launches should be wrapped in a user systemd scope.
    pub contain: bool,
    /// `MemoryMax` for the drawer scope. Empty = omit this property.
    pub memory_max: String,
    /// `MemorySwapMax` for the drawer scope. Empty = omit this property.
    pub memory_swap_max: String,
    /// `CPUQuota` for the drawer scope. Empty = omit this property.
    pub cpu_quota: String,
    /// Maximum hidden drawers to keep alive in native hosts. Zero disables pooling.
    pub pool_limit: usize,
    /// Whether the active worktree's yazi drawer is prewarmed (spawned hidden in
    /// the pool) before the user opens it, so even the first open is instant. On
    /// by default; set false to never spawn an unopened yazi.
    pub prewarm: bool,
}

impl Default for DrawerConfig {
    fn default() -> Self {
        DrawerConfig {
            kind: None,
            command: String::new(),
            config_home: String::new(),
            height: "35%".into(),
            width: "full".into(),
            image_previews: false,
            git_status: true,
            contain: true,
            memory_max: "2G".into(),
            memory_swap_max: "512M".into(),
            cpu_quota: "200%".into(),
            pool_limit: 1,
            prewarm: true,
        }
    }
}

/// `[strip]` — the top pinned-program strip (a horizontal band above the center
/// rendering live `location = "strip"` pins side by side). Hidden when empty;
/// toggled with Ctrl+Alt+t and resized at runtime.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct StripConfig {
    /// Fraction of the center band the strip occupies (0.05–0.9, default 0.2).
    pub ratio: f32,
    /// Whether the strip is shown when it has at least one pin (default true).
    pub visible: bool,
}

impl Default for StripConfig {
    fn default() -> Self {
        StripConfig {
            ratio: 0.2,
            visible: true,
        }
    }
}

impl StripConfig {
    /// The configured ratio clamped to a sane band so the center always survives.
    /// A non-finite ratio (TOML accepts `nan`/`inf`) falls back to the default,
    /// because `f32::clamp` passes NaN through unchanged.
    pub fn clamped_ratio(&self) -> f32 {
        if !self.ratio.is_finite() {
            return Self::default().ratio;
        }
        self.ratio.clamp(0.05, 0.9)
    }
}

config_enum! {
    /// `[search] structural` — the AST-pattern (structural) search & rewrite
    /// tier for the workspace Search & Replace surface (THE-5). `ast-grep`
    /// shells out to the vendor CLI argv-only (JSON output; rewrites apply only
    /// through thegn's guarded write path, never by ast-grep); `none` disables
    /// the tier so only literal/regex search runs. Others reserved.
    pub enum StructuralKind: "search structural" {
        AstGrep = "ast-grep" | "ast_grep" | "sg",
        None = "none",
        // Reserved: accepted by config so a future build can implement them
        // without a config-format change; rejected by `config validate
        // --strict` today.
        Comby = "comby" reserved,
        Gritql = "gritql" | "grit" reserved,
    } default = AstGrep;
}

/// `[search]` — incremental pane-history search **and** the workspace-wide
/// Search & Replace surface (THE-5). `max_results` bounds both the pane-history
/// fuzzy list and the streamed workspace results; `respect_gitignore` /
/// `include_hidden` are the workspace walker's default file-selection policy
/// (the surface can override per-search); `structural` selects the AST tier.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SearchConfig {
    /// Maximum number of results returned per search — the pane-history fuzzy
    /// list (capped at the visible rows) and the workspace search stream (with
    /// an explicit truncation indicator past this).
    pub max_results: usize,
    /// Whether the workspace search walker honors `.gitignore` (and `.git/` is
    /// always excluded regardless). Default `true`.
    pub respect_gitignore: bool,
    /// Whether the workspace search walker descends hidden files/dirs (dotfiles).
    /// Default `false`.
    pub include_hidden: bool,
    /// The structural (AST) search & rewrite tier. `ast-grep` by default (inert
    /// when the binary is absent — the textual tiers keep working); `none`
    /// disables it.
    pub structural: StructuralKind,
}

impl Default for SearchConfig {
    fn default() -> Self {
        SearchConfig {
            max_results: 1_000,
            respect_gitignore: true,
            include_hidden: false,
            structural: StructuralKind::AstGrep,
        }
    }
}

/// `[semantic]` — the worktree-wide tree-sitter entity index that backs the
/// repo map (`thegn map`, the `semantic.map` MCP tool) and the LSP-less
/// symbol-search fallback. The index is derived state (a fresh DB rebuilds it),
/// crawled off the event loop and kept fresh incrementally; free when disabled.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SemanticConfig {
    /// Master switch for the worktree-wide entity index. When `false`, only the
    /// existing diff-scoped graph is maintained; `thegn map` still works but
    /// builds a capped index inline on demand.
    pub worktree_index: bool,
    /// Cap on the number of git-listed files the crawl parses per worktree. An
    /// oversized worktree yields an honestly *partial* index (every reader says
    /// so) rather than unbounded work. Minimum 1.
    pub index_max_files: usize,
    /// Default line budget for the rendered repo map (overridden per-call by
    /// `thegn map --budget` / the MCP `budget` argument). Minimum 1.
    pub map_budget_lines: usize,
}

impl Default for SemanticConfig {
    fn default() -> Self {
        SemanticConfig {
            worktree_index: true,
            index_max_files: 5_000,
            map_budget_lines: 200,
        }
    }
}

impl SemanticConfig {
    /// The file cap, floored at 1 (a 0 in config would index nothing, which is
    /// never what a user means — treat it as "at least one").
    pub fn file_cap(&self) -> usize {
        self.index_max_files.max(1)
    }

    /// The default map budget, floored at 1.
    pub fn budget(&self) -> usize {
        self.map_budget_lines.max(1)
    }
}

/// `[lsp]` — language-server integration (symbols, navigation, hover,
/// diagnostics). Servers start lazily on first use and stay warm per worktree.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct LspConfig {
    /// Master switch. When `false`, no servers start and LSP features fall back
    /// to the tree-sitter / regex providers.
    pub enabled: bool,
    /// Show hover/signature previews (the floating popup).
    pub hover: bool,
    /// Language-server **registry** (`[[lsp.servers]]`). Each entry declares a
    /// language `lang` key, the file `extensions` it serves, the `language_id`
    /// sent in `didOpen`, and the server `command`/`args`. The six built-ins
    /// (rust, typescript, tsx, javascript, python, go) are pre-registered; an
    /// entry with a built-in key overrides it field-wise (a built-in default
    /// command is used only when found on `PATH`, an override command is used as
    /// given, `command = ""` disables). A non-built-in key registers an arbitrary
    /// server and MUST declare `extensions`. See [`crate::lsp_registry`].
    pub servers: Vec<LspServerConfig>,
    /// Refuse to start a language server that cannot join the shared thegn
    /// resource slice (the `[sandbox.limits]` aggregate cap): with `true`, a
    /// server whose systemd scope cannot be created is not started and the
    /// request fails naming this key. `false` (default) starts it outside the
    /// slice with one warning per run. A host without cgroup delegation uses
    /// the `nice` fallback, which counts as joined.
    pub require_containment: bool,
}

impl Default for LspConfig {
    fn default() -> Self {
        LspConfig {
            enabled: true,
            hover: true,
            servers: Vec::new(),
            require_containment: false,
        }
    }
}

/// One `[[lsp.servers]]` registry entry. A built-in key (`rust`, `typescript`,
/// `tsx`, `javascript`, `python`, `go`) overrides that built-in field-wise; any
/// other key registers an arbitrary server and must declare `extensions`.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema, Default)]
#[serde(default)]
pub struct LspServerConfig {
    /// Language key. A built-in key overrides that built-in; any other string
    /// registers a new server (then `extensions` is required).
    pub lang: String,
    /// Server executable (looked up on `PATH` if it has no `/`). `""` disables.
    pub command: String,
    /// Arguments passed to the server (e.g. `["--stdio"]`).
    pub args: Vec<String>,
    /// File extensions this entry serves (without the dot, e.g. `["zig",
    /// "zon"]`). Required for a non-built-in key; for a built-in key it replaces
    /// the built-in's default extension set. Empty ⇒ inherit the built-in set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
    /// The `languageId` sent in `textDocument/didOpen`. Absent ⇒ the `lang` key
    /// for a new server, or the built-in's languageId for a built-in key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_id: Option<String>,
}

/// `[palette]` — Search Everywhere palette behavior and result caps.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct PaletteConfig {
    /// Maximum content search matches across all files (streamed, capped at this).
    pub content_max_results: usize,
    /// Maximum file-path results returned after fuzzy ranking.
    pub file_max_results: usize,
    /// Maximum symbol matches returned.
    pub symbol_max_results: usize,
    /// Include dotfiles in content search (`/` mode). Gitignored paths and
    /// `.git` are skipped either way.
    pub content_search_hidden: bool,
    /// Enable the opt-in Atuin history source in Search Everywhere.
    pub atuin_history: bool,
}

impl Default for PaletteConfig {
    fn default() -> Self {
        PaletteConfig {
            content_max_results: 500,
            file_max_results: 200,
            symbol_max_results: 100,
            content_search_hidden: false,
            atuin_history: false,
        }
    }
}

config_enum! {
    /// `[panel] plain_terminal` controls a local UI default, so it is a file-only
    /// setting; per-cwd explicit toggles remain runtime state.
    pub enum PlainTerminalPanel: "panel plain_terminal" {
        Hidden = "hidden",
        Collapsed = "collapsed",
        Shown = "shown",
    } default = Hidden;
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct PanelConfig {
    /// Default right-panel visibility when the active terminal is outside git.
    pub plain_terminal: PlainTerminalPanel,
    /// Section display order, by key (`"changes"`, `"git"`, `"files"`,
    /// `"tests"`, `"debug"`, `"sandbox"`, `"db"`, `"telemetry"`, `"keys"`).
    /// Sections omitted from the list are hidden; an empty list (the default)
    /// shows every section in its built-in order. Unknown keys are ignored.
    pub sections: Vec<String>,
    /// When Esc returns focus to the center terminal from any chrome zone,
    /// snap the right panel back to its default (Normal) width and close the
    /// bottom file drawer. `false` leaves both exactly as the user left them.
    #[serde(default = "default_true")]
    pub collapse_on_escape: bool,
    /// Resting (Normal) panel width in columns. Unset = the built-in default
    /// (44). Clamped to 30–200 at apply time; the layout still shrinks it
    /// when the screen can't afford it.
    pub width: Option<usize>,
    /// Fraction of the window the Half width claims. Unset = 0.5. Clamped to
    /// 0.3–0.9 at apply time; never below the resting width.
    pub half_ratio: Option<f32>,
    /// Show the compact "Layout keys" hint block (split, swap, resize, zoom,
    /// tab / pane moves, lock) in the blank tail of the right panel. The
    /// chords are read from the live keymap. `false` hides it.
    #[serde(default = "default_true")]
    pub layout_hints: bool,
    /// Show the focused zone's keys (pane, drawer, bars; the panel's own when
    /// it has focus) in the panel's otherwise-blank rows, read from the live
    /// keymap. `false` keeps only the panel's own NAVIGATE footer.
    #[serde(default = "default_true")]
    pub context_hints: bool,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            plain_terminal: PlainTerminalPanel::default(),
            sections: Vec::new(),
            collapse_on_escape: true,
            width: None,
            half_ratio: None,
            layout_hints: true,
            context_hints: true,
        }
    }
}

/// Default `keymap_preset` (no IDE overlay). A free function so both the field
/// default and the `skip_serializing_if` predicate agree.
fn default_preset() -> String {
    "default".into()
}

fn is_default_preset(s: &str) -> bool {
    s.is_empty() || s == "default"
}

pub use crate::config_automations::{AutomationsConfig, AutomationsOverlay};
pub use crate::config_autopilot::{AutopilotConfig, AutopilotOpenAs, AutopilotOverlay};
pub use crate::config_env_tables::{EagerScope, LifecycleConfig, PoolConfig};
pub use crate::config_host_discovery::{
    HostDiscoveryConfig, HostDiscoveryKind, TailnetDiscoveryConfig,
};
pub use crate::config_jobs::{JobsConfig, JobsOverlay, RouteMode, RunnerChoice, RunnerSource};
pub use crate::config_model_proxy::{
    BudgetBreach, BudgetConfig, BudgetLimit, ModelProviderKind, ModelProxyConfig, ProviderEntry,
    RouteBackend, RouteEntry, RoutingStrategy,
};
pub use crate::config_placement::{
    OnDormant, OnExhaustion, PackStrategy, PlacementConfig, PlacementModePref, ResourcesDecl,
};
pub use crate::config_pr_queue::{
    PrAutoEnqueue, PrMergeMethod, PrMergeMode, PrQueueConfig, PrQueueOverlay, PrQueuePrompts,
    PrQueuePromptsOverlay, PrWatchKind,
};
pub use crate::config_preview::PreviewConfig;
pub use crate::config_skills::SkillsConfig;

config_enum! {
    /// Which process kind may advance the shared state database schema.
    ///
    /// `controller` limits migrations to the interactive compositor and the
    /// long-lived pane daemon/serve process. Ordinary CLI commands (including
    /// commands resolved from a worktree-local `target/debug`) may still use a
    /// database whose schema already matches, but cannot move it forward.
    pub enum MigrationAuthority: "database migration authority" {
        Any = "any",
        Controller = "controller" | "host",
        Disabled = "disabled" | "off",
    } default = Controller;
}

/// `[database]` — ownership policy for the one shared state schema.
///
/// This is deliberately global/profile config, never a repo overlay: code in a
/// worktree must not be able to grant itself migration authority.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DatabaseConfig {
    /// Who may run automatic schema migrations. `controller` is the safe
    /// default; `any` restores the legacy "first opener migrates" behavior.
    pub migration_authority: MigrationAuthority,
    /// Optional executable pin. When non-empty, even an otherwise-authorized
    /// controller may migrate only when its canonical `current_exe` equals this
    /// canonical path. Use an absolute path (a symlink is fine).
    pub migration_executable: String,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            migration_authority: MigrationAuthority::Controller,
            migration_executable: String::new(),
        }
    }
}

config_enum! {
    /// Which host owns a client-visible surface.
    pub enum Scope: "client surface scope" {
        Server = "server",
        Client = "client",
        Both = "both",
    } default = Server;
}

config_enum! {
    /// Consent for a client-side capability. Enforcement belongs to the
    /// surface that consumes the policy.
    pub enum ClientConsent: "client consent" {
        Ask = "ask",
        Allow = "allow",
        Deny = "deny",
    } default = Ask;
}

/// `[client.scope]` — choose which host owns each client-visible surface.
/// Only `perf_monitor` accepts `both`; the other surfaces are single-host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ClientScopeConfig {
    /// Performance-monitor host (`server`, `client`, or `both`).
    pub perf_monitor: Scope,
    /// Media-control host.
    pub media: Scope,
    /// Notification host.
    pub notifications: Scope,
    /// Clipboard host.
    pub clipboard: Scope,
    /// File-open host.
    pub open: Scope,
    /// Appearance host.
    pub appearance: Scope,
    /// Voice host.
    pub voice: Scope,
    /// Presence-reporting host.
    pub presence: Scope,
}

impl Default for ClientScopeConfig {
    fn default() -> Self {
        Self {
            perf_monitor: Scope::Server,
            media: Scope::Server,
            notifications: Scope::Server,
            clipboard: Scope::Server,
            open: Scope::Server,
            appearance: Scope::Server,
            voice: Scope::Server,
            presence: Scope::Server,
        }
    }
}

/// `[client.consent]` — per-capability client consent, plus approved roots for
/// file opens. Before matching, the open implementation normalizes each path
/// and resolves symlinks. An empty root list permits no file opens.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ClientConsentConfig {
    /// Consent for client clipboard access; defaults to `ask`.
    pub clipboard: ClientConsent,
    /// Consent for notifications; this governs the `notifications` surface.
    pub notify: ClientConsent,
    /// Consent for opening files from approved roots.
    pub open: ClientConsent,
    /// Directories that may be opened. Empty means no files are permitted.
    pub open_roots: Vec<String>,
}

impl Default for ClientConsentConfig {
    fn default() -> Self {
        Self {
            clipboard: ClientConsent::Ask,
            notify: ClientConsent::Ask,
            open: ClientConsent::Ask,
            open_roots: Vec::new(),
        }
    }
}

/// `[client]` — host identity and client-side behavior policy.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ClientConfig {
    /// Optional human-readable label for this client host; empty by default.
    pub host_label: String,
    /// Report idle and locked presence to the server; enabled by default.
    pub report_presence: bool,
    /// Per-capability consent and approved file-open roots.
    pub consent: ClientConsentConfig,
    /// Host placement for each client-visible surface.
    pub scope: ClientScopeConfig,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            host_label: String::new(),
            report_presence: true,
            consent: ClientConsentConfig::default(),
            scope: ClientScopeConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Config {
    // --- scalar values (must serialize before any sub-table for TOML) ---
    pub worktrees_dir: String,
    #[serde(rename = "projects_dir", alias = "workspaces_dir")]
    pub workspaces_dir: String,
    pub base_branch: String,
    pub window_margin: usize,
    pub branch_prefix: String,
    /// Folder assigned to headlessly created worktrees when `wt new --folder`
    /// is omitted. `None` preserves the unfiled default.
    pub default_folder: Option<String>,
    /// Release channel of this instance (see [`crate::channel`]). Read only
    /// from the instance's own `config.toml`.
    pub channel: Option<crate::channel::ReleaseChannel>,
    pub picker: Picker,
    pub worktree_mode: WorktreeMode,
    pub name_scheme: NameScheme,
    pub auto_remove_worktree: bool,
    /// Ask before destructive worktree actions (deleting a worktree from
    /// disk via the sidebar). Set `false` to act immediately.
    pub confirm_delete: bool,
    pub repo_roots: Vec<String>,
    pub repo_scan_depth: usize,
    /// Active keybind profile name (`""` ⇒ none). Selects `[profiles.<name>]`;
    /// overridden by `THEGN_PROFILE` / `--profile`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub profile: String,
    /// IDE keymap preset overlaid on the built-in defaults (item 621):
    /// `"default"` (none), `"vscode"`, or `"jetbrains"`. Familiar chords mapped
    /// to existing host actions; user `[keybinds]` still override it. The
    /// `vim`/`emacs` mode overlays are separate (see `[profiles]`/`default_mode`).
    #[serde(skip_serializing_if = "is_default_preset")]
    pub keymap_preset: String,
    // --- arrays of tables (must serialize before any plain sub-table) ---
    pub agents: Vec<NamedCommand>,
    pub tools: Vec<NamedCommand>,
    /// Coding-agent subscription accounts (`[[accounts]]`) for client-side
    /// account switching. See [`crate::account`].
    pub accounts: Vec<Account>,
    pub pins: Vec<Pin>,
    pub tasks: Vec<Task>,
    pub worktree_templates: Vec<WorktreeTemplate>,
    /// Named launch configurations (`[[presets]]`) — reusable multi-command
    /// launch shapes for the launch menu, `open --preset`, and template refs.
    /// See [`crate::config_presets`].
    pub presets: Vec<Preset>,
    pub actions: Vec<CustomAction>,
    pub git_commands: Vec<GitCommand>,
    pub plugins: Vec<crate::plugin_api::PluginSpec>,
    /// Named git forges (`[[forges]]`); see [`crate::config_forge`].
    pub forges: Vec<ForgeConfig>,
    // --- sub-tables ---
    #[serde(default)]
    pub ui: UiConfig,
    /// `[worktree]` automatic idle suspension policy.
    pub worktree: WorktreeConfig,
    /// Harness-owned worktree presentation (`[sidebar]`).
    pub sidebar: SidebarConfig,
    pub git: GitConfig,
    pub editor: EditorConfig,
    pub theme: ThemeConfig,
    pub monitor: MonitorConfig,
    pub stats: StatsConfig,
    pub metrics: MetricsConfig,
    pub apps: AppsConfig,
    pub bars: BarsConfig,
    /// `[calendar]` — the month popup, its world clocks, and its event sources.
    pub calendar: CalendarConfig,
    /// `[weather]` — the reading beside the clock and in the popup. Off by
    /// default; enabling it is the consent step for any network activity.
    pub weather: WeatherConfig,
    /// `[inbox]` — the native inbox (mail, Todoist, any command). Off by
    /// default; global config only (in no overlay); polled by the daemon.
    pub inbox: InboxConfig,
    pub pr: PrConfig,
    pub issues: IssuesConfig,
    /// `[ci]` — cross-provider CI/CD inspection (AV group).
    pub ci: CiConfig,
    pub watch: WatchConfig,
    pub log: LogConfig,
    /// `[diagnostics]` — crash reports (retention, ring size) and the reserved
    /// crash-forwarding sink.
    pub diagnostics: DiagnosticsConfig,
    /// `[update]` release availability checks.
    pub update: UpdateConfig,
    /// `[database]` — shared-schema migration authority and executable pin.
    pub database: DatabaseConfig,
    /// `[client]` — client identity, consent and surface placement policy.
    pub client: ClientConfig,
    /// `[privacy]` replacement rules and outgoing lane scrub hooks.
    pub privacy: crate::config_privacy::PrivacyConfig,
    pub sandbox: SandboxConfig,
    /// `[workers]` — routing and budget policy for agent-only providers.
    pub workers: crate::config_workers::WorkersConfig,
    /// `[hooks]` lifecycle commands. Workspace and trusted repo layers add to
    /// these lists; repo entries are trust-gated before execution.
    pub hooks: HooksConfig,
    /// `[toolchain]` — the batteries-included toolchain for languages-only
    /// repos (synthesized Nix devShell; mode + per-language package overrides)
    /// plus activation policy for detected repo toolchain declarations.
    pub toolchain: crate::toolchain::ToolchainConfig,
    pub limits: LimitsConfig,
    /// `[disk]` — disk-usage visibility, cleanup, and shared build caches.
    pub disk: DiskConfig,
    /// `[loc]` — per-worktree lines-of-code counting (the LOC chip + Files footer).
    pub loc: LocConfig,
    /// `[session]` — scrollback capture + restore-time stale-state grace.
    pub session: SessionConfig,
    /// `[activity]` — how the sidebar's activity dots decide a worktree is
    /// working, has finished, or needs you.
    pub activity: ActivityConfig,
    pub drawer: DrawerConfig,
    pub notifications: NotificationsConfig,
    /// `[automations]` — trusted global event-to-catalog-action rules.
    pub automations: AutomationsConfig,
    pub strip: StripConfig,
    pub panel: PanelConfig,
    pub search: SearchConfig,
    pub palette: PaletteConfig,
    pub lsp: LspConfig,
    /// `[semantic]` — the worktree-wide entity index behind the repo map and the
    /// LSP-less symbol-search fallback. See [`SemanticConfig`].
    pub semantic: SemanticConfig,
    /// `[daemon]` — the pane daemon (center panes survive UI exit; tmux
    /// semantics). On by default; set `[daemon] enabled = false` for plain
    /// in-process PTYs.
    pub daemon: DaemonConfig,
    /// `[serve]` — remote thin-client serving + pairing policy (`thegn serve`).
    pub serve: ServeConfig,
    /// `[merge_queue]` — the local fold-actor (parallel-branch integration).
    /// On by default; the core is AI-free (agent handoff only fires on conflict).
    /// The RAW global `[merge_queue]` table.
    ///
    /// Do NOT read this on a repo-scoped path — use
    /// [`Config::repo_merge_queue`], or the `[workspace.<slug>] merge_queue`
    /// layer silently does nothing there. Reading it directly is correct only
    /// where no repo is in scope (a global enable check for command/palette
    /// registration, or an enqueue being forwarded to another host before a repo
    /// root exists).
    pub merge_queue: MergeQueueConfig,
    /// `[merge]` — per-path append-only conflict resolution strategies.
    pub merge: crate::config_merge::MergeConfig,
    /// `[pr_queue]` — watch queued pull requests on the forge, optionally fix
    /// blockers with an agent, and merge them once green. Off by default (it is
    /// the one part of the shell that makes network writes).
    pub pr_queue: PrQueueConfig,
    /// `[autopilot]` — opt-in issue pickup and issue-to-PR supervisor policy.
    /// Repo-specific values belong in the trusted `[workspace.<slug>.autopilot]`
    /// overlay; repo-root overlays cannot enable this supervisor.
    pub autopilot: AutopilotConfig,
    /// `[jobs]` — the explicitly selected build/test runner (`thegn job run`):
    /// an `[env.<name>]` whose provider is `sprites` or `vercel`.
    pub jobs: JobsConfig,
    /// `[pipeline]` — the configured declarative `[[pipeline.stages]]` chart a
    /// supervising agent reads (`thegn config get pipeline --json`) to run a
    /// multi-stage pipeline. **Structure, not judgment**: thegn validates and
    /// displays it and never advances a stage itself. Empty by default, with no
    /// stages configured.
    /// See [`crate::config_pipeline`].
    pub pipeline: Pipeline,
    /// `[skills]` — embedded and configured agent recipes seeded into native
    /// per-project harness layouts. Discovery and path access are host-owned.
    pub skills: SkillsConfig,
    /// `[replay]` — per-pane time-travel recording + scrub/search (`Alt+r`). On
    /// by default, bounded 8 MiB / 30 m per pane; free when disabled.
    pub replay: ReplayConfig,
    /// `[recording]` — daemon-side asciicast recording of a session's output
    /// (`sessions.record`). Paths + limits only; nothing records until asked.
    pub recording: RecordingConfig,
    /// `[clipboard]` — explicit-action image paste (`paste-image`; THE-24).
    /// Reads the clipboard only inside the paste action, size-gates, and drops a
    /// generated-name PNG (local dir, or streamed over the pane's ssh channel for
    /// a remote pane) whose path is pasted. See [`ClipboardConfig`].
    pub clipboard: ClipboardConfig,
    /// `[media]` — media-player control. On by default (`mpris` backend), inert
    /// where D-Bus/`playerctl` are absent. Additive — the shell never depends on it.
    pub media: MediaConfig,
    /// `[voice]` — opt-in experimental command, embedded, or HTTP dictation. No audio
    /// worker or child process exists while this is disabled.
    pub voice: VoiceConfig,
    /// `[usage]` — the AI-account usage tracker overlay (`open-usage`). Local
    /// gathering and the statusbar gauge are on by default; live fetches need
    /// separate consent. See [`UsageConfig`].
    pub usage: UsageConfig,
    /// `[model_proxy]` — the opt-in local model proxy (tier routing, failover,
    /// cost accounting). Disabled by default; nothing runs unless enabled. NOT
    /// the stale pre-alpha `[llm_proxy]`. See [`ModelProxyConfig`].
    pub model_proxy: ModelProxyConfig,
    /// `[remote]` — ssh keepalive/retry/heal tuning. See [`crate::config_remote`].
    pub remote: crate::config_remote::RemoteConfig,
    /// `[network]` — offline-detection policy. See [`crate::config_network`].
    pub network: crate::config_network::NetworkConfig,
    /// `[host_discovery]` — find remote-host candidates from a mesh VPN the
    /// local machine already belongs to (inbound direction; on-demand only, no
    /// polling). See [`crate::config_host_discovery`].
    pub host_discovery: crate::config_host_discovery::HostDiscoveryConfig,
    /// `[share]` — expose a worktree port at a public URL. Disabled by default.
    pub share: ShareConfig,
    /// `[forward]` — auto-forward sandbox-internal dev-server ports to the host's
    /// loopback for browser preview. On by default (loopback-only ⇒ safe).
    pub forward: ForwardConfig,
    /// `[preview]` — pure frontend target discovery and bounded-fetch policy.
    pub preview: PreviewConfig,
    /// `[lifecycle]` — budget-governed warm/suspend policy for managed-provider
    /// sandboxes (keep recently-used ones warm for fast resume; let idle ones
    /// suspend; provision ahead of focus). Budget-safe defaults.
    pub lifecycle: LifecycleConfig,
    /// `[placement]` — the multi-host placement engine (dedicated / packed /
    /// autoscale). Off by default; strictly additive. See
    /// [`crate::config_placement`].
    pub placement: PlacementConfig,
    /// Rebind a built-in action by id, e.g. `new-worktree = "Ctrl w"`. The flat
    /// table is the global/default layer; nested mode tables are native-host only.
    pub keybinds: KeybindConfig,
    /// Named keybind profiles (`[profiles.<name>]`), selected by `profile`.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub profiles: std::collections::BTreeMap<String, ProfileConfig>,
    /// Optional seed for the profile-switcher order (`profile_order =
    /// ["personal", "school"]`). Consulted only when the shared, never-rerooted
    /// `~/.config/thegn/profiles-order.json` sidecar is absent; once the user
    /// reorders in the switcher the sidecar is authoritative. Names not listed
    /// here (or in the sidecar) are appended alphabetically. See
    /// [`crate::profile::order`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profile_order: Vec<String>,
    /// Named, decoupled per-tool identities (`[identities.<name>]`) — a reusable
    /// set of git/gh/gpg/ssh credential locations + per-provider accounts,
    /// referenced by name from a profile (`[profiles.<p>] identity = "…"`) or a
    /// bundle (`[bundle.<n>] identity = "…"`), each tool assignable
    /// independently (mix-and-match). See [`crate::identity`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub identities: std::collections::BTreeMap<String, IdentityConfig>,
    /// Per-project (one-repo) config keyed by repo slug (`[project.<slug>]`).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[serde(rename = "project", alias = "workspace")]
    pub workspace: std::collections::BTreeMap<String, WorkspaceConfig>,
    /// Named execution environments (`[env.<name>]`) — the reusable library a
    /// workspace/repo/worktree selects from. See [`Config::resolve_env`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, EnvConfig>,
    /// Container-capable machines (`[host.<name>]`) provisioned once and shared
    /// by every env that references them. Global config only — never the repo
    /// overlay. See [`crate::host_config`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub host: std::collections::BTreeMap<String, crate::host_config::HostConfig>,
    /// Named environment bundles (`[bundle.<name>]`) — soft work/personal
    /// identities bound per scope and injected at every pane spawn. See
    /// [`crate::bundle`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub bundle: std::collections::BTreeMap<String, Bundle>,
    /// Zone policy (`[zone.<name>]`) — egress/budget ceilings + bundle binding.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub zone: std::collections::BTreeMap<String, crate::zone::ZoneConfig>,
    /// Per-tool binary overrides (`[managed_tools.<name>]`) for the managed-tool
    /// resolver: an explicit `path` (highest-priority tier) + optional `args`,
    /// consulted before PATH lookup and the managed tier (a GitHub-release tool
    /// installs there only when a reviewed SHA-256 pin ships; see `thegn doctor`).
    /// See [`crate::managed_tool`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub managed_tools: std::collections::BTreeMap<String, crate::managed_tool::ToolOverride>,
    /// User-declared MCP servers (`[mcp_servers.<name>]`) the agent consumes,
    /// acquired via the managed-tool resolver and gated by capability grants.
    /// See [`crate::mcp::config`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mcp_servers: std::collections::BTreeMap<String, crate::mcp::config::McpServerConfig>,
    /// `[mcp_proxy]` — the aggregation hub (`thegn mcp proxy`): one MCP endpoint
    /// per agent over every *exposed* `[mcp_servers.<name>]`. Health/breaker
    /// tuning only; default-deny filtering means it exposes nothing until a
    /// server declares `proxy.tools`. See [`crate::mcp::config::McpProxyConfig`].
    pub mcp_proxy: crate::mcp::config::McpProxyConfig,
    /// `[lead]` — the Lead meta agent (a hosted agent CLI in a global tab).
    /// Absent = no Lead; experimental, clamped to `None` on the stable channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<crate::config_lead::LeadConfig>,
    /// `[mcp]` — thegn's own MCP endpoint settings (`thegn mcp serve`), distinct
    /// from `[mcp_servers.<name>]` above (the servers thegn hands to agents).
    #[serde(default, skip_serializing_if = "McpConfig::is_default")]
    pub mcp: McpConfig,
    /// `[secrets.resolvers]` — external secret-resolver commands used to expand
    /// `<scheme>:<ref>` bundle values at launch without persisting the secret.
    #[serde(skip_serializing_if = "SecretsConfig::is_empty")]
    pub secrets: SecretsConfig,
    /// `[credentials]` — custody + policy for thegn-managed secret material:
    /// managed SSH key scoping and the optional audit sink (THE-66). See
    /// [`crate::secret_store`] / [`crate::hostkey`].
    #[serde(skip_serializing_if = "CredentialsConfig::is_default")]
    pub credentials: CredentialsConfig,
    /// Per-program host-action overlays (`[program_keybinds.<program>]`), keyed
    /// by the focused pane's program name. Consulted before the active mode.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub program_keybinds: std::collections::BTreeMap<String, KeybindConfig>,
    /// Per-program key-injection remaps (`[program_remap.<program>] "Alt j" = "j"`).
    /// When the program is focused and the LHS chord is not claimed as a host
    /// action, the RHS key bytes are written into the pane instead.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub program_remap:
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
}

/// `[worktree]` — automatic suspension for idle worktree shells.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct WorktreeConfig {
    /// Idle seconds before an eligible worktree is suspended; `0` disables it.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub auto_suspend_secs: u64,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            auto_suspend_secs: 300,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        let home = util::home();
        Config {
            // Under thegn's root (honors THEGN_DIR) so a dev/test instance
            // gets its own worktrees, isolated from the daily-driver instance.
            worktrees_dir: util::thegn_dir()
                .join("worktrees")
                .to_string_lossy()
                .into_owned(),
            workspaces_dir: home.join("code").to_string_lossy().into_owned(),
            base_branch: "auto".into(),
            window_margin: 0,
            branch_prefix: "tg/".into(),
            default_folder: None,
            channel: None,
            picker: Picker::Auto,
            worktree_mode: WorktreeMode::Global,
            name_scheme: NameScheme::Words,
            auto_remove_worktree: false,
            worktree: WorktreeConfig::default(),
            confirm_delete: true,
            repo_roots: Vec::new(),
            repo_scan_depth: 5,
            ui: UiConfig::default(),
            sidebar: SidebarConfig::default(),
            agents: Vec::new(),
            tools: Vec::new(),
            accounts: Vec::new(),
            forges: Vec::new(),
            pins: Vec::new(),
            tasks: Vec::new(),
            worktree_templates: Vec::new(),
            presets: Vec::new(),
            git_commands: Vec::new(),
            plugins: Vec::new(),
            git: GitConfig::default(),
            editor: EditorConfig::default(),
            theme: ThemeConfig::default(),
            monitor: MonitorConfig::default(),
            stats: StatsConfig::default(),
            metrics: MetricsConfig::default(),
            apps: AppsConfig::default(),
            bars: BarsConfig::default(),
            calendar: CalendarConfig::default(),
            weather: WeatherConfig::default(),
            inbox: InboxConfig::default(),
            pr: PrConfig::default(),
            issues: IssuesConfig::default(),
            ci: CiConfig::default(),
            watch: WatchConfig::default(),
            log: LogConfig::default(),
            diagnostics: DiagnosticsConfig::default(),
            update: UpdateConfig::default(),
            database: DatabaseConfig::default(),
            client: ClientConfig::default(),
            privacy: crate::config_privacy::PrivacyConfig::default(),
            sandbox: SandboxConfig::default(),
            workers: crate::config_workers::WorkersConfig::default(),
            hooks: HooksConfig::default(),
            toolchain: crate::toolchain::ToolchainConfig::default(),
            limits: LimitsConfig::default(),
            disk: DiskConfig::default(),
            loc: LocConfig::default(),
            session: SessionConfig::default(),
            activity: ActivityConfig::default(),
            drawer: DrawerConfig::default(),
            notifications: NotificationsConfig::default(),
            automations: AutomationsConfig::default(),
            strip: StripConfig::default(),
            panel: PanelConfig::default(),
            search: SearchConfig::default(),
            palette: PaletteConfig::default(),
            lsp: LspConfig::default(),
            semantic: SemanticConfig::default(),
            daemon: DaemonConfig::default(),
            serve: ServeConfig::default(),
            merge_queue: MergeQueueConfig::default(),
            merge: crate::config_merge::MergeConfig::default(),
            pr_queue: PrQueueConfig::default(),
            autopilot: AutopilotConfig::default(),
            jobs: JobsConfig::default(),
            pipeline: Pipeline::default(),
            skills: SkillsConfig::default(),
            replay: ReplayConfig::default(),
            recording: RecordingConfig::default(),
            clipboard: ClipboardConfig::default(),
            media: MediaConfig::default(),
            voice: VoiceConfig::default(),
            usage: UsageConfig::default(),
            model_proxy: crate::config_model_proxy::ModelProxyConfig::default(),
            remote: crate::config_remote::RemoteConfig::default(),
            network: crate::config_network::NetworkConfig::default(),
            host_discovery: crate::config_host_discovery::HostDiscoveryConfig::default(),
            share: ShareConfig::default(),
            forward: ForwardConfig::default(),
            preview: PreviewConfig::default(),
            lifecycle: LifecycleConfig::default(),
            placement: PlacementConfig::default(),
            keybinds: KeybindConfig::default(),
            actions: Vec::new(),
            profile: String::new(),
            keymap_preset: default_preset(),
            profiles: std::collections::BTreeMap::new(),
            profile_order: Vec::new(),
            identities: std::collections::BTreeMap::new(),
            workspace: std::collections::BTreeMap::new(),
            env: std::collections::BTreeMap::new(),
            host: std::collections::BTreeMap::new(),
            bundle: std::collections::BTreeMap::new(),
            zone: std::collections::BTreeMap::new(),
            managed_tools: std::collections::BTreeMap::new(),
            mcp_servers: std::collections::BTreeMap::new(),
            mcp_proxy: crate::mcp::config::McpProxyConfig::default(),
            lead: None,
            mcp: McpConfig::default(),
            secrets: SecretsConfig::default(),
            credentials: CredentialsConfig::default(),
            program_keybinds: std::collections::BTreeMap::new(),
            program_remap: std::collections::BTreeMap::new(),
        }
    }
}

/// A source of environment variables — abstracted so the layering is testable
/// without touching the real process environment.
pub trait EnvSource {
    fn get(&self, key: &str) -> Option<String>;
}

/// The real process environment.
pub struct ProcessEnv;
impl EnvSource for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok().filter(|s| !s.trim().is_empty())
    }
}

/// An in-memory environment (for tests).
#[cfg(test)]
#[derive(Default, schemars::JsonSchema)]
pub struct MapEnv(pub BTreeMap<String, String>);
#[cfg(test)]
impl EnvSource for MapEnv {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned().filter(|s| !s.trim().is_empty())
    }
}

/// An all-`Option` mirror of [`Config`] used for the env and CLI-flag layers.
/// `apply` writes only the set fields onto a base, so each layer overrides the
/// one below it.
#[derive(Debug, Default, Clone, schemars::JsonSchema)]
pub struct ConfigOverlay {
    pub worktrees_dir: Option<String>,
    pub workspaces_dir: Option<String>,
    pub base_branch: Option<String>,
    pub window_margin: Option<usize>,
    pub branch_prefix: Option<String>,
    pub default_folder: Option<String>,
    pub picker: Option<Picker>,
    pub git_backend: Option<GitBackendKind>,
    pub git_structural_diff: Option<StructuralDiff>,
    pub git_submodules: Option<SubmoduleMode>,
    pub editor_provider: Option<EditorProvider>,
    pub editor_command: Option<String>,
    pub editor_open_in: Option<EditorOpenIn>,
    pub worktree_mode: Option<WorktreeMode>,
    pub name_scheme: Option<NameScheme>,
    pub auto_remove_worktree: Option<bool>,
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub worktree_auto_suspend_secs: Option<u64>,
    pub repo_scan_depth: Option<usize>,
    pub profile: Option<String>,
    pub sidebar_inactive_workspaces: Option<InactiveWorkspaces>,
    pub palette_atuin_history: Option<bool>,
    pub accent: Option<String>,
    pub focus_border: Option<String>,
    pub frame_border: Option<String>,
    pub theme_color: Option<ColorMode>,
    pub theme_glyphs: Option<GlyphMode>,
    pub theme_agent_glyphs: Option<AgentGlyphs>,
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub pr_ttl_secs: Option<u64>,
    pub merge_queue_gate_timeout_secs: Option<u64>,
    pub merge_queue_gate_setup_timeout_secs: Option<u64>,
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub workers_idle_archive_after_secs: Option<u64>,
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub watch_pr_interval_secs: Option<u64>,
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub metrics_interval_secs: Option<f64>,
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_MILLIS"))]
    pub metrics_timeout_ms: Option<u64>,
    pub metrics_max_body_bytes: Option<usize>,
    pub apps_default_tab: Option<String>,
    pub apps_tab_order: Option<Vec<String>>,
    pub log_level: Option<LogLevel>,
    pub log_file: Option<bool>,
    pub log_dir: Option<String>,
    pub log_rotation_size_mb: Option<u64>,
    pub log_max_files: Option<usize>,
    pub log_format: Option<LogFormat>,
    pub log_stderr_cap_mb: Option<u64>,
    pub diagnostics_crash_reports: Option<bool>,
    pub diagnostics_crash_retention: Option<usize>,
    pub diagnostics_ring_size: Option<usize>,
    pub update_check: Option<bool>,
    pub database_migration_authority: Option<MigrationAuthority>,
    pub database_migration_executable: Option<String>,
    pub serve_browser_bundle_dir: Option<String>,
    pub disk_show_sizes: Option<bool>,
    pub disk_warn_threshold_gb: Option<u64>,
    pub activity_runaway_core_fraction: Option<f64>,
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub activity_runaway_secs: Option<f64>,
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub disk_scan_interval_secs: Option<u64>,
    pub disk_max_scan_per_round: Option<u32>,
    pub disk_auto_clean_on_merge: Option<bool>,
    pub disk_clean_on_pr_closed: Option<bool>,
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_DAYS"))]
    pub disk_idle_clean_days: Option<u32>,
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_DAYS"))]
    pub disk_generation_min_age_days: Option<u32>,
    pub disk_reclaim_on_low_disk: Option<bool>,
    pub disk_sccache: Option<bool>,
    pub disk_sccache_dir: Option<String>,
    pub disk_shared_target_dir: Option<String>,
    pub loc_enabled: Option<bool>,
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub loc_scan_interval_secs: Option<u64>,
    pub loc_max_scan_per_round: Option<u32>,
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub loc_watch_invalidate_secs: Option<u64>,
    pub weather_enabled: Option<bool>,
    pub notifications_agent_attention_inbox: Option<bool>,
    pub notifications_merge_queue_hold_desktop: Option<bool>,
    pub skills_enabled: Option<bool>,
    pub skills_user_dirs: Option<Vec<String>>,
    pub skills_exclude: Option<Vec<String>>,
    pub preview: crate::config_preview::PreviewOverlay,
    pub sandbox: SandboxOverlay,
}

impl ConfigOverlay {
    pub(crate) fn apply(self, base: &mut Config) {
        macro_rules! set {
            ($field:expr, $val:expr) => {
                if let Some(v) = $val {
                    $field = v;
                }
            };
        }
        set!(base.worktrees_dir, self.worktrees_dir);
        set!(base.workspaces_dir, self.workspaces_dir);
        set!(base.base_branch, self.base_branch);
        set!(base.window_margin, self.window_margin);
        set!(base.branch_prefix, self.branch_prefix);
        if let Some(v) = self.default_folder {
            base.default_folder = Some(v);
        }
        set!(base.picker, self.picker);
        set!(base.git.backend, self.git_backend);
        set!(base.git.structural_diff, self.git_structural_diff);
        set!(base.git.submodules, self.git_submodules);
        set!(base.editor.provider, self.editor_provider);
        set!(base.editor.command, self.editor_command);
        set!(base.editor.open_in, self.editor_open_in);
        set!(base.worktree_mode, self.worktree_mode);
        set!(base.name_scheme, self.name_scheme);
        set!(base.auto_remove_worktree, self.auto_remove_worktree);
        set!(
            base.worktree.auto_suspend_secs,
            self.worktree_auto_suspend_secs
        );
        set!(base.repo_scan_depth, self.repo_scan_depth);
        set!(base.profile, self.profile);
        set!(
            base.sidebar.inactive_workspaces,
            self.sidebar_inactive_workspaces
        );
        set!(base.palette.atuin_history, self.palette_atuin_history);
        set!(base.theme.accent, self.accent);
        set!(base.theme.focus_border, self.focus_border);
        set!(base.theme.color, self.theme_color);
        set!(base.theme.glyphs, self.theme_glyphs);
        set!(base.theme.agent_glyphs, self.theme_agent_glyphs);
        if self.frame_border.is_some() {
            base.theme.colors.border = self.frame_border;
        }
        set!(base.pr.ttl_secs, self.pr_ttl_secs);
        set!(
            base.merge_queue.gate_timeout_secs,
            self.merge_queue_gate_timeout_secs
        );
        set!(
            base.merge_queue.gate_setup_timeout_secs,
            self.merge_queue_gate_setup_timeout_secs
        );
        set!(
            base.workers.idle_archive_after_secs,
            self.workers_idle_archive_after_secs
        );
        set!(base.watch.pr_interval_secs, self.watch_pr_interval_secs);
        set!(base.metrics.interval_secs, self.metrics_interval_secs);
        set!(base.metrics.timeout_ms, self.metrics_timeout_ms);
        set!(base.metrics.max_body_bytes, self.metrics_max_body_bytes);
        set!(base.apps.default_tab, self.apps_default_tab);
        set!(base.apps.tab_order, self.apps_tab_order);
        set!(base.log.level, self.log_level);
        set!(base.log.file, self.log_file);
        set!(base.log.dir, self.log_dir);
        set!(base.log.rotation_size_mb, self.log_rotation_size_mb);
        set!(base.log.max_files, self.log_max_files);
        set!(base.log.format, self.log_format);
        set!(base.log.stderr_cap_mb, self.log_stderr_cap_mb);
        set!(
            base.diagnostics.crash_reports,
            self.diagnostics_crash_reports
        );
        set!(
            base.diagnostics.crash_retention,
            self.diagnostics_crash_retention
        );
        set!(base.diagnostics.ring_size, self.diagnostics_ring_size);
        if let Some(v) = self.update_check {
            base.update.check = Some(v);
        }
        set!(
            base.database.migration_authority,
            self.database_migration_authority
        );
        set!(
            base.database.migration_executable,
            self.database_migration_executable
        );
        set!(base.serve.browser_bundle_dir, self.serve_browser_bundle_dir);
        set!(base.disk.show_sizes, self.disk_show_sizes);
        set!(base.disk.warn_threshold_gb, self.disk_warn_threshold_gb);
        set!(
            base.activity.runaway_core_fraction,
            self.activity_runaway_core_fraction
        );
        set!(base.activity.runaway_secs, self.activity_runaway_secs);
        set!(base.disk.scan_interval_secs, self.disk_scan_interval_secs);
        set!(base.disk.max_scan_per_round, self.disk_max_scan_per_round);
        set!(base.disk.auto_clean_on_merge, self.disk_auto_clean_on_merge);
        set!(base.disk.clean_on_pr_closed, self.disk_clean_on_pr_closed);
        set!(base.disk.idle_clean_days, self.disk_idle_clean_days);
        set!(
            base.disk.generation_min_age_days,
            self.disk_generation_min_age_days
        );
        set!(base.disk.reclaim_on_low_disk, self.disk_reclaim_on_low_disk);
        set!(base.disk.sccache, self.disk_sccache);
        set!(base.disk.sccache_dir, self.disk_sccache_dir);
        set!(base.disk.shared_target_dir, self.disk_shared_target_dir);
        set!(base.loc.enabled, self.loc_enabled);
        set!(base.loc.scan_interval_secs, self.loc_scan_interval_secs);
        set!(base.loc.max_scan_per_round, self.loc_max_scan_per_round);
        set!(
            base.loc.watch_invalidate_secs,
            self.loc_watch_invalidate_secs
        );
        set!(base.weather.enabled, self.weather_enabled);
        set!(
            base.notifications.agent_attention_inbox,
            self.notifications_agent_attention_inbox
        );
        set!(
            base.notifications.merge_queue_hold_desktop,
            self.notifications_merge_queue_hold_desktop
        );
        set!(base.skills.enabled, self.skills_enabled);
        set!(base.skills.user_dirs, self.skills_user_dirs);
        set!(base.skills.exclude, self.skills_exclude);
        self.preview.apply(&mut base.preview);
        if !self.sandbox.is_empty() {
            self.sandbox.apply(&mut base.sandbox);
        }
    }
}

/// The `[log]` block as the environment alone resolves it: defaults plus the
/// `THEGN_LOG_*` and `THEGN__LOG__*` overrides, with no config file read.
///
/// For the compositor, which installs logging BEFORE loading the config so the
/// startup waterfall is itself captured. It used to pass hardcoded defaults
/// there, which silently ignored the documented `dir`/`rotation_size_mb`/
/// `max_files` knobs — pinning the disk ceiling of the one sink that actually
/// grows (a `trace`-level session writes fast) to a value the user could not
/// change.
pub fn log_config_from_env(env: &dyn EnvSource) -> LogConfig {
    let mut cfg = Config::default();
    env_overlay(env).apply(&mut cfg);
    apply_generic_env(&mut cfg, env);
    cfg.log
}

/// Apply the generic `THEGN__SECTION__KEY` layer (see
/// [`crate::env_contract`]). An invalid value is reported by variable name,
/// never by value, and skipped.
pub(crate) fn apply_generic_env(cfg: &mut Config, env: &dyn EnvSource) {
    for pair in crate::env_contract::generic_env_pairs(env) {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if Config::apply_override_str(cfg, key, value).is_err() {
            crate::config_diagnostics::warn_supplied(
                &crate::env_contract::generic_env_name(key),
                "override",
            );
        }
    }
}

/// Read the hand-written `THEGN_<SECTION>_<KEY>` env layer.
///
/// FROZEN: these names are kept for compatibility and no line may be added
/// (`tests/env_overlay_coverage.rs` pins the set). Every new config key is
/// settable as `THEGN__SECTION__KEY` through [`crate::env_contract`] without
/// any code here. Deprecated `TG_*` names are honored as a fallback with a
/// one-time warning.
pub fn env_overlay(env: &dyn EnvSource) -> ConfigOverlay {
    let mut o = ConfigOverlay::default();

    // Helper that warns-and-skips on a malformed number (never blocks).
    let parse_num = |raw: String, key: &str| -> Option<u64> {
        match raw.trim().parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                crate::config_diagnostics::warn_supplied(key, "number");
                None
            }
        }
    };
    let parse_float = |raw: String, key: &str| -> Option<f64> {
        match raw.trim().parse::<f64>() {
            Ok(n) if n.is_finite() => Some(n),
            _ => {
                crate::config_diagnostics::warn_supplied(key, "finite-number");
                None
            }
        }
    };
    // `n as u32` would wrap an oversized count (`4294967296` → `0`, which for
    // `[disk] idle_clean_days` means "off"); warn and skip it like a bad number.
    let parse_u32 = |raw: String, key: &str| -> Option<u32> {
        let parsed = u32::try_from(parse_num(raw, key)?);
        if parsed.is_err() {
            crate::config_diagnostics::warn_supplied(key, "number");
        }
        parsed.ok()
    };
    /// One env-provided enum override: warn on an invalid value instead of
    /// silently keeping the default (parity with `parse_float`/`parse_bool`).
    fn parse_enum_env<T>(raw: &str, key: &str, parse: fn(&str) -> Result<T, String>) -> Option<T> {
        match parse(raw) {
            Ok(v) => Some(v),
            Err(_) => {
                crate::config_diagnostics::warn_supplied(key, "enum");
                None
            }
        }
    }
    let parse_list = |raw: String| -> Vec<String> {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };

    o.worktrees_dir = env.get("THEGN_WORKTREES_DIR");
    let canonical_projects_dir = env.get("THEGN_PROJECTS_DIR");
    let legacy_workspaces_dir = env.get("THEGN_WORKSPACES_DIR");
    if canonical_projects_dir.is_some() && legacy_workspaces_dir.is_some() {
        config_warn(&format!(
            "duplicate environment keys THEGN_PROJECTS_DIR and THEGN_WORKSPACES_DIR; using THEGN_PROJECTS_DIR (legacy accepted for {} stable releases; removal: {})",
            crate::config_compat::LEGACY_RELEASE_WINDOW,
            crate::config_compat::LEGACY_REMOVAL_RELEASE,
        ));
    } else if legacy_workspaces_dir.is_some() {
        config_warn(&format!(
            "THEGN_WORKSPACES_DIR is deprecated; use THEGN_PROJECTS_DIR (accepted for {} stable releases; removal: {})",
            crate::config_compat::LEGACY_RELEASE_WINDOW,
            crate::config_compat::LEGACY_REMOVAL_RELEASE,
        ));
    }
    o.workspaces_dir = canonical_projects_dir.or(legacy_workspaces_dir);
    o.base_branch = env.get("THEGN_BASE_BRANCH");
    o.branch_prefix = env.get("THEGN_BRANCH_PREFIX");
    o.default_folder = env.get("THEGN_DEFAULT_FOLDER");
    if let Some(v) = env.get("THEGN_MERGE_QUEUE_GATE_TIMEOUT_SECS") {
        o.merge_queue_gate_timeout_secs = parse_num(v, "THEGN_MERGE_QUEUE_GATE_TIMEOUT_SECS");
    }
    if let Some(v) = env.get("THEGN_MERGE_QUEUE_GATE_SETUP_TIMEOUT_SECS") {
        o.merge_queue_gate_setup_timeout_secs =
            parse_num(v, "THEGN_MERGE_QUEUE_GATE_SETUP_TIMEOUT_SECS");
    }
    if let Some(v) = env.get("THEGN_WORKERS_IDLE_ARCHIVE_AFTER_SECS") {
        o.workers_idle_archive_after_secs = parse_num(v, "THEGN_WORKERS_IDLE_ARCHIVE_AFTER_SECS");
    }
    if let Some(v) = env.get("THEGN_PICKER") {
        o.picker = parse_enum_env(v.trim(), "THEGN_PICKER", Picker::from_str_validated);
    }
    if let Some(v) = env.get("THEGN_GIT_BACKEND") {
        o.git_backend = parse_enum_env(
            v.trim(),
            "THEGN_GIT_BACKEND",
            GitBackendKind::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_GIT_STRUCTURAL_DIFF") {
        o.git_structural_diff = parse_enum_env(
            v.trim(),
            "THEGN_GIT_STRUCTURAL_DIFF",
            StructuralDiff::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_GIT_SUBMODULES") {
        o.git_submodules = parse_enum_env(
            v.trim(),
            "THEGN_GIT_SUBMODULES",
            SubmoduleMode::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_EDITOR_PROVIDER") {
        o.editor_provider = parse_enum_env(
            v.trim(),
            "THEGN_EDITOR_PROVIDER",
            EditorProvider::from_str_validated,
        );
    }
    o.editor_command = env.get("THEGN_EDITOR_COMMAND");
    if let Some(v) = env.get("THEGN_EDITOR_OPEN_IN") {
        o.editor_open_in = parse_enum_env(
            v.trim(),
            "THEGN_EDITOR_OPEN_IN",
            EditorOpenIn::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_WORKTREE_MODE") {
        o.worktree_mode = parse_enum_env(
            v.trim(),
            "THEGN_WORKTREE_MODE",
            WorktreeMode::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_NAME_SCHEME") {
        o.name_scheme = parse_enum_env(
            v.trim(),
            "THEGN_NAME_SCHEME",
            NameScheme::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_AUTO_REMOVE_WORKTREE") {
        o.auto_remove_worktree = parse_bool(&v, "THEGN_AUTO_REMOVE_WORKTREE");
    }
    if let Some(v) = env.get("THEGN_WORKTREE_AUTO_SUSPEND_SECS") {
        o.worktree_auto_suspend_secs = parse_num(v, "THEGN_WORKTREE_AUTO_SUSPEND_SECS");
    }
    if let Some(v) = env.get("THEGN_REPO_SCAN_DEPTH") {
        o.repo_scan_depth = parse_num(v, "THEGN_REPO_SCAN_DEPTH").map(|n| n as usize);
    }
    o.profile = env.get("THEGN_PROFILE");
    if let Some(v) = env.get("THEGN_SIDEBAR_INACTIVE_WORKSPACES") {
        o.sidebar_inactive_workspaces = parse_enum_env(
            &v,
            "THEGN_SIDEBAR_INACTIVE_WORKSPACES",
            InactiveWorkspaces::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_PALETTE_ATUIN_HISTORY") {
        o.palette_atuin_history = parse_bool(&v, "THEGN_PALETTE_ATUIN_HISTORY");
    }
    o.accent = env.get("THEGN_THEME_ACCENT");
    o.focus_border = env.get("THEGN_THEME_FOCUS_BORDER");
    o.frame_border = env.get("THEGN_THEME_BORDER");
    if let Some(v) = env.get("THEGN_THEME_COLOR") {
        o.theme_color =
            parse_enum_env(v.trim(), "THEGN_THEME_COLOR", ColorMode::from_str_validated);
    }
    if let Some(v) = env.get("THEGN_THEME_GLYPHS") {
        o.theme_glyphs = parse_enum_env(
            v.trim(),
            "THEGN_THEME_GLYPHS",
            GlyphMode::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_THEME_AGENT_GLYPHS") {
        o.theme_agent_glyphs = parse_enum_env(
            v.trim(),
            "THEGN_THEME_AGENT_GLYPHS",
            AgentGlyphs::from_str_validated,
        );
    }

    // [pr] — THEGN_PR_TTL, with deprecated TG_PR_TTL fallback.
    if let Some(v) = env.get("THEGN_PR_TTL") {
        o.pr_ttl_secs = parse_num(v, "THEGN_PR_TTL");
    } else if let Some(v) = env.get("TG_PR_TTL") {
        config_warn("TG_PR_TTL is deprecated; use THEGN_PR_TTL");
        o.pr_ttl_secs = parse_num(v, "TG_PR_TTL");
    }
    if let Some(v) = env.get("THEGN_WATCH_PR_INTERVAL") {
        o.watch_pr_interval_secs = parse_num(v, "THEGN_WATCH_PR_INTERVAL");
    }

    // [metrics]
    if let Some(v) = env.get("THEGN_METRICS_INTERVAL_SECS") {
        o.metrics_interval_secs = parse_float(v, "THEGN_METRICS_INTERVAL_SECS");
    }
    if let Some(v) = env.get("THEGN_METRICS_TIMEOUT_MS") {
        o.metrics_timeout_ms = parse_num(v, "THEGN_METRICS_TIMEOUT_MS");
    }
    if let Some(v) = env.get("THEGN_METRICS_MAX_BODY_BYTES") {
        o.metrics_max_body_bytes = parse_num(v, "THEGN_METRICS_MAX_BODY_BYTES").map(|n| n as usize);
    }

    // [apps]
    o.apps_default_tab = env.get("THEGN_APPS_DEFAULT_TAB");
    if let Some(v) = env.get("THEGN_APPS_TAB_ORDER") {
        o.apps_tab_order = Some(parse_list(v));
    }

    // [log]
    if let Some(v) = env.get("THEGN_LOG_LEVEL") {
        o.log_level = parse_enum_env(v.trim(), "THEGN_LOG_LEVEL", LogLevel::from_str_validated);
    }
    if let Some(v) = env.get("THEGN_LOG_FILE") {
        o.log_file = parse_bool(&v, "THEGN_LOG_FILE");
    }
    o.log_dir = env.get("THEGN_LOG_DIR");
    if let Some(v) = env.get("THEGN_LOG_ROTATION_SIZE_MB") {
        o.log_rotation_size_mb = parse_num(v, "THEGN_LOG_ROTATION_SIZE_MB");
    }
    if let Some(v) = env.get("THEGN_LOG_MAX_FILES") {
        o.log_max_files = parse_num(v, "THEGN_LOG_MAX_FILES").map(|n| n as usize);
    }
    if let Some(v) = env.get("THEGN_LOG_FORMAT") {
        o.log_format = parse_enum_env(v.trim(), "THEGN_LOG_FORMAT", LogFormat::from_str_validated);
    }
    if let Some(v) = env.get("THEGN_LOG_STDERR_CAP_MB") {
        o.log_stderr_cap_mb = parse_num(v, "THEGN_LOG_STDERR_CAP_MB");
    }

    // [diagnostics] — crash reporting knobs a CI job / sandbox launcher flips.
    // `crash_sink` has no knob (reserved, no runtime forwarding); see
    // `env_contract::GENERIC_DENY`.
    if let Some(v) = env.get("THEGN_DIAGNOSTICS_CRASH_REPORTS") {
        o.diagnostics_crash_reports = parse_bool(&v, "THEGN_DIAGNOSTICS_CRASH_REPORTS");
    }
    if let Some(v) = env.get("THEGN_DIAGNOSTICS_CRASH_RETENTION") {
        o.diagnostics_crash_retention =
            parse_num(v, "THEGN_DIAGNOSTICS_CRASH_RETENTION").map(|n| n as usize);
    }
    if let Some(v) = env.get("THEGN_DIAGNOSTICS_RING_SIZE") {
        o.diagnostics_ring_size = parse_num(v, "THEGN_DIAGNOSTICS_RING_SIZE").map(|n| n as usize);
    }

    // [update] — explicit opt-out for the release availability request.
    if let Some(v) = env.get("THEGN_UPDATE_CHECK") {
        o.update_check = parse_bool(&v, "THEGN_UPDATE_CHECK");
    }

    // [database] — startup-only schema ownership. The executable pin is an
    // especially useful launcher override for dev/live recipes.
    if let Some(v) = env.get("THEGN_DATABASE_MIGRATION_AUTHORITY") {
        o.database_migration_authority = parse_enum_env(
            v.trim(),
            "THEGN_DATABASE_MIGRATION_AUTHORITY",
            MigrationAuthority::from_str_validated,
        );
    }
    o.database_migration_executable = env.get("THEGN_DATABASE_MIGRATION_EXECUTABLE");
    o.serve_browser_bundle_dir = env.get("THEGN_SERVE_BROWSER_BUNDLE_DIR");

    // [disk]
    if let Some(v) = env.get("THEGN_DISK_SHOW_SIZES") {
        o.disk_show_sizes = parse_bool(&v, "THEGN_DISK_SHOW_SIZES");
    }
    if let Some(v) = env.get("THEGN_ACTIVITY_RUNAWAY_CORE_FRACTION") {
        o.activity_runaway_core_fraction = parse_float(v, "THEGN_ACTIVITY_RUNAWAY_CORE_FRACTION");
    }
    if let Some(v) = env.get("THEGN_ACTIVITY_RUNAWAY_SECS") {
        o.activity_runaway_secs = parse_float(v, "THEGN_ACTIVITY_RUNAWAY_SECS");
    }
    if let Some(v) = env.get("THEGN_DISK_WARN_THRESHOLD_GB") {
        o.disk_warn_threshold_gb = parse_num(v, "THEGN_DISK_WARN_THRESHOLD_GB");
    }
    if let Some(v) = env.get("THEGN_DISK_SCAN_INTERVAL_SECS") {
        o.disk_scan_interval_secs = parse_num(v, "THEGN_DISK_SCAN_INTERVAL_SECS");
    }
    if let Some(v) = env.get("THEGN_DISK_MAX_SCAN_PER_ROUND") {
        o.disk_max_scan_per_round = parse_u32(v, "THEGN_DISK_MAX_SCAN_PER_ROUND");
    }
    if let Some(v) = env.get("THEGN_DISK_AUTO_CLEAN_ON_MERGE") {
        o.disk_auto_clean_on_merge = parse_bool(&v, "THEGN_DISK_AUTO_CLEAN_ON_MERGE");
    }
    if let Some(v) = env.get("THEGN_DISK_CLEAN_ON_PR_CLOSED") {
        o.disk_clean_on_pr_closed = parse_bool(&v, "THEGN_DISK_CLEAN_ON_PR_CLOSED");
    }
    if let Some(v) = env.get("THEGN_DISK_IDLE_CLEAN_DAYS") {
        o.disk_idle_clean_days = parse_u32(v, "THEGN_DISK_IDLE_CLEAN_DAYS");
    }
    if let Some(v) = env.get("THEGN_DISK_GENERATION_MIN_AGE_DAYS") {
        o.disk_generation_min_age_days = parse_u32(v, "THEGN_DISK_GENERATION_MIN_AGE_DAYS");
    }
    if let Some(v) = env.get("THEGN_DISK_RECLAIM_ON_LOW_DISK") {
        o.disk_reclaim_on_low_disk = parse_bool(&v, "THEGN_DISK_RECLAIM_ON_LOW_DISK");
    }
    if let Some(v) = env.get("THEGN_DISK_SCCACHE") {
        o.disk_sccache = parse_bool(&v, "THEGN_DISK_SCCACHE");
    }
    o.disk_sccache_dir = env.get("THEGN_DISK_SCCACHE_DIR");
    o.disk_shared_target_dir = env.get("THEGN_DISK_SHARED_TARGET_DIR");

    // [loc]
    if let Some(v) = env.get("THEGN_LOC_ENABLED") {
        o.loc_enabled = parse_bool(&v, "THEGN_LOC_ENABLED");
    }
    if let Some(v) = env.get("THEGN_LOC_SCAN_INTERVAL_SECS") {
        o.loc_scan_interval_secs = parse_num(v, "THEGN_LOC_SCAN_INTERVAL_SECS");
    }
    if let Some(v) = env.get("THEGN_LOC_MAX_SCAN_PER_ROUND") {
        o.loc_max_scan_per_round = parse_u32(v, "THEGN_LOC_MAX_SCAN_PER_ROUND");
    }
    if let Some(v) = env.get("THEGN_LOC_WATCH_INVALIDATE_SECS") {
        o.loc_watch_invalidate_secs = parse_num(v, "THEGN_LOC_WATCH_INVALIDATE_SECS");
    }

    // [weather] — only the master switch, which is also the consent step. It is
    // the one knob a muse spec or a quick try wants to flip; everything else in
    // the family is structured config and is pinned in the ratchet.
    if let Some(v) = env.get("THEGN_WEATHER_ENABLED") {
        o.weather_enabled = parse_bool(&v, "THEGN_WEATHER_ENABLED");
    }

    // [notifications]
    if let Some(v) = env.get("THEGN_NOTIFICATIONS_AGENT_ATTENTION_INBOX") {
        o.notifications_agent_attention_inbox =
            parse_bool(&v, "THEGN_NOTIFICATIONS_AGENT_ATTENTION_INBOX");
    }
    if let Some(v) = env.get("THEGN_NOTIFICATIONS_MERGE_QUEUE_HOLD_DESKTOP") {
        o.notifications_merge_queue_hold_desktop =
            parse_bool(&v, "THEGN_NOTIFICATIONS_MERGE_QUEUE_HOLD_DESKTOP");
    }

    // [skills] — all three values are shallow, useful for isolated launches,
    // and therefore deliberately participate in the env layer.
    if let Some(v) = env.get("THEGN_SKILLS_ENABLED") {
        o.skills_enabled = parse_bool(&v, "THEGN_SKILLS_ENABLED");
    }
    if let Some(v) = env.get("THEGN_SKILLS_USER_DIRS") {
        o.skills_user_dirs = Some(parse_list(v));
    }
    if let Some(v) = env.get("THEGN_SKILLS_EXCLUDE") {
        o.skills_exclude = Some(parse_list(v));
    }

    // [preview] — all five keys are trusted launch-time knobs.
    if let Some(v) = env.get("THEGN_PREVIEW_ENABLED") {
        o.preview.enabled = parse_bool(&v, "THEGN_PREVIEW_ENABLED");
    }
    if let Some(v) = env.get("THEGN_PREVIEW_PORTS") {
        match crate::config_preview::parse_ports_env(&v) {
            Ok(ports) => o.preview.ports = Some(ports),
            Err(_) => {
                crate::config_diagnostics::warn_supplied("THEGN_PREVIEW_PORTS", "ports");
            }
        }
    }
    if let Some(v) = env.get("THEGN_PREVIEW_FETCH_TIMEOUT_MS") {
        o.preview.fetch_timeout_ms = parse_num(v, "THEGN_PREVIEW_FETCH_TIMEOUT_MS");
    }
    if let Some(v) = env.get("THEGN_PREVIEW_MAX_BODY_BYTES") {
        o.preview.max_body_bytes = parse_num(v, "THEGN_PREVIEW_MAX_BODY_BYTES")
            .and_then(|value| usize::try_from(value).ok());
    }
    if let Some(v) = env.get("THEGN_PREVIEW_ALLOW_EXTERNAL_URLS") {
        o.preview.allow_external_urls = parse_bool(&v, "THEGN_PREVIEW_ALLOW_EXTERNAL_URLS");
    }

    if let Some(v) = env.get("THEGN_SANDBOX_BACKEND") {
        o.sandbox.backend = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_BACKEND",
            SandboxBackend::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_SANDBOX_NETWORK") {
        o.sandbox.network = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_NETWORK",
            Network::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_SANDBOX_PROFILE") {
        o.sandbox.profile = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_PROFILE",
            SandboxProfile::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_SANDBOX_COMPILER_CACHE") {
        o.sandbox.compiler_cache = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_COMPILER_CACHE",
            SandboxCompilerCache::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_SANDBOX_ON_DORMANT") {
        o.sandbox.on_dormant = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_ON_DORMANT",
            OnDormant::from_str_validated,
        );
    }
    o.sandbox.image = env.get("THEGN_SANDBOX_IMAGE");
    if let Some(v) = env.get("THEGN_SANDBOX_ON_MISSING") {
        o.sandbox.on_missing = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_ON_MISSING",
            OnMissing::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_SANDBOX_ENABLED") {
        o.sandbox.enabled = parse_bool(&v, "THEGN_SANDBOX_ENABLED");
    }
    if let Some(v) = env.get("THEGN_SANDBOX_INJECT_DEVSHELL") {
        o.sandbox.inject_devshell = parse_bool(&v, "THEGN_SANDBOX_INJECT_DEVSHELL");
    }
    if let Some(v) = env.get("THEGN_SANDBOX_NIX_DAEMON") {
        o.sandbox.nix_daemon = parse_bool(&v, "THEGN_SANDBOX_NIX_DAEMON");
    }
    if let Some(v) = env.get("THEGN_SANDBOX_WARM_DIRENV") {
        o.sandbox.warm_direnv = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_WARM_DIRENV",
            WarmDirenv::from_str_validated,
        );
    }
    // The floor pair is env-settable for the same reason `on_missing` /
    // `on_dormant` are: a CI job or a launcher script needs to raise (or relax)
    // the isolation demand for one run without editing config. An env overlay is
    // trusted, so unlike a repo overlay it may move the floor in either
    // direction (see `config_resolve::classify_repo_overlay`).
    if let Some(v) = env.get("THEGN_SANDBOX_ISOLATION_FLOOR") {
        o.sandbox.isolation_floor = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_ISOLATION_FLOOR",
            IsolationFloor::from_str_validated,
        );
    }
    if let Some(v) = env.get("THEGN_SANDBOX_ON_FLOOR_MISS") {
        o.sandbox.on_floor_miss = parse_enum_env(
            v.trim(),
            "THEGN_SANDBOX_ON_FLOOR_MISS",
            OnFloorMiss::from_str_validated,
        );
    }
    if let Some(host) = env.get("THEGN_SANDBOX_REMOTE_HOST") {
        o.sandbox.remote = Some(RemoteOverlay {
            host: Some(host),
            ..Default::default()
        });
    }
    o
}

/// Recursively merge `overlay` into `base` (both JSON): objects merge key-wise
/// (recursing), any other value replaces. The primitive behind config profile
/// overlays — a key the overlay omits keeps the base value.
pub(crate) fn deep_merge_json(base: &mut serde_json::Value, overlay: serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(b), serde_json::Value::Object(o)) => {
            for (k, v) in o {
                deep_merge_json(b.entry(k).or_insert(serde_json::Value::Null), v);
            }
        }
        (b, o) => *b = o,
    }
}

/// Apply an already normalized JSON overlay. Trusted admission uses this
/// after its one compatibility-normalization pass.
pub(crate) fn apply_json_overlay(
    cfg: &mut Config,
    overlay: serde_json::Value,
) -> Result<(), String> {
    let explicit_model_credentials: Vec<String> = cfg
        .env
        .iter()
        .filter(|(_, env)| env.provider.model_credentials_is_explicit())
        .map(|(name, _)| name.clone())
        .collect();
    let mut base = serde_json::to_value(&*cfg).map_err(|e| e.to_string())?;
    crate::config_duration::introduced(
        &[],
        crate::config_duration::errors_for_value::<Config>(&overlay),
    )?;
    let explicit = overlay.clone();
    deep_merge_json(&mut base, overlay);
    *cfg = serde_json::from_value(base).map_err(|e| e.to_string())?;
    for name in explicit_model_credentials {
        if let Some(env) = cfg.env.get_mut(&name) {
            env.provider.mark_model_credentials_explicit();
        }
    }
    crate::config_env_tables::mark_model_credentials_explicit(cfg, &explicit);
    Ok(())
}

fn parse_bool(raw: &str, key: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => {
            crate::config_diagnostics::warn_supplied(key, "boolean");
            None
        }
    }
}

pub(crate) fn apply_env_overlay_checked(cfg: &mut Config, mut overlay: ConfigOverlay) {
    for error in crate::config_duration::retain_valid_env_durations(&mut overlay) {
        crate::config_diagnostics::supplied_error("environment duration", "range");
        config_warn(&error);
    }
    // Invalid duration fields never discard unrelated explicit authority such
    // as a stronger isolation floor, disabled network, or fail-closed behavior.
    overlay.apply(cfg);
}

fn apply_env_duration_checked(cfg: &mut Config, env: &dyn EnvSource) -> Option<bool> {
    let overlay = env_overlay(env);
    let update_check = overlay.update_check;
    apply_env_overlay_checked(cfg, overlay);
    update_check
}

impl Config {
    /// The default config path (overridable with `--config`): the file that
    /// `config set`, the env wizard and onboarding edit. A second instance (dev)
    /// that has an `overlay.toml` gets that overlay here, so its writes land in
    /// its own instance keys and never in the shared workspace config; loaders
    /// read [`Config::base_source_path`] plus the overlay instead.
    pub fn path() -> PathBuf {
        match Self::instance_overlay_path() {
            Some(overlay) if overlay.is_file() => overlay,
            _ => Self::instance_config_path(),
        }
    }

    /// `<instance config dir>/config.toml`, ignoring any overlay.
    fn instance_config_path() -> PathBuf {
        util::thegn_config_dir().join("config.toml")
    }

    /// The shared workspace config (`<config home>/thegn/config.toml`), read by
    /// every instance regardless of `THEGN_CONFIG_DIR`.
    pub fn shared_path() -> PathBuf {
        util::xdg_config_home().join("thegn").join("config.toml")
    }

    /// `<instance config dir>/overlay.toml`: the instance-only keys of a second
    /// instance. `None` when this instance's config dir is the shared one (the
    /// stable instance never layers an overlay).
    ///
    /// Paths are compared as written, not canonicalised: a `THEGN_CONFIG_DIR`
    /// that is a symlink to, or a trailing-slash spelling of, the shared dir
    /// counts as a second instance. That only matters if it also holds an
    /// `overlay.toml`, which the launcher writes only for the dev dir.
    pub fn instance_overlay_path() -> Option<PathBuf> {
        let dir = util::thegn_config_dir();
        (dir != util::xdg_config_home().join("thegn")).then(|| dir.join("overlay.toml"))
    }

    /// The file every reader should treat as the base config: the shared config
    /// when this instance has an `overlay.toml`, else the instance's own
    /// `config.toml`.
    pub fn base_source_path() -> PathBuf {
        if Self::instance_overlay_path().is_some_and(|p| p.is_file()) {
            Self::shared_path()
        } else {
            Self::instance_config_path()
        }
    }

    /// Deep-merge `overlay` over `shared` (overlay keys win; tables merge key
    /// by key) and return the merged TOML. An absent shared file merges over an
    /// empty table. Used by the admission capture, which needs one byte source.
    pub fn merge_instance_overlay(
        shared: Option<&[u8]>,
        overlay: &[u8],
    ) -> Result<Vec<u8>, String> {
        fn table(bytes: &[u8]) -> Result<toml::Table, String> {
            let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
            toml::from_str::<toml::Table>(text).map_err(|e| e.to_string())
        }
        fn merge(base: &mut toml::Table, over: toml::Table) {
            for (key, value) in over {
                match value {
                    toml::Value::Table(over_table) => {
                        if matches!(base.get(&key), Some(toml::Value::Table(_))) {
                            if let Some(toml::Value::Table(base_table)) = base.get_mut(&key) {
                                merge(base_table, over_table);
                            }
                        } else {
                            base.insert(key, toml::Value::Table(over_table));
                        }
                    }
                    other => {
                        base.insert(key, other);
                    }
                }
            }
        }
        let mut merged = match shared {
            Some(bytes) => table(bytes)?,
            None => toml::Table::new(),
        };
        merge(&mut merged, table(overlay)?);
        toml::to_string(&merged)
            .map(String::into_bytes)
            .map_err(|e| e.to_string())
    }

    fn known_cli_override_key(key: &str) -> Option<String> {
        let key = crate::config_compat::canonical_key(key);
        let config = serde_json::to_value(Self::default()).ok()?;
        let mut current = &config;
        for part in key.split('.') {
            current = current.get(part)?;
        }
        Some(key)
    }

    /// Check the trusted files used by the tolerant display projection without
    /// parsing them. Source inspection commands use this to refuse special
    /// files and oversized inputs while still allowing malformed regular TOML
    /// to be diagnosed through the normal tolerant loader.
    pub fn check_layered_source_files(
        env: &dyn EnvSource,
        path: Option<PathBuf>,
    ) -> Result<(), String> {
        let explicit = path.is_some();
        let file = path.unwrap_or_else(Self::base_source_path);
        let _ = read_tolerant_config_source(&file)?;
        if !explicit && let Some(overlay) = Self::instance_overlay_path().filter(|p| p.is_file()) {
            let _ = read_tolerant_config_source(&overlay)?;
        }
        if let Some(profile) = Self::profile_overlay_path(env) {
            let _ = read_tolerant_config_source(&profile)?;
        }
        Ok(())
    }

    /// Every config view a credential reference can survive in: the shared
    /// global file alone, then (when `THEGN_PROFILE` names one) the profile
    /// overlay merged over it. Unlike `try_load_layered`, an unreadable or
    /// unparsable profile overlay is an `Err`, because a caller deciding
    /// whether a stored secret is still referenced must not act on an
    /// incomplete view.
    pub fn try_load_reference_views(
        env: &dyn EnvSource,
        path: Option<PathBuf>,
    ) -> Result<Vec<Self>, String> {
        struct WithoutProfile<'a>(&'a dyn EnvSource);
        impl EnvSource for WithoutProfile<'_> {
            fn get(&self, key: &str) -> Option<String> {
                if key == "THEGN_PROFILE" {
                    None
                } else {
                    self.0.get(key)
                }
            }
        }
        let base = Self::try_load_layered(&WithoutProfile(env), &[], path)?;
        let mut views = vec![base.clone()];
        if let Some(pfile) = Self::profile_overlay_path(env)
            && let Some(text) = read_tolerant_config_source(&pfile)?
        {
            let mut merged = base;
            Self::apply_toml_overlay(&mut merged, &text)
                .map_err(|e| format!("profile config {}: {e}", pfile.display()))?;
            views.push(merged);
        }
        Ok(views)
    }

    /// Legacy tolerant loader retained until host callers migrate to
    /// [`crate::config_admission::admit`]. Authority-bearing callers must not
    /// use this fallback path; remove it after that migration.
    pub fn try_load_layered(
        env: &dyn EnvSource,
        cli_overrides: &[String],
        path: Option<PathBuf>,
    ) -> Result<Self, String> {
        let _span = tracing::info_span!("config_load_layered").entered();
        // A second instance (dev) that has an `overlay.toml` in its config dir
        // reads the shared workspace config as its base and layers only its
        // instance keys over it, so a key added to the shared file reaches it.
        let instance_overlay = if path.is_none() {
            Self::instance_overlay_path().filter(|p| p.is_file())
        } else {
            None
        };
        let file = match (&instance_overlay, path) {
            (Some(_), _) => Self::shared_path(),
            (None, path) => path.unwrap_or_else(Self::instance_config_path),
        };
        // Only a *missing* file falls back to empty. An existing but unreadable
        // file (EACCES/EIO/invalid-UTF-8) must NOT masquerade as absent — return
        // Err so load_layered's warn-and-default path fires instead of silently
        // running on defaults with no signal to the user.
        let s = match read_tolerant_config_source(&file) {
            Ok(Some(s)) => s,
            Ok(None) => String::new(),
            Err(e) => return Err(e),
        };
        let _diagnostic_source = crate::config_diagnostics::source(&file, &s);
        let normalized = crate::config_compat::normalize(&s)?;
        for diagnostic in &normalized.diagnostics {
            config_warn(diagnostic);
        }
        let mut cfg: Config = toml::from_str(&normalized.body).map_err(|e| format!("{e}"))?;
        crate::instance::apply_resolved_channel_defaults_to_unset(
            &mut cfg,
            &crate::util::home(),
            &crate::util::xdg_state_home(),
            env.get("THEGN_CHANNEL").as_deref(),
            &normalized.body,
        );
        // The marker only ever lands on a parsed `[env.<name>]`, so a file
        // with none skips this second full parse of the body.
        if !cfg.env.is_empty() {
            #[cfg(test)]
            MODEL_CREDENTIALS_RAW_PARSES.with(|parses| parses.set(parses.get() + 1));
            if let Ok(raw) = toml::from_str::<serde_json::Value>(&normalized.body) {
                crate::config_env_tables::mark_model_credentials_explicit(&mut cfg, &raw);
            }
        }
        for diagnostic in crate::config_duration::errors_for_base(&cfg, &normalized.body) {
            config_warn(&format!(
                "{diagnostic}; retaining configuration; affected runtime policy will cap or quarantine this value"
            ));
        }

        // Retired top-level sections: the AI layer ([llm_proxy], the LLM proxy
        // + agent control plane, removed before the public alpha) and the
        // Observe app tab ([observe]). A leftover section is harmless
        // (tolerant deser drops unknown keys) but worth one line of signal.
        //
        // ONCE per process, not once per load. `Config::load` runs on every
        // hydration round, so this fired 1,539 times against 1,446 model
        // hydrations in a single session — a static fact about the file,
        // re-reported at ~0.25 Hz. Every one of those also landed in the
        // always-on WARN ring that backs crash reports, which is supposed to
        // cost nothing at idle. The `Once` also retires the second full
        // `toml::Value` parse of the same file, which existed only to test for
        // this one key.
        static LEGACY_KEYS_WARNED: std::sync::Once = std::sync::Once::new();
        LEGACY_KEYS_WARNED.call_once(|| {
            if let Ok(raw) = toml::from_str::<toml::Value>(&normalized.body) {
                for key in crate::config_validate::LEGACY_KEYS {
                    if raw.get(key).is_some() {
                        // THE-4024: a static fact about the file, not worth a
                        // line on every CLI invocation. `thegn config doctor`
                        // lists it per file until the section is removed;
                        // `THEGN_LOG=debug` shows it here.
                        tracing::debug!(
                            target: "thegn::config",
                            "[{key}] is no longer supported and is ignored \
                             (`thegn config doctor` lists it)"
                        );
                    }
                }
            }
        });

        // Instance overlay: the instance keys (ports, worktrees_dir, ...) win
        // over the shared base. An unreadable overlay warns and is skipped.
        if let Some(ofile) = &instance_overlay {
            match read_tolerant_config_source(ofile) {
                Ok(Some(os)) => {
                    // Scopes diagnostics to the overlay while it applies; keep
                    // the guard alive to the end of this arm.
                    let _overlay_source = crate::config_diagnostics::source(ofile, &os);
                    if let Err(e) = Self::apply_toml_overlay(&mut cfg, &os) {
                        config_warn(&format!("instance overlay {}: {e}", ofile.display()));
                    }
                }
                Ok(None) => {}
                Err(e) => config_warn(&format!("instance overlay {}: {e}", ofile.display())),
            }
        }

        // Profile overlay (H): a named profile's own `config.toml` (a full
        // Config-shaped overlay) merges over the shared base, from the REAL
        // config home — `XDG_CONFIG_HOME` is deliberately NOT rerooted, so the
        // shared base still loads while the profile refines it. Below env/`--set`.
        if let Some(pfile) = Self::profile_overlay_path(env) {
            // Only an absent profile file is optional. An existing one that
            // cannot be read (a directory, FIFO, oversized, EACCES, invalid
            // UTF-8) must say so rather than silently dropping the profile.
            let applied = match read_tolerant_config_source(&pfile) {
                Ok(Some(ps)) => {
                    let _profile_source = crate::config_diagnostics::source(&pfile, &ps);
                    Self::apply_toml_overlay(&mut cfg, &ps)
                }
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            };
            if let Err(e) = applied {
                config_warn(&format!("profile config {}: {e}", pfile.display()));
            }
        }

        let update_check_env = apply_env_duration_checked(&mut cfg, env);
        apply_generic_env(&mut cfg, env);

        // Apply dot-notation overrides
        for ov in cli_overrides {
            let Some((key, val)) = ov.split_once('=') else {
                if let Some(key) = Self::known_cli_override_key(ov) {
                    config_warn(&format!("--set {key}: expected key=value"));
                } else {
                    config_warn("--set: expected key=value");
                }
                continue;
            };
            if Self::apply_override_str(&mut cfg, key, val).is_err() {
                crate::config_diagnostics::warn_supplied(key, "override");
            }
        }
        if update_check_env == Some(false) {
            cfg.update.check = Some(false);
        }

        if let Some(warning) = cfg.sandbox.warm_direnv.deprecation_warning() {
            config_warn(warning);
        }

        cfg.post_process();
        Ok(cfg)
    }

    /// Legacy tolerant loader retained for existing non-authority callers.
    /// New admission code deliberately never calls this default-recovery path.
    pub fn load_layered(
        env: &dyn EnvSource,
        cli_overrides: &[String],
        path: Option<PathBuf>,
    ) -> Self {
        match Self::try_load_layered(env, cli_overrides, path) {
            Ok(cfg) => cfg,
            Err(e) => {
                config_warn(&format!("parse error: {e}; using defaults"));
                let mut cfg = Config::default();
                crate::instance::apply_resolved_channel_defaults(
                    &mut cfg,
                    &crate::util::home(),
                    &crate::util::xdg_state_home(),
                    env.get("THEGN_CHANNEL").as_deref(),
                );
                let update_check_env = apply_env_duration_checked(&mut cfg, env);
                apply_generic_env(&mut cfg, env);
                for ov in cli_overrides {
                    let Some((key, val)) = ov.split_once('=') else {
                        if let Some(key) = Self::known_cli_override_key(ov) {
                            config_warn(&format!("--set {key}: expected key=value"));
                        } else {
                            config_warn("--set: expected key=value");
                        }
                        continue;
                    };
                    let _ = Self::apply_override_str(&mut cfg, key, val); // best-effort: the parse-error path was already surfaced via config_warn; overrides still apply so env/THEGN_* win
                }
                if update_check_env == Some(false) {
                    cfg.update.check = Some(false);
                }
                if let Some(warning) = cfg.sandbox.warm_direnv.deprecation_warning() {
                    config_warn(warning);
                }
                cfg.post_process();
                cfg
            }
        }
    }

    /// The active named profile's config-overlay file
    /// (`<real XDG_CONFIG_HOME>/thegn/profiles/<name>/config.toml`), or `None`
    /// for the default profile. Uses `thegn_config_dir()` (the shared config
    /// home is never rerooted; `THEGN_CONFIG_DIR` moves the whole directory,
    /// profiles included, for a second instance).
    pub(crate) fn profile_overlay_path(env: &dyn EnvSource) -> Option<PathBuf> {
        let name = crate::profile::normalize_name(&env.get("THEGN_PROFILE").unwrap_or_default());
        (name != "default").then(|| {
            util::thegn_config_dir()
                .join("profiles")
                .join(name)
                .join("config.toml")
        })
    }

    /// Deep-merge a TOML overlay string over `cfg` (overlay wins per-key; base
    /// keys the overlay omits are preserved). The mechanism behind the profile
    /// (and later subprofile) full overlays. Pure + unit-tested.
    pub fn apply_toml_overlay(cfg: &mut Config, toml_str: &str) -> Result<(), String> {
        let _diagnostic_source = crate::config_diagnostics::source("overlay", toml_str);
        let normalized = crate::config_compat::normalize(toml_str)?;
        for diagnostic in normalized.diagnostics {
            config_warn(&diagnostic);
        }
        let overlay: serde_json::Value =
            toml::from_str(&normalized.body).map_err(|e| format!("{e}"))?;
        apply_json_overlay(cfg, overlay)
    }

    /// Coerce a `--set KEY=VALUE` string to the JSON type the field expects.
    ///
    /// Bools and integers were already inferred; arrays and inline tables were
    /// not, so `apps.tab_order` needed a hand-written special case above and no
    /// other sequence-typed key could be set at all. TOML syntax is used for the
    /// bracketed forms because that is what the config file itself uses — a
    /// value the user can paste either way. A bare string still wins by default,
    /// so nothing that used to parse changes meaning.
    pub(crate) fn coerce_override_value(val: &str) -> serde_json::Value {
        let t = val.trim();
        let bracketed =
            (t.starts_with('[') && t.ends_with(']')) || (t.starts_with('{') && t.ends_with('}'));
        let quoted =
            (t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\''));
        if (bracketed || quoted)
            && let Ok(parsed) = toml::from_str::<serde_json::Value>(&format!("v = {t}"))
            && let Some(v) = parsed.get("v")
        {
            return v.clone();
        }
        if let Ok(b) = val.parse::<bool>() {
            return serde_json::Value::Bool(b);
        }
        if let Ok(n) = val.parse::<u64>() {
            return serde_json::Value::Number(n.into());
        }
        if let Ok(n) = val.parse::<i64>() {
            return serde_json::Value::Number(n.into());
        }
        if let Some(n) = val
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
        {
            return serde_json::Value::Number(n);
        }
        serde_json::Value::String(val.to_string())
    }

    /// `coerce_override_value` guided by the current config tree: a
    /// string-typed field keeps an unquoted `2024`/`true`/`1.5` as a string,
    /// including optional string fields whose current value is `None`.
    pub(crate) fn coerce_override_value_for(
        tree: &serde_json::Value,
        key: &str,
        val: &str,
    ) -> serde_json::Value {
        let value = Self::coerce_override_value(val);
        let parts: Vec<&str> = key.split('.').collect();
        let mut existing = tree;
        for part in &parts {
            let Some(next) = existing.get(*part) else {
                return value;
            };
            existing = next;
        }
        if matches!(existing, serde_json::Value::String(_))
            && matches!(
                value,
                serde_json::Value::Bool(_) | serde_json::Value::Number(_)
            )
        {
            return serde_json::Value::String(val.to_string());
        }
        if existing.is_null()
            && matches!(
                value,
                serde_json::Value::Bool(_) | serde_json::Value::Number(_)
            )
        {
            let mut candidate = tree.clone();
            let mut current = &mut candidate;
            for part in &parts[..parts.len().saturating_sub(1)] {
                let Some(next) = current.get_mut(*part) else {
                    return value;
                };
                current = next;
            }
            if let Some(leaf) = parts.last() {
                current[*leaf] = value.clone();
            }
            if !crate::config_validate::validate_config_layer_schema_value(&candidate)
                .0
                .is_empty()
            {
                return serde_json::Value::String(val.to_string());
            }
        }
        value
    }

    pub(crate) fn apply_override_str(cfg: &mut Config, key: &str, val: &str) -> Result<(), String> {
        let key = crate::config_compat::canonical_key(key);
        if key == "apps.tab_order" && !val.trim().starts_with('[') {
            cfg.apps.tab_order = val
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            return Ok(());
        }

        let explicit_model_credentials: Vec<String> = cfg
            .env
            .iter()
            .filter(|(_, env)| env.provider.model_credentials_is_explicit())
            .map(|(name, _)| name.clone())
            .collect();
        let mut tree = serde_json::to_value(&cfg).map_err(|e| e.to_string())?;

        let parts: Vec<&str> = key.split('.').collect();
        let value = Self::coerce_override_value_for(&tree, &key, val);
        let mut current = &mut tree;
        for (i, part) in parts.iter().enumerate() {
            if i == parts.len() - 1 {
                if !current.is_object() {
                    return Err(format!("Invalid path: {}", key));
                }
                if current.get(*part) != Some(&value) {
                    crate::config_duration::validate_override(&key, &value)?;
                }
                current[*part] = value.clone();
            } else {
                if !current.is_object() {
                    return Err(format!("Invalid path: {}", key));
                }
                let next = current.get_mut(*part);
                match next {
                    Some(val) => current = val,
                    None => return Err(format!("Invalid path: {}", key)),
                }
            }
        }

        let new_cfg: Config =
            serde_json::from_value(tree).map_err(|e| format!("Type error on {}: {}", key, e))?;
        // Reject a typo'd LEAF key: serde silently drops an unknown struct field,
        // so the override would vanish without a word. Re-serialize and confirm
        // the path survived the round-trip. A known leaf (including an optional
        // struct field like `theme.colors.bg1`) survives; a struct-field typo
        // does not. Intermediate segments were already validated against the
        // pre-image above.
        let check = serde_json::to_value(&new_cfg).map_err(|e| e.to_string())?;
        let mut cur = &check;
        for part in &parts {
            match cur.get(part) {
                Some(v) => cur = v,
                None => return Err(format!("Invalid path: {}", key)),
            }
        }
        // `value` is exactly what was written at the path above, so the
        // assigned side needs no copy of the whole pre-image tree.
        if !value.is_null() && cur.is_null() {
            return Err(format!(
                "Invalid value for {}: it cannot be represented by the config field",
                key
            ));
        }
        *cfg = new_cfg;
        for name in explicit_model_credentials {
            if let Some(env) = cfg.env.get_mut(&name) {
                env.provider.mark_model_credentials_explicit();
            }
        }
        if parts.len() == 4
            && parts[0] == "env"
            && parts[2] == "provider"
            && parts[3] == "model_credentials"
            && let Some(env) = cfg.env.get_mut(parts[1])
        {
            env.provider.mark_model_credentials_explicit();
        }
        Ok(())
    }

    /// Finish the runtime-shaped config after all trusted layers have merged.
    /// The admission boundary calls this exactly once; it remains crate-visible
    /// so legacy loaders and later host migration can share the same behavior.
    pub(crate) fn post_process(&mut self) {
        let paths = PathExpansionContext::captured();
        self.post_process_inner(true, &paths);
    }

    /// Install the process-wide runtime effects of an **already admitted**
    /// configuration: the `[remote]`/`[network]` tuning holders plus the
    /// advisory policy/command warnings the legacy loader emitted. Admission
    /// itself is side-effect-free, so a rejected candidate never reaches this;
    /// the host calls it exactly when it publishes a generation.
    pub fn install_admitted_runtime(&self) {
        crate::config_drawer::warn_policy_issues(self);
        self.remote.install();
        self.network.install();
        for diagnostic in crate::custom_cmd::validate_commands(&self.git_commands) {
            config_warn(&diagnostic);
        }
    }

    /// Normalize an admitted candidate without emitting diagnostics or
    /// installing process-global policy.  Admission calls this before its
    /// final checks; the legacy loader keeps the effectful wrapper above.
    pub(crate) fn post_process_pure(&mut self, paths: &PathExpansionContext) {
        self.post_process_inner(false, paths);
    }

    fn post_process_inner(&mut self, emit_runtime_effects: bool, paths: &PathExpansionContext) {
        if emit_runtime_effects {
            crate::config_drawer::warn_policy_issues(self);
        }
        crate::config_drawer::strip_agent_metadata(&mut self.agents);
        if emit_runtime_effects {
            // Install the resolved [remote] tuning into the process-global
            // holders (ssh keepalives / control-plane retry / heal cadence).
            self.remote.install();
            self.network.install(); // [network] → connectivity holder
        }
        if self.agents.is_empty() {
            self.agents = vec![
                NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "claude".into(),
                    command: "claude".into(),
                    hints: vec![],
                    provider: None,
                    harness: None,
                    resume: true,
                    route_via_proxy: false,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    drawer_scope: None,
                    drawer_cwd: None,
                },
                NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "shell".into(),
                    command: "__shell__".into(),
                    hints: vec![],
                    provider: None,
                    harness: None,
                    resume: false,
                    route_via_proxy: false,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    drawer_scope: None,
                    drawer_cwd: None,
                },
            ];
        }
        if self.tools.is_empty() {
            self.tools = vec![
                NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "lazygit".into(),
                    command: "lazygit".into(),
                    hints: vec![],
                    provider: None,
                    harness: None,
                    resume: false,
                    route_via_proxy: false,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    drawer_scope: None,
                    drawer_cwd: None,
                },
                NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "yazi".into(),
                    command: "yazi".into(),
                    hints: vec![],
                    provider: None,
                    harness: None,
                    resume: false,
                    route_via_proxy: false,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    drawer_scope: None,
                    drawer_cwd: None,
                },
                NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "editor".into(),
                    command: "${EDITOR:-vi} .".into(),
                    hints: vec![],
                    provider: None,
                    harness: None,
                    resume: false,
                    route_via_proxy: false,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    drawer_scope: None,
                    drawer_cwd: None,
                },
                NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "diff".into(),
                    command: "git diff".into(),
                    hints: vec![],
                    provider: None,
                    harness: None,
                    resume: false,
                    route_via_proxy: false,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    drawer_scope: None,
                    drawer_cwd: None,
                },
            ];
        }

        if emit_runtime_effects {
            for diagnostic in crate::custom_cmd::validate_commands(&self.git_commands) {
                config_warn(&diagnostic);
            }
        }
        for p in &mut self.pins {
            if let Some(cwd) = &p.cwd {
                p.cwd = Some(paths.expand_tilde(cwd));
            }
        }
        self.worktrees_dir = paths.expand_tilde(&self.worktrees_dir);
        self.workspaces_dir = paths.expand_tilde(&self.workspaces_dir);
        // An unset `repo_roots` stays empty: the picker scans nothing outside
        // repos the user opened explicitly until first-run setup records the
        // roots they chose (prefilled from `DEFAULT_REPO_ROOTS`).
        self.repo_roots = self
            .repo_roots
            .iter()
            .map(|r| paths.expand_tilde(r))
            .collect();
        // Capped as well as floored: the legacy loader retains an over-range
        // cadence (`1e300`, `inf`), which `Duration::from_secs_f64` panics on.
        self.metrics.interval_secs = self
            .metrics
            .interval_secs
            .max(1.0)
            .min(crate::time_policy::MAX_CADENCE_SECS as f64);
        self.metrics.timeout_ms = self.metrics.timeout_ms.clamp(100, 30_000);
        self.metrics.max_body_bytes = self.metrics.max_body_bytes.max(1);
        self.preview.normalize();
        // Drop unusable command collectors up front so the supervisor never has
        // to guess: a `kind = "command"` target with an empty/blank argv can
        // never run, and a `kind = "prometheus"` target with no URL can never be
        // scraped. Warn (visible in the log, like the unknown-widget warnings)
        // and remove, rather than parade a permanently-erroring target.
        self.metrics.targets.retain(|t| match t.kind {
            MetricsTargetKind::Command if t.command_argv().is_none() => {
                if emit_runtime_effects {
                    tracing::warn!(
                        target: "thegn::config",
                        name = %t.name,
                        "dropping metrics command collector with empty argv"
                    );
                }
                false
            }
            MetricsTargetKind::Prometheus if t.url.trim().is_empty() => {
                if emit_runtime_effects {
                    tracing::warn!(
                        target: "thegn::config",
                        name = %t.name,
                        "dropping prometheus metrics target with no url"
                    );
                }
                false
            }
            _ => true,
        });
        self.clipboard.normalize();
        // `chrono::format()` only fails when the DelayedFormat is Displayed —
        // which for these two is inside `masthead_widget` on the render path.
        // Reject a bad specifier here so a config typo can't panic the
        // compositor; fall back to the shipped default for that field alone.
        let bars_default = BarsConfig::default();
        for (label, fmt, fallback) in [
            (
                "bars.date_format",
                &mut self.bars.date_format,
                bars_default.date_format,
            ),
            (
                "bars.clock_format",
                &mut self.bars.clock_format,
                bars_default.clock_format,
            ),
        ] {
            if let Err(e) = validate_strftime(fmt) {
                if emit_runtime_effects {
                    config_warn(&format!("{label}: {e} — using {fallback:?}"));
                }
                *fmt = fallback;
            }
        }
        // World-clock rows share the existing minute-resolution calendar tick.
        // A malformed or seconds-bearing row format therefore inherits the
        // global calendar setting instead of reaching a stale or panicking
        // draw site. Strict validation still reports the exact row and cause.
        for (i, clock) in self.calendar.clocks.iter_mut().enumerate() {
            let problem = validate_strftime(&clock.format)
                .err()
                .or_else(|| {
                    strftime_seconds_directive(&clock.format).map(|directive| {
                        format!(
                            "{directive} renders seconds, which is not supported at the configured cadence"
                        )
                    })
                });
            if let Some(problem) = problem {
                if emit_runtime_effects {
                    config_warn(&format!(
                        "calendar.clocks[{i}].format: {problem} — using inherited calendar.time_format"
                    ));
                }
                clock.format.clear();
            }
        }
        // Bind each configured spelling to this generation's captured HOME.
        // Filesystem identities are captured by the host after pure admission.
        crate::workspace_overlay::normalize_repo_paths(&mut self.workspace, paths);
    }

    pub fn agent_command(&self, name: &str) -> Option<&str> {
        self.agents
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.command.as_str())
    }

    /// The name of the configured **default coding agent** — the first
    /// `[[agents]]` entry that is an actual agent (not the plain `shell`
    /// fallback, `__shell__`). This is what the issue-dispatch path launches
    /// instead of a hardcoded vendor, so an operator who sets `codex` first gets
    /// their agent. `None` when only the shell is configured.
    pub fn default_agent_name(&self) -> Option<&str> {
        self.agents
            .iter()
            .find(|a| a.name != "shell" && a.command.trim() != "__shell__")
            .map(|a| a.name.as_str())
    }

    pub fn tool_command(&self, name: &str) -> Option<&str> {
        self.tools
            .iter()
            .find(|t| t.name == name)
            .map(|t| t.command.as_str())
    }

    pub fn test_tasks(&self) -> Vec<&Task> {
        self.tasks
            .iter()
            .filter(|t| t.kind == TaskKind::Test)
            .collect()
    }

    /// The pin with the given name.
    pub fn pin(&self, name: &str) -> Option<&Pin> {
        self.pins.iter().find(|p| p.name == name)
    }

    /// The pin at 1-based position `idx` (the `Alt-1..9` mapping).
    pub fn pin_by_index(&self, idx: usize) -> Option<&Pin> {
        idx.checked_sub(1).and_then(|i| self.pins.get(i))
    }

    /// Pins visible in a workspace: global pins + workspace-scoped pins for that workspace.
    /// When `workspace` is `None`, returns only global pins.
    pub fn pins_for_workspace(&self, workspace: Option<&str>) -> Vec<&Pin> {
        self.pins
            .iter()
            .filter(|p| match p.scope {
                PinScope::Global => true,
                // No workspace (the home tab) shows only global pins; a
                // workspace pin never matches by a sentinel name such as "*".
                PinScope::Workspace => {
                    workspace.is_some_and(|ws| p.workspace.as_deref() == Some(ws))
                }
            })
            .collect()
    }

    /// The resource-monitor command for a stat segment: `cpu`/`mem` → the
    /// system monitor, `gpu` → the GPU monitor. Unknown kinds → `None`.
    pub fn monitor_command(&self, kind: &str) -> Option<&str> {
        match kind {
            "cpu" | "mem" => Some(self.monitor.system.as_str()),
            "gpu" => Some(self.monitor.gpu.as_str()),
            "loc" => None,
            _ => None,
        }
    }

    /// The active profile config, if `profile` names one in `[profiles]`.
    pub fn active_profile(&self) -> Option<&ProfileConfig> {
        if self.profile.is_empty() {
            None
        } else {
            self.profiles.get(&self.profile)
        }
    }

    /// The ordered keybind layer stack for a focused context, lowest precedence
    /// first: profile → global `[keybinds]` → central `[workspace.<slug>]` →
    /// repo-root `.thegn.*` overlay. The host applies each layer in turn so a
    /// more-specific binding wins. `repo_root`/`slug` are `None` outside a
    /// workspace (e.g. the home tab).
    pub fn effective_keybinds(
        &self,
        repo_root: Option<&std::path::Path>,
        slug: Option<&str>,
    ) -> Vec<KeybindConfig> {
        let (layers, warnings) = self.effective_keybinds_with_warnings(repo_root, slug);
        for warning in warnings {
            crate::msg::warn(&warning);
        }
        layers
    }

    /// The ordered keybind layers and warnings for rejected repo-overlay entries.
    /// The host uses the warnings to show an interactive status message while
    /// the ordinary `effective_keybinds` accessor keeps its diagnostic behavior.
    pub fn effective_keybinds_with_warnings(
        &self,
        repo_root: Option<&std::path::Path>,
        slug: Option<&str>,
    ) -> (Vec<KeybindConfig>, Vec<String>) {
        let mut layers = Vec::new();
        let mut warnings = Vec::new();
        if let Some(p) = self.active_profile() {
            layers.push(p.keybinds.clone());
        }
        layers.push(self.keybinds.clone());
        if let Some(ws) = slug.and_then(|slug| self.workspace_overlay_for_key(slug).overlay()) {
            layers.push(ws.keybinds.clone());
        }
        if let Some(root) = repo_root
            && let Some(overlay) = load_repo_overlay(root)
            && !overlay.keybinds.is_empty()
        {
            let (keybinds, rejected) = Self::sanitize_untrusted_repo_keybinds(overlay.keybinds);
            layers.push(keybinds);
            warnings = rejected;
        }
        (layers, warnings)
    }

    /// Repo keybinds are untrusted input. They may bind ordinary actions only
    /// to chords with a modified first stroke or a leader prefix followed by
    /// another stroke; sensitive actions are never accepted from a repo overlay.
    fn sanitize_untrusted_repo_keybinds(
        mut keybinds: KeybindConfig,
    ) -> (KeybindConfig, Vec<String>) {
        let mut warnings = Vec::new();
        let mut retain_safe = |entries: &mut BTreeMap<String, String>| {
            entries.retain(|id, chord| {
                let id = id.to_ascii_lowercase();
                let sensitive = id.starts_with("quit")
                    || id.starts_with("delete-")
                    || matches!(
                        id.as_str(),
                        "git-push"
                            | "push"
                            | "git-pull"
                            | "pull"
                            | "git-fetch"
                            | "fetch"
                            | "merge-drain"
                            | "integrate"
                            | "sweep-merged"
                            | "detach"
                            | "toggle-key-lock"
                            | "key-lock"
                            | "lock"
                            | "sync-panes"
                            | "toggle-sync-panes"
                            | "broadcast"
                            | "rollback"
                            | "discard-window"
                            | "share-worktree-port"
                            // Every spelling that ends a pane, tab, worktree
                            // or session: `close` and `close-tab` reach at
                            // least what `close-pane` does, and the native
                            // client resolves its own `gui-*` ids from this
                            // same layer.
                            | "close-pane"
                            | "close"
                            | "close-tab"
                            | "close-worktree"
                            | "unpin"
                            | "gui-kill-session"
                            | "gui-panel-discard"
                    );
                let tokens: Vec<_> = chord
                    .split(|c: char| c.is_whitespace() || c == '-')
                    .filter(|token| !token.is_empty())
                    .collect();
                let is_modifier = |token: &str| {
                    matches!(
                        token.to_ascii_lowercase().as_str(),
                        "ctrl"
                            | "control"
                            | "alt"
                            | "opt"
                            | "option"
                            | "super"
                            | "cmd"
                            | "mod"
                            | "win"
                            | "shift"
                    )
                };
                let first_stroke_safe = {
                    let mut index = 0;
                    let mut modified = false;
                    while tokens.get(index).is_some_and(|token| is_modifier(token)) {
                        modified = true;
                        index += 1;
                    }
                    match tokens.get(index).map(|token| token.to_ascii_lowercase()) {
                        Some(token) if token == "leader" || token == "space" => {
                            // A leader is a prefix only when another key follows.
                            modified || tokens.get(index + 1).is_some()
                        }
                        Some(_) => modified,
                        None => false,
                    }
                };
                let safe = !sensitive && first_stroke_safe;
                if !safe {
                    warnings.push(format!(
                        "ignoring unsafe keybind from repo overlay: {id} = {chord:?}"
                    ));
                }
                safe
            });
        };

        retain_safe(&mut keybinds.normal);
        retain_safe(&mut keybinds.vim_normal);
        retain_safe(&mut keybinds.vim_insert);
        retain_safe(&mut keybinds.emacs);
        (keybinds, warnings)
    }

    /// The effective notification config: the global `[notifications]` with the
    /// active profile's `[profiles.<p>.notifications]` overlay applied on top,
    /// then a repo-root `.thegn.*` overlay when a worktree is in scope. Follows
    /// the same precedence as [`Self::effective_keybinds`] / [`Self::repo_sandbox`].
    /// `repo_root` is `None` outside a workspace (e.g. the home tab).
    pub fn effective_notifications(
        &self,
        repo_root: Option<&std::path::Path>,
    ) -> NotificationsConfig {
        let mut n = self.notifications.clone();
        if let Some(p) = self.active_profile() {
            p.notifications.clone().apply(&mut n);
        }
        if let Some(root) = repo_root
            && let Some(mut overlay) = load_repo_overlay(root)
            && !overlay.notifications.is_empty()
        {
            // A repo's `.thegn.*` is UNTRUSTED. A hostile overlay must not be
            // able to supply executable commands or host paths that reach the
            // playback worker merely on opening the repo.
            if let Some(s) = overlay.notifications.sound.as_mut() {
                if s.mode == SoundMode::Command {
                    s.mode = SoundMode::Bell;
                }
                s.pack.clear();
                s.per_kind.clear();
                s.command.clear();
                s.per_priority.clear();
                s.chime_file.clear();
            }
            // Rule sound overrides retain a legacy shell-command escape hatch.
            // Keep only the non-executable aliases from an untrusted repo
            // overlay; arbitrary values must not reach `sh -c`.
            if let Some(rules) = overlay.notifications.rules.as_mut() {
                for rule in rules.iter_mut() {
                    if let Some(sound) = rule.sound.as_deref()
                        && !matches!(
                            sound.trim().to_ascii_lowercase().as_str(),
                            "" | "off" | "none" | "silent" | "bell" | "beep" | "terminal"
                        )
                    {
                        rule.sound = None;
                    }
                }
            }
            overlay.notifications.apply(&mut n);
        }
        n
    }

    /// Trusted automation config: global rules plus the active named profile.
    /// Repo-root `.thegn.*` files are never consulted by this path.
    pub fn effective_automations(&self) -> AutomationsConfig {
        let mut automations = self.automations.clone();
        if let Some(profile) = self.active_profile() {
            profile.automations.clone().apply(&mut automations);
        }
        automations
    }

    /// Warn when an untrusted repo overlay tries to install automation rules.
    /// The raw top-level table is inspected separately because
    /// the internal repo-config representation intentionally has no
    /// `automations` field, ensuring rule content can never enter effective
    /// config even after detection.
    pub fn repo_automation_warnings(&self, repo_root: &std::path::Path) -> Vec<String> {
        let Some(path) = repo_overlay_with_automations(repo_root) else {
            return Vec::new();
        };
        vec![format!(
            "ignoring automations in {}: automation rules are global/profile config only \
             (a repo .thegn.* overlay cannot install persistent actions)",
            path.display()
        )]
    }

    /// Warnings for any `kind = "command"` metrics collector a repo-root
    /// `.thegn.*` overlay tries to define. Command collectors are global config
    /// only (executing a repo-supplied argv on open would be RCE), so these are
    /// rejected — never merged into the scraper — and the host surfaces the
    /// warning. Empty (the common case) when there is no overlay, no `[metrics]`
    /// in it, or only prometheus targets.
    pub fn repo_command_collector_warnings(&self, repo_root: &std::path::Path) -> Vec<String> {
        match load_repo_overlay(repo_root) {
            Some(overlay) => reject_overlay_command_collectors(&overlay.metrics.targets),
            None => Vec::new(),
        }
    }

    /// The effective `[issues]` config for a worktree's repo: the global
    /// `[issues]` with a repo-root `.thegn.*` `[issues]` overlay applied on
    /// top, so each repo's "My Work" feed can pin its Linear team / Jira project
    /// (GitHub is auto-scoped to the repo's remote). `repo_root` is `None`
    /// outside a workspace, in which case the global config is returned verbatim.
    pub fn repo_issues(&self, repo_root: Option<&std::path::Path>) -> IssuesConfig {
        match repo_root {
            Some(root) => {
                let overlay = load_repo_overlay(root).map(|overlay| overlay.issues);
                self.repo_issues_with_overlay(root, overlay)
            }
            None => self.issues.clone(),
        }
    }

    /// [`Self::repo_issues`] for an overlay the caller already loaded, so one
    /// resolution reads and parses the repo's `.thegn.*` file once.
    fn repo_issues_with_overlay(
        &self,
        root: &std::path::Path,
        overlay: Option<crate::config_issues::IssuesOverlay>,
    ) -> IssuesConfig {
        let mut issues = self.issues.clone();
        if let Some(overlay) = overlay
            && !overlay.is_empty()
        {
            let refused = overlay.apply(&mut issues);
            crate::config_issues::warn_refusals_once(root, &refused);
        }
        issues
    }

    /// Whether this repo supplies an explicit tracker scope, which takes
    /// precedence over scope inferred from branch and issue-link history.
    pub fn repo_has_explicit_issue_scope(&self, repo_root: &std::path::Path) -> bool {
        // One overlay read answers both halves of the question.
        let Some(overlay) = load_repo_overlay(repo_root) else {
            return false;
        };
        overlay.issues.accounts.is_some()
            || overlay.issues.providers.is_some()
            || !self
                .explicit_issue_scope_accounts(repo_root, overlay.issues)
                .is_empty()
    }

    /// Whether the repo overlay explicitly selects providers or accounts.
    pub fn repo_has_explicit_issue_selection(&self, repo_root: &std::path::Path) -> bool {
        load_repo_overlay(repo_root).is_some_and(|overlay| {
            overlay.issues.accounts.is_some() || overlay.issues.providers.is_some()
        })
    }

    /// Account names where an overlay pin survived the same restrict-only
    /// resolution used by `repo_issues`.
    pub fn repo_explicit_issue_scope_accounts(
        &self,
        repo_root: &std::path::Path,
    ) -> std::collections::HashSet<String> {
        let Some(overlay) = load_repo_overlay(repo_root) else {
            return std::collections::HashSet::new();
        };
        self.explicit_issue_scope_accounts(repo_root, overlay.issues)
    }

    /// [`Self::repo_explicit_issue_scope_accounts`] for an overlay the caller
    /// already loaded. Resolving the effective accounts reuses that overlay
    /// instead of reading the repo file a second time.
    fn explicit_issue_scope_accounts(
        &self,
        repo_root: &std::path::Path,
        scope: crate::config_issues::IssuesOverlay,
    ) -> std::collections::HashSet<String> {
        let effective = self.repo_issues_with_overlay(repo_root, Some(scope.clone()));
        effective
            .active_accounts()
            .into_iter()
            .filter(|account| match account.provider {
                crate::config_issues::IssueProviderKind::Linear => scope
                    .linear
                    .team_id
                    .as_ref()
                    .is_some_and(|pin| &account.team_id == pin),
                crate::config_issues::IssueProviderKind::Jira => scope
                    .jira
                    .project_key
                    .as_ref()
                    .is_some_and(|pin| &account.project_key == pin),
                crate::config_issues::IssueProviderKind::Kaneo => {
                    scope
                        .kaneo
                        .project_id
                        .as_ref()
                        .is_some_and(|pin| &account.project_id == pin)
                        || scope
                            .kaneo
                            .workspace_id
                            .as_ref()
                            .is_some_and(|pin| &account.workspace_id == pin)
                }
                _ => false,
            })
            .map(|account| account.name)
            .collect()
    }

    /// The effective sandbox config for a worktree's repo: global `[sandbox]` +
    /// profile overlay, with the repo `.thegn.*` overlay **clamped** and
    /// `[workspace.<slug>]` mounts extended. Fail-closed (gated requests denied);
    /// see [`crate::config_resolve`] / [`Config::repo_sandbox_resolved`].
    pub fn repo_sandbox(&self, repo_root: &std::path::Path) -> SandboxConfig {
        crate::config_resolve::resolve_repo_sandbox(
            self,
            repo_root,
            &crate::config_resolve::Approvals::deny_all(),
        )
        .sandbox
    }

    /// Like [`Config::repo_sandbox`] but honours `approvals` (trust-on-first-use)
    /// and returns the full [`crate::config_resolve::ResolvedRepoSandbox`] with
    /// clamp denials + pending gated requests for the host to surface.
    pub fn repo_sandbox_resolved(
        &self,
        repo_root: &std::path::Path,
        approvals: &crate::config_resolve::Approvals,
    ) -> crate::config_resolve::ResolvedRepoSandbox {
        crate::config_resolve::resolve_repo_sandbox(self, repo_root, approvals)
    }

    /// The effective `[merge_queue]` for a repo: the global table with the
    /// `[workspace.<slug>] merge_queue` overlay applied on top.
    ///
    /// Every repo-scoped merge-queue consumer MUST go through here rather than
    /// reading `Config::merge_queue` directly, or the per-repo layer silently
    /// does nothing on that path. `repo_root` identifies the repo; the slug is
    /// derived the same way `[workspace.<slug>]`'s other keys are.
    ///
    /// A refused (ambiguous) overlay applies nothing AND disables the queue and
    /// auto-land for this repo: the user configured *some* per-repo policy, and
    /// silently running the weaker global gate instead would be a downgrade.
    /// Manual entry points must additionally check
    /// [`Self::workspace_overlay_refusal`] and bail.
    pub fn repo_merge_queue(&self, repo_root: &Path) -> MergeQueueConfig {
        let mut mq = self.merge_queue.clone();
        match self.workspace_overlay(repo_root) {
            crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. }
                if !overlay.merge_queue.is_empty() =>
            {
                overlay.merge_queue.clone().apply(&mut mq);
            }
            crate::workspace_overlay::WorkspaceOverlay::Refused(_) => {
                mq.enabled = false;
                mq.auto_land = false;
                // Keep landed worktrees: the refused block may have said so.
                mq.on_landed = OnLanded::Off;
            }
            _ => {}
        }
        mq.heavy_gate = (&self.sandbox.limits).into();
        mq
    }

    /// Effective merge strategies for a repository, with its trusted workspace
    /// rules overriding profile-wide rules of the same path pattern.
    pub fn repo_merge(&self, repo_root: &Path) -> crate::config_merge::MergeConfig {
        let mut merge = self.merge.clone();
        if let crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. } =
            self.workspace_overlay(repo_root)
        {
            overlay.merge.clone().apply(&mut merge);
        }
        merge
    }

    /// The trusted `[workspace.<key>]` overlay for a repository ROOT — the
    /// single selector every repo-scoped consumer uses (THE-515). Authority
    /// requires an explicit `repo_path`; an unbound legacy basename key is
    /// refused. Pass the repository's main checkout, never a linked worktree
    /// path.
    ///
    /// Pure: no filesystem access, so it is safe on the UI event loop. A
    /// `repo_path` spelled through a symlink matches by the canonical
    /// identity resolved at config admission.
    pub fn workspace_overlay(
        &self,
        repo_root: &Path,
    ) -> crate::workspace_overlay::WorkspaceOverlay<'_> {
        if self.workspace.is_empty() {
            return crate::workspace_overlay::WorkspaceOverlay::Unconfigured;
        }
        crate::workspace_overlay::resolve_for_root(
            &self.workspace,
            repo_root,
            crate::workspace_overlay::lexical_same_path,
        )
    }

    /// The trusted overlay for an already-derived legacy key (a tab/workspace
    /// slug). Bound blocks are never selected by key because this caller cannot
    /// prove which checkout the key represents.
    pub fn workspace_overlay_for_key(
        &self,
        key: &str,
    ) -> crate::workspace_overlay::WorkspaceOverlay<'_> {
        crate::workspace_overlay::resolve(&self.workspace, Some(key))
    }

    /// The trusted overlay for a TAB-namespace slug (`repo_slugs`, the key the
    /// account / env-bundle consumers still carry until the RepositoryId
    /// binding lands).
    ///
    /// The slug itself is never the key: the registry maps it to the
    /// repository path it was issued for, and the overlay is selected by an
    /// explicit path binding first, then that path's own legacy key — so the
    /// `repo` fallback and `-N` collision suffixes never select a block that
    /// merely shares their spelling, and a `-2` tab of a correctly configured
    /// repo still gets its own block. The
    /// registry is a cache (stale rows, several spellings of one checkout), so
    /// it is used only to REFUSE, and only when another row is a separate live
    /// main checkout (filesystem identity, not path) deriving the same key. An
    /// unregistered slug, an unreadable registry and a repository whose name
    /// has no slug all select nothing rather than guessing from spelling.
    pub fn workspace_overlay_for_tab_slug(
        &self,
        db: &crate::db::Db,
        slug: &str,
    ) -> crate::workspace_overlay::WorkspaceOverlay<'_> {
        use crate::store::WorkspaceStore;
        use crate::workspace_overlay::{OverlayRefusal, WorkspaceOverlay};

        if self.workspace.is_empty() {
            return WorkspaceOverlay::Unconfigured;
        }
        // A registry read failure (a busy SQLite, a locked cache) is transient
        // and proves nothing about ambiguity: apply no block rather than
        // refusing a launch over it. An unregistered slug likewise selects
        // nothing — the slug's spelling is not a key.
        let Ok(rows) = db.repo_slug_rows() else {
            return WorkspaceOverlay::Unconfigured;
        };
        let Some(path) = crate::workspace_overlay::registered_path(slug, &rows) else {
            return WorkspaceOverlay::Unconfigured;
        };
        // Registry paths are UTF-8 strings and some producers have historically
        // stored `Path::to_string_lossy()` output. U+FFFD may therefore stand in
        // for distinct non-UTF-8 paths; don't let that spelling select a trusted
        // overlay (including an explicit path binding).
        if path.contains('\u{fffd}') {
            let key =
                crate::workspace_overlay::legacy_key_for_root(Path::new(path)).unwrap_or_default();
            return WorkspaceOverlay::Refused(OverlayRefusal::LossyRepositoryPath {
                key,
                repo_path: path.to_string(),
            });
        }
        // Every bound block is compared against the same registered root, so
        // probe that root at most once instead of once per block; a root that
        // is not a live main checkout can match nothing, so the block's own
        // probe is skipped too. Still lazy: no bound block, no stat.
        let root_identity = std::cell::OnceCell::new();
        let same = |bound: &Path, root: &Path| {
            if crate::workspace_overlay::lexical_same_path(bound, root) {
                return true;
            }
            let Some(root_identity) =
                root_identity.get_or_init(|| root.to_str().and_then(live_main_checkout))
            else {
                return false;
            };
            bound
                .to_str()
                .and_then(live_main_checkout)
                .is_some_and(|bound_identity| &bound_identity == root_identity)
        };
        let base =
            crate::workspace_overlay::resolve_for_root(&self.workspace, Path::new(path), same);
        if let WorkspaceOverlay::Selected { overlay, .. } = &base
            && overlay.repo_path.is_some()
        {
            return base;
        }
        let WorkspaceOverlay::Selected { key, .. } = &base else {
            return base;
        };
        let duplicates =
            crate::workspace_overlay::live_duplicates(key, path, &rows, live_main_checkout);
        if duplicates.is_empty() {
            return base;
        }
        let mut repositories = duplicates;
        repositories.push(path.to_string());
        repositories.sort();
        WorkspaceOverlay::Refused(OverlayRefusal::AmbiguousRepositories {
            key: key.to_string(),
            repositories,
        })
    }

    /// The refusal for a repository's trusted overlay, if selection is
    /// ambiguous. Effectful manual entry points (`thegn land`, `thegn
    /// integrate`, lifecycle hooks) bail on `Some`.
    pub fn workspace_overlay_refusal(
        &self,
        repo_root: &Path,
    ) -> Option<crate::workspace_overlay::OverlayRefusal> {
        self.workspace_overlay(repo_root).refusal().cloned()
    }

    /// The effective `[git]` for a repo: the global table with that repo's
    /// `[workspace.<slug>.git]` overlay applied. Same shape as
    /// [`Self::repo_merge_queue`] — every repo-scoped `[git]` consumer (signing,
    /// `auto_fetch`, `structural_diff`) MUST go through here so the per-repo
    /// layer takes effect on that path.
    pub fn repo_git(&self, repo_root: &Path) -> GitConfig {
        let mut git = self.git.clone();
        match self.workspace_overlay(repo_root) {
            crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. }
                if !overlay.git.is_empty() =>
            {
                overlay.git.clone().apply(&mut git);
            }
            // Fail closed (THE-515): the refused block may have TIGHTENED
            // git (submodules off, merge guard on, signing kept), so falling
            // back to the global table could loosen it. Clamp every
            // security-relevant knob to its strictest value instead;
            // presentation knobs (backend, structural_diff) stay global.
            crate::workspace_overlay::WorkspaceOverlay::Refused(_) => {
                git.submodules = crate::config_git::SubmoduleMode::Off;
                git.merge_guard = true;
                git.override_gpg = false;
                git.auto_fetch = false;
                git.auto_fetch_colocated = false;
            }
            _ => {}
        }
        git
    }

    /// `[pr_queue]` resolved for a repo: the global table with that repo's
    /// `[workspace.<slug>.pr_queue]` overlay applied. Same shape as
    /// [`Self::repo_merge_queue`].
    pub fn repo_pr_queue(&self, repo_root: &Path) -> PrQueueConfig {
        let mut pq = self.pr_queue.clone();
        match self.workspace_overlay(repo_root) {
            crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. }
                if !overlay.pr_queue.is_empty() =>
            {
                overlay.pr_queue.clone().apply(&mut pq);
            }
            // Fail closed: no supervisor under the weaker global policy.
            crate::workspace_overlay::WorkspaceOverlay::Refused(_) => pq.enabled = false,
            _ => {}
        }
        pq
    }

    /// The effective CI config for a repo: global `[ci]`, with only the
    /// trusted workspace autofix mode overlaid. Untrusted repo files cannot
    /// enable or widen this policy.
    pub fn repo_ci(&self, repo_root: &Path) -> CiConfig {
        let mut ci = self.ci.clone();
        match self.workspace_overlay(repo_root) {
            crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. } => {
                overlay.ci.apply(&mut ci.autofix);
            }
            // Fail closed: an ambiguous overlay never lets autofix act.
            crate::workspace_overlay::WorkspaceOverlay::Refused(_) => {
                ci.autofix.mode = crate::config_ci::CiAutofixMode::Off;
            }
            crate::workspace_overlay::WorkspaceOverlay::Unconfigured => {}
        }
        ci
    }

    /// Effective issue-autopilot policy for a repo.  A repo-root overlay is
    /// deliberately not consulted: enabling a process/forge supervisor is a
    /// trusted user choice, not repository-controlled configuration.
    pub fn repo_autopilot(&self, repo_root: &Path) -> AutopilotConfig {
        let mut policy = self.autopilot.clone();
        match self.workspace_overlay(repo_root) {
            crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. }
                if !overlay.autopilot.is_empty() =>
            {
                overlay.autopilot.clone().apply(&mut policy);
            }
            // Fail closed: no issue supervisor under the global policy.
            crate::workspace_overlay::WorkspaceOverlay::Refused(_) => policy.enabled = false,
            _ => {}
        }
        policy
    }

    /// The effective build/test runner for a repo: the trusted project
    /// binding (`[workspace.<slug>.jobs] runner`) over the global `[jobs]
    /// runner`. A repo-root overlay is never consulted, and an ambiguous
    /// project block fails closed (no runner, not the global one).
    pub fn repo_job_runner(&self, repo_root: &Path) -> RunnerChoice {
        match self.workspace_overlay(repo_root) {
            crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. } => {
                if let Some(name) = overlay.jobs.runner.as_deref().map(str::trim)
                    && !name.is_empty()
                {
                    return RunnerChoice {
                        env: name.to_owned(),
                        source: RunnerSource::Project,
                    };
                }
            }
            crate::workspace_overlay::WorkspaceOverlay::Refused(why) => {
                return RunnerChoice {
                    env: String::new(),
                    source: RunnerSource::Refused(why.to_string()),
                };
            }
            crate::workspace_overlay::WorkspaceOverlay::Unconfigured => {}
        }
        let global = self.jobs.runner.trim();
        if global.is_empty() {
            RunnerChoice {
                env: String::new(),
                source: RunnerSource::Unset,
            }
        } else {
            RunnerChoice {
                env: global.to_owned(),
                source: RunnerSource::Global,
            }
        }
    }

    /// Whether this project's qualified build/test commands are routed
    /// automatically (`[workspace.<slug>.jobs] route = "auto"`). Opt-in per
    /// trusted project block only: a repo overlay, an unconfigured project and
    /// an ambiguous block are all [`RouteMode::Off`].
    pub fn repo_job_route(&self, repo_root: &Path) -> RouteMode {
        match self.workspace_overlay(repo_root) {
            crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. } => overlay
                .jobs
                .route
                .as_deref()
                .and_then(RouteMode::parse)
                .unwrap_or_default(),
            _ => RouteMode::Off,
        }
    }

    /// The name of the env a repo's `.thegn.*` overlay selects (`env = "…"`),
    /// or empty. The repo-level layer of env selection.
    pub fn repo_env_name(&self, repo_root: &Path) -> String {
        load_repo_overlay(repo_root)
            .map(|r| r.env.trim().to_string())
            .unwrap_or_default()
    }

    /// The repo's explicit devcontainer variant selector, if any.
    pub fn repo_devcontainer_selector(&self, repo_root: &Path) -> String {
        load_repo_overlay(repo_root)
            .map(|r| r.devcontainer.trim().to_string())
            .unwrap_or_default()
    }

    /// Resolve the full execution [`Environment`] for a worktree.
    ///
    /// Env-name precedence (most specific wins): `selected` (the DB worktree/
    /// workspace `env_name`, or a launch flag) → the repo `.thegn.*` `env =`
    /// → the global `[sandbox] default_env` → the implicit `"default"`.
    ///
    /// The `"default"` env (and any unknown name) reproduces today's behavior
    /// exactly: the base `[sandbox]` (+ profile + repo overlay + workspace
    /// mounts) with a placement derived from `[sandbox.remote]` + the `GitLoc`.
    /// A named env overlays its `[env.<name>] sandbox` onto that base and builds
    /// its placement from `[env.<name>.{ssh,k8s,provider}]`.
    pub fn resolve_env(
        &self,
        repo_root: &Path,
        loc: &GitLoc,
        worktree: &Path,
        selected: &crate::sandbox_pin::EnvSelection,
    ) -> Environment {
        crate::config_resolve::resolve_environment(
            self,
            repo_root,
            loc,
            worktree,
            selected,
            &crate::config_resolve::Approvals::deny_all(),
        )
        .0
    }

    /// Loop-safe environment resolution that never probes Git for a branch
    /// answer. A cold linked-checkout answer is treated as a feature branch.
    pub fn resolve_env_loop_safe(
        &self,
        repo_root: &Path,
        loc: &GitLoc,
        worktree: &Path,
        selected: &crate::sandbox_pin::EnvSelection,
    ) -> Environment {
        crate::config_resolve::resolve_environment_loop_safe(
            self,
            repo_root,
            loc,
            worktree,
            selected,
            &crate::config_resolve::Approvals::deny_all(),
        )
        .0
    }

    /// Like [`Config::resolve_env`] but honours `approvals` and also returns the
    /// [`crate::config_resolve::ResolvedRepoSandbox`] (denials + pending) for a
    /// launch path to surface.
    pub fn resolve_env_with(
        &self,
        repo_root: &Path,
        loc: &GitLoc,
        worktree: &Path,
        selected: &crate::sandbox_pin::EnvSelection,
        approvals: &crate::config_resolve::Approvals,
    ) -> (Environment, crate::config_resolve::ResolvedRepoSandbox) {
        crate::config_resolve::resolve_environment(
            self, repo_root, loc, worktree, selected, approvals,
        )
    }

    /// Effective failover mode for `env_name`: the env's `[env.<name>] failover`
    /// override if set, else the (repo-overlaid) global `[sandbox] failover`.
    pub fn env_failover_mode(&self, repo_root: &Path, env_name: &str) -> FailoverMode {
        if let Some(envc) = self.env.get(env_name)
            && let Some(f) = envc.failover
        {
            return f;
        }
        self.repo_sandbox(repo_root).failover
    }

    /// The accent as a truecolor "R;G;B" fragment; invalid hex falls back to
    /// the default teal.
    pub fn accent_rgb(&self) -> String {
        parse_hex_rgb(&self.theme.accent).unwrap_or_else(|| crate::theme::HUE_TEAL.to_string())
    }

    /// The accent as "#rrggbb" (validated; falls back to the default teal).
    pub fn accent_hex(&self) -> String {
        // Rebuild from the parsed channels: the raw spelling may be the `#rgb`
        // shorthand or carry whitespace, neither of which is the `#rrggbb`
        // consumers (the generated yazi theme) are promised.
        crate::theme_resolve::normalize_hex(&self.theme.accent).unwrap_or_else(|| "#6ee7d8".into())
    }

    /// Resolve the full chrome palette: built-in defaults overlaid with any
    /// `[theme]` / `[theme.colors]` overrides. Invalid hex keeps the default.
    pub fn palette(&self) -> crate::theme::Palette {
        self.palette_with_preset(&self.theme.preset)
    }

    /// The palette for a named preset with this config's `[theme.colors]` /
    /// `[theme.hues]` + accent/focus overrides applied — the live theme-cycle
    /// uses this. Extension tokens a legacy preset leaves empty are derived
    /// last, so derivations follow any user-overridden base colors.
    pub fn palette_with_preset(&self, preset: &str) -> crate::theme::Palette {
        self.palette_with_user_themes(preset, &[])
    }

    /// Resolve a named built-in or loaded user theme, then apply this config's
    /// overrides. Built-in names take precedence over user-theme collisions.
    pub fn palette_with_user_themes(
        &self,
        preset: &str,
        user_themes: &[crate::theme_user::UserTheme],
    ) -> crate::theme::Palette {
        crate::theme_resolve::palette_with_catalog(
            preset,
            user_themes,
            &self.theme.colors,
            &self.theme.hues,
            &self.theme.accent,
            &self.theme.focus_border,
        )
    }

    /// Look up a dotted config key as a bare string (for `config get` and the
    /// plugin feed). `None` for an unknown key.
    pub fn get_dotted(&self, key: &str) -> Option<String> {
        let key = crate::config_compat::canonical_key(key);
        Some(match key.as_str() {
            "worktrees_dir" => self.worktrees_dir.clone(),
            "projects_dir" => self.workspaces_dir.clone(),
            "base_branch" => self.base_branch.clone(),
            "branch_prefix" => self.branch_prefix.clone(),
            "default_folder" => self.default_folder.clone().unwrap_or_default(),
            "channel" => self.channel.map(|c| c.to_string()).unwrap_or_default(),
            "picker" => self.picker.to_string(),
            "worktree_mode" => self.worktree_mode.to_string(),
            "name_scheme" => self.name_scheme.to_string(),
            "auto_remove_worktree" => self.auto_remove_worktree.to_string(),
            "worktree.auto_suspend_secs" => self.worktree.auto_suspend_secs.to_string(),
            "confirm_delete" => self.confirm_delete.to_string(),
            "repo_scan_depth" => self.repo_scan_depth.to_string(),
            "repo_roots" => self.repo_roots.join("\n"),
            "theme.preset" => self.theme.preset.clone(),
            "theme.accent" => self.theme.accent.clone(),
            "theme.focus_border" => self.theme.focus_border.clone(),
            "theme.pane_padding" => self.theme.pane_padding.to_string(),
            "theme.undercurl" => self.theme.undercurl.to_string(),
            _ if key.starts_with("theme.colors.") => {
                let c = &self.theme.colors;
                let slot = match &key["theme.colors.".len()..] {
                    "bg0" => &c.bg0,
                    "bg1" => &c.bg1,
                    "panel" => &c.panel,
                    "panel_alt" => &c.panel_alt,
                    "panel2" => &c.panel2,
                    "raise" => &c.raise,
                    "border" => &c.border,
                    "text" => &c.text,
                    "dim" => &c.dim,
                    "faint" => &c.faint,
                    "ghost" => &c.ghost,
                    "ghost2" => &c.ghost2,
                    "ghost3" => &c.ghost3,
                    "shadow_bg" => &c.shadow_bg,
                    "shadow_fg" => &c.shadow_fg,
                    "chip_fg" => &c.chip_fg,
                    "activity_active" => &c.activity_active,
                    "activity_waiting" => &c.activity_waiting,
                    "activity_done" => &c.activity_done,
                    _ => return None,
                };
                slot.clone().unwrap_or_default()
            }
            _ if key.starts_with("theme.hues.") => {
                let h = &self.theme.hues;
                let slot = match &key["theme.hues.".len()..] {
                    "teal" => &h.teal,
                    "magenta" => &h.magenta,
                    "purple" => &h.purple,
                    "green" => &h.green,
                    "amber" => &h.amber,
                    "red" => &h.red,
                    "blue" => &h.blue,
                    "orange" => &h.orange,
                    _ => return None,
                };
                slot.clone().unwrap_or_default()
            }
            "pr.ttl_secs" => self.pr.ttl_secs.to_string(),
            "watch.pr_interval_secs" => self.watch.pr_interval_secs.to_string(),
            "metrics.interval_secs" => self.metrics.interval_secs.to_string(),
            "metrics.timeout_ms" => self.metrics.timeout_ms.to_string(),
            "metrics.max_body_bytes" => self.metrics.max_body_bytes.to_string(),
            "log.level" => self.log.level.to_string(),
            "log.file" => self.log.file.to_string(),
            "log.dir" => self.log.dir_path().to_string_lossy().into_owned(),
            "log.rotation_size_mb" => self.log.rotation_size_mb.to_string(),
            "log.max_files" => self.log.max_files.to_string(),
            "log.format" => self.log.format.to_string(),
            "sandbox.enabled" => self.sandbox.enabled.to_string(),
            "sandbox.backend" => self.sandbox.backend.to_string(),
            "sandbox.devcontainer" => self.sandbox.devcontainer.to_string(),
            "sandbox.image" => self.sandbox.image.clone(),
            "sandbox.network" => self.sandbox.network.to_string(),
            "sandbox.on_missing" => self.sandbox.on_missing.to_string(),
            "sandbox.remote.host" => self.sandbox.remote.host.clone(),
            "sandbox.remote.transport" => self.sandbox.remote.transport.to_string(),
            "sandbox.remote.mode" => self.sandbox.remote.mode.to_string(),
            // Anything not spelled out above resolves generically. The arms
            // exist only for keys whose SCALAR rendering differs from the JSON
            // one (`repo_roots` is newline-joined for shell consumption,
            // `log.dir` is the resolved path, enums render as their TOML
            // spelling). Everything else used to fall off the end and report
            // "unknown config key" — including every key under `[merge_queue]`,
            // `[ui]`, `[drawer]`, `[placement]`, … which made `config get`
            // unusable for the entire nested surface even though `config
            // explain` resolved the same dotted paths fine.
            _ => return self.value_at(&key).map(render_scalar),
        })
    }

    /// The raw JSON value at a dotted key, or `None` when the key doesn't exist.
    ///
    /// Distinguishes "absent" from "present but null", which a bare
    /// `Value::Null` cannot — `config get` needs that to keep reporting an
    /// unknown key as an error.
    pub fn value_at(&self, key: &str) -> Option<serde_json::Value> {
        let key = crate::config_compat::canonical_key(key);
        let ptr = crate::config_resolve::dotted_to_pointer(&key);
        let value = self.inspection_tree()?;
        if let Some(value) = value.pointer(&ptr) {
            return Some(value.clone());
        }

        // Empty maps and arrays may be omitted by serde's
        // `skip_serializing_if = "is_empty"`, even though they are valid
        // top-level settings with typed effective values. Use the schema to
        // distinguish those known unset keys from unknown keys.
        if key.contains('.') {
            return None;
        }
        let schema = schemars::schema_for!(Config);
        let property = schema.as_value().get("properties")?.get(&key)?;
        match property.get("type")?.as_str()? {
            "array" => Some(serde_json::Value::Array(Vec::new())),
            "object" => Some(serde_json::Value::Object(serde_json::Map::new())),
            _ => None,
        }
    }

    /// Serialize effective values used by config inspection and key completion.
    /// Placement preferences stay absent in the layer model until resolution,
    /// but inspection should expose the values a placement preset supplies.
    pub(crate) fn inspection_tree(&self) -> Option<serde_json::Value> {
        let mut value = serde_json::to_value(self).ok()?;
        let mut placement = self.placement.clone();
        placement.preset.expand_into(&mut placement);
        let preferences = value.get_mut("placement")?.as_object_mut()?;
        preferences.insert(
            "mode".to_string(),
            serde_json::Value::String(placement.mode.unwrap_or_default().as_str().to_string()),
        );
        preferences.insert(
            "pack_strategy".to_string(),
            serde_json::Value::String(
                placement
                    .pack_strategy
                    .unwrap_or_default()
                    .as_str()
                    .to_string(),
            ),
        );
        preferences.insert(
            "on_exhaustion".to_string(),
            serde_json::Value::String(
                placement
                    .on_exhaustion
                    .unwrap_or_default()
                    .as_str()
                    .to_string(),
            ),
        );
        Some(value)
    }
}

/// Read a tolerant configuration source with the same source-size ceiling as
/// strict admission. The metadata check happens before opening, so FIFOs,
/// devices, sockets, and directories are refused without entering a blocking
/// read. Reading through `take(limit + 1)` also catches a file that grows after
/// its metadata was observed.
fn read_tolerant_config_source(path: &Path) -> Result<Option<String>, String> {
    use std::io::Read;

    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    if !metadata.file_type().is_file() {
        let kind = util::config_source_kind(&metadata);
        return Err(format!(
            "config source is {kind}, not a regular file: {}",
            path.display()
        ));
    }

    let limit = crate::config_budget::MAX_SOURCE_BYTES;
    if metadata.len() > limit as u64 {
        return Err(format!(
            "config source exceeds its {limit}-byte tolerant read limit: {}",
            path.display()
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() > limit {
        return Err(format!(
            "config source exceeds its {limit}-byte tolerant read limit: {}",
            path.display()
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))
}

/// Render a JSON value the way `config get` should print it: bare scalars
/// unquoted (so `$(thegn config get …)` is directly usable in a script), and
/// arrays newline-joined to match the hand-written `repo_roots` arm.
fn render_scalar(v: serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s,
        serde_json::Value::Null => String::new(),
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(render_scalar)
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

// Strict `config validate` lives in the sibling `config_validate` module
// (schema-driven: every `config_enum!` reachable from `Config` is checked).
// Re-exported here so callers keep the historical `config::validate_str` path.
pub use crate::config_repo::{
    OverlayFormat, RepoOverlayCandidate, RepoOverlayDiagnostic, RepoOverlayDiscovery,
    RepoOverlayUnreadableCandidate, discover_repo_overlay, parse_overlay_value,
    repo_command_collector_warnings_for_overlay, validate_repo_overlay,
};
pub use crate::config_validate::validate_str;

/// Return the unambiguous repo overlay if it contains a top-level
/// `automations` key. Parsing into a generic value is detection-only; the
/// content is never deserialized as [`AutomationsConfig`] or merged into
/// [`Config`].
fn repo_overlay_with_automations(repo_root: &std::path::Path) -> Option<PathBuf> {
    let discovery = discover_repo_overlay(repo_root);
    let candidate = discovery.selected()?;
    parse_overlay_value(&candidate.body, candidate.format)
        .ok()?
        .as_object()?
        .contains_key("automations")
        .then(|| candidate.path.clone())
}

/// Load and parse the sole repo-root `.thegn.*` overlay, if present. Ambiguous
/// candidates are refused; parse errors warn and are ignored so a malformed
/// repo file never blocks opening a worktree.
pub(crate) fn load_repo_overlay(repo_root: &std::path::Path) -> Option<RepoConfigFile> {
    #[cfg(test)]
    REPO_OVERLAY_LOADS.with(|loads| loads.set(loads.get() + 1));
    crate::config_repo::load_repo_overlay(repo_root)
}

#[cfg(test)]
thread_local! {
    /// Repo overlay loads made on this thread through the `Config` accessors,
    /// so a test can pin how many disk reads one resolution costs.
    pub(crate) static REPO_OVERLAY_LOADS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Filesystem probes made by the tab-slug resolver on this thread.
    pub(crate) static LIVE_CHECKOUT_PROBES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Raw TOML re-parses attempted for the explicit-credentials marker on
    /// this thread.
    pub(crate) static MODEL_CREDENTIALS_RAW_PARSES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Load only the lifecycle-hook portion of a repo overlay for the host
/// orchestration boundary. The policy resolver in `hooks.rs` remains pure: it
/// receives these typed values rather than discovering files itself.
pub fn load_repo_hooks(repo_root: &std::path::Path) -> Option<(HooksConfig, Vec<String>)> {
    load_repo_overlay(repo_root)
        .map(|overlay| (overlay.hooks, overlay.sandbox.prepare.unwrap_or_default()))
}

/// A repo-root `.thegn.*` overlay that EXISTS but failed to parse. Returned by
/// [`repo_overlay_parse_error`] so the host can refuse to silently ignore it: a
/// dropped overlay can change placement (e.g. a malformed file that was selecting
/// `env = "sprites"` → falls back to local/host), which is exactly the silent
/// degradation a failover-off env forbids.
pub use crate::config_repo::RepoOverlayParseError;

/// If a repo-root `.thegn.*` file exists but fails to parse, return the error
/// (+ a lenient `env =` read). `None` when there's no file or it parses cleanly.
/// Mirrors `load_repo_overlay`'s file precedence; the difference is intent —
/// `load_repo_overlay` swallows the error to keep opening the worktree, this lets
/// the caller surface it (a visible halt/warning) so a dropped overlay that
/// changes placement is never silent.
pub fn repo_overlay_parse_error(repo_root: &Path) -> Option<RepoOverlayParseError> {
    crate::config_repo::repo_overlay_parse_error(repo_root)
}

/// Return the conflict diagnostic when multiple repo overlay formats exist.
pub fn repo_overlay_conflict(repo_root: &Path) -> Option<String> {
    crate::config_repo::discover_repo_overlay(repo_root).conflict_message()
}

// Compatibility shim for the config unit tests and existing private callers;
// color parsing itself lives in the shared theme resolver.
fn parse_hex_rgb(hex: &str) -> Option<String> {
    crate::theme_resolve::parse_hex_rgb(hex)
}

#[cfg(test)]
mod agent_error_signatures_tests {
    use super::*;

    #[test]
    fn defaults_load_and_empty_list_disables_matching() {
        let defaults = NotificationsConfig::default();
        assert_eq!(
            defaults.agent_error_signatures,
            crate::agent_error::DEFAULT_AGENT_ERROR_SIGNATURES
                .iter()
                .map(|signature| (*signature).to_string())
                .collect::<Vec<_>>()
        );

        let parsed: Config = toml::from_str("[notifications]\n").unwrap();
        assert_eq!(
            parsed.notifications.agent_error_signatures,
            defaults.agent_error_signatures
        );

        let disabled: Config =
            toml::from_str("[notifications]\nagent_error_signatures = []\n").unwrap();
        assert!(disabled.notifications.agent_error_signatures.is_empty());
    }

    #[test]
    fn validation_rejects_empty_and_overlong_entries() {
        let cfg = NotificationsConfig {
            agent_error_signatures: vec![String::new(), "x".repeat(257)],
            ..NotificationsConfig::default()
        };
        let errors = cfg.validate();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("agent_error_signatures[0]") && errors[0].contains("empty"));
        assert!(errors[1].contains("agent_error_signatures[1]") && errors[1].contains("256"));

        let strict_errors = crate::config_validate::validate_str(
            "[notifications]\nagent_error_signatures = [\"\"]\n",
        );
        assert!(
            strict_errors.iter().any(|error| error
                .contains("notifications.agent_error_signatures[0]")
                && error.contains("empty")),
            "{strict_errors:?}"
        );
    }

    #[test]
    fn validation_rejects_an_excessive_signature_count() {
        let cfg = NotificationsConfig {
            agent_error_signatures: (0..=crate::agent_error::MAX_AGENT_ERROR_SIGNATURES)
                .map(|i| format!("signature-{i}"))
                .collect(),
            ..NotificationsConfig::default()
        };
        let errors = cfg.validate();
        assert!(errors.iter().any(|error| error.contains("more than 64")));
    }
}

#[cfg(test)]
mod usage_default_tests {
    use super::*;

    #[test]
    fn usage_is_on_by_default_on_stable_and_can_be_disabled() {
        let cfg = UsageConfig::default();
        assert!(cfg.enabled, "fresh stable config gathers local usage");
        assert!(
            !cfg.allow_network,
            "no credentialed fetch until the user opts in"
        );
        let omitted: Config =
            toml::from_str("profile = \"default\"\n").expect("config without a usage table parses");
        assert!(omitted.usage.enabled);
        assert!(omitted.usage.statusbar);
        assert!(!omitted.usage.allow_network);
        let mut stable = Config {
            usage: cfg,
            ..Config::default()
        };
        assert!(
            stable
                .clamp_to_channel(crate::channel::Channel::Stable)
                .is_empty()
        );
        assert!(stable.usage.enabled);

        let mut shipped: Config =
            toml::from_str(include_str!("../../../config/config.toml.example"))
                .expect("shipped example config parses");
        let clamp_notes = shipped.clamp_to_channel(crate::channel::Channel::Stable);
        assert!(
            clamp_notes.iter().all(|feature| feature.id() != "usage"),
            "usage is not a channel-gated feature"
        );
        assert!(shipped.usage.enabled, "fresh installs gather local usage");

        let opted_out: Config =
            toml::from_str("[usage]\nenabled = false\n").expect("usage opt-out parses");
        assert!(!opted_out.usage.enabled, "explicit opt-out disables usage");
    }

    #[test]
    fn usage_hidden_config_round_trips() {
        let parsed: Config = toml::from_str("[usage]\nhidden = [\"Test\", \"/tmp/claude\"]\n")
            .expect("hidden accounts parse");
        let encoded = toml::to_string(&parsed).expect("config serializes");
        let round_trip: Config = toml::from_str(&encoded).expect("serialized config parses");
        assert_eq!(
            round_trip.usage.hidden,
            vec!["Test".to_string(), "/tmp/claude".to_string()]
        );
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
