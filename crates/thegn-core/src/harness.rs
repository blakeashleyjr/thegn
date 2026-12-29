//! The coding-agent **harness** provider seam — one object-safe trait carrying
//! every per-vendor fact about a coding-agent CLI ("harness"), so adding a new
//! one (Gemini CLI, OpenCode, Copilot CLI …) is one implementation rather than
//! a sweep across six scattered sites.
//!
//! Before this seam, a harness's knowledge lived in at least six places:
//!   * identity / login / auth marker — `account::PROVIDERS`;
//!   * the headless launch form — `agent_task::headless_command`'s `match`;
//!   * bare-provider resolution — `daemon/agent_open::bare_provider`;
//!   * legacy usage fixture parsers — `usage::parse_claude_usage` /
//!     `parse_codex_rollup` / … (the tracker now gathers documented local
//!     status-line and app-server sources at the service edge);
//!   * the session-store layout — the `thegn-svc` usage walkers;
//!   * the sandbox login-carry allowlist.
//!
//! They now converge here. Following `thegn_core::seam` conventions this is an
//! **object-safe** trait (no `async fn` — the provider-trait ratchet), with
//! **caps ⇔ optional ops** (an optional operation is present iff its
//! [`HarnessCaps`] bit is set) and a **closed registry** ([`HARNESSES`]): an id
//! outside it is an error or a declared `reserved` entry — thegn never
//! synthesizes a command for an unknown harness. Config cannot define a harness
//! by supplying commands (that would be arbitrary-command execution from config,
//! and parsers cannot be expressed in TOML anyway); the registry is the closed
//! door and plugins are the future extension.
//!
//! **Substrate-free.** Everything here is pure knowledge and pure parsers
//! (`&[u8] → …`); the filesystem walk, the opt-in live fetch, the spawn, and the
//! doctor probes live in `thegn-svc` / `thegn-host`. The parsers themselves stay
//! in [`crate::usage`] / [`crate::usage_tokens`] (where their fixture tests live)
//! and are *delegated to* here — the seam consolidates the dispatch, not the
//! byte-level logic, so the retrofit is behaviour-identical by construction.

use crate::usage::AccountUsage;
use crate::usage_tokens::TokenRollup;
use crate::util;
use std::collections::HashSet;

// --- capability bits --------------------------------------------------------

/// The optional operations a harness may advertise. Each bit MUST agree with
/// the presence of its op (`caps_agree_with_ops` pins it per impl).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HarnessCaps(u8);

impl HarnessCaps {
    /// Discovers local session transcripts ([`Harness::session_layout`] +
    /// [`Harness::parse_session_summary`]).
    pub const SESSIONS: HarnessCaps = HarnessCaps(1);
    /// Can resume a prior session by id ([`Harness::resume_command`]).
    pub const RESUME: HarnessCaps = HarnessCaps(2);
    /// Parses local rate-limit / usage state ([`Harness::parse_usage`]).
    pub const USAGE: HarnessCaps = HarnessCaps(4);
    /// Folds its transcripts into a host-wide token rollup
    /// ([`Harness::fold_transcript`]).
    pub const TOKENS: HarnessCaps = HarnessCaps(8);
    /// Teammate / native-split sessions with sidebar metadata. **Reserved** —
    /// the on-disk shape is not yet verified well enough to spec discovery, so
    /// no impl advertises it and no op is wired. A follow-up change specs it
    /// against a real teammate session (see the change's design.md).
    pub const TEAMMATES: HarnessCaps = HarnessCaps(16);
    /// Can continue its most recent session in a worktree, id-free
    /// ([`Harness::continue_command`]). The transport-retry relaunch form
    /// (THE-86): unlike `RESUME` it takes no session id — thegn does not track
    /// native session ids for every harness — so the relaunched agent picks
    /// up its own latest session in the worktree.
    pub const CONTINUE: HarnessCaps = HarnessCaps(32);
    /// Can fork a native session into a new native session
    /// ([`Harness::fork_command`]).
    pub const FORK: HarnessCaps = HarnessCaps(64);
    /// Accepts a **command-scoped** tool allow-list
    /// ([`Harness::session_permission_args`]): the grant rides the launch argv
    /// for that one process and is never written to a settings file (THE-440).
    pub const PERMISSIONS: HarnessCaps = HarnessCaps(128);

    pub const NONE: HarnessCaps = HarnessCaps(0);

    /// Union of the given bits.
    pub const fn of(bits: &[HarnessCaps]) -> HarnessCaps {
        let mut acc = 0u8;
        let mut i = 0;
        while i < bits.len() {
            acc |= bits[i].0;
            i += 1;
        }
        HarnessCaps(acc)
    }

    pub const fn contains(self, bit: HarnessCaps) -> bool {
        self.0 & bit.0 == bit.0 && bit.0 != 0
    }

    /// Stable names for the set bits, for `thegn doctor` and serialization.
    pub fn names(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for (bit, name) in [
            (HarnessCaps::SESSIONS, "sessions"),
            (HarnessCaps::RESUME, "resume"),
            (HarnessCaps::USAGE, "usage"),
            (HarnessCaps::TOKENS, "tokens"),
            (HarnessCaps::TEAMMATES, "teammates"),
            (HarnessCaps::CONTINUE, "continue"),
            (HarnessCaps::FORK, "fork"),
            (HarnessCaps::PERMISSIONS, "permissions"),
        ] {
            if self.contains(bit) {
                out.push(name);
            }
        }
        out
    }
}

impl serde::Serialize for HarnessCaps {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.names().serialize(s)
    }
}

// --- credential home --------------------------------------------------------

/// How a harness locates and proves a login in its credential home. This is the
/// data `account::PROVIDERS` used to hold, now sourced here so the sandbox
/// login-carve, the account switcher, and usage discovery read one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HomeSpec {
    /// Env var that relocates the whole credential home (`CLAUDE_CONFIG_DIR`,
    /// `CODEX_HOME`). Empty when the harness has no relocation var (a fixed
    /// path, e.g. Antigravity) — such a harness is not account-switchable.
    pub home_env: &'static str,
    /// The CLI's default home dir basename under `$HOME` (`.claude`, `.codex`).
    pub default_dir: &'static str,
    /// File whose presence under the home proves a successful login.
    pub auth_marker: &'static str,
    /// The auth-critical files a working login needs, for the sandbox
    /// login-carry allowlist and the doctor probe. The `auth_marker` is always
    /// the first entry.
    pub auth_files: &'static [&'static str],
}

impl HomeSpec {
    /// Whether this home can be relocated to a per-account directory (the
    /// account switcher only lists harnesses for which this is true).
    pub fn is_relocatable(&self) -> bool {
        !self.home_env.is_empty()
    }
}

// --- session store ----------------------------------------------------------

/// The on-disk layout of a harness's local session transcripts, relative to its
/// credential home. Drives the one generic session-store walker in `thegn-svc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLayout {
    /// Subdirectory under the credential home holding the transcripts, walked
    /// recursively (`"sessions"` for Codex, `"projects"` for Claude Code).
    pub store_subdir: &'static str,
    /// A transcript file's name starts with this (`"rollout-"` for Codex, `""`
    /// for Claude Code where the filename is the bare session id).
    pub name_prefix: &'static str,
    /// …and ends with this extension, without the dot (`"jsonl"`).
    pub extension: &'static str,
    /// The session id is the UUID that ends the stem rather than the whole
    /// stem (`true` for Codex, whose rollout filename carries the native
    /// thread UUID at the end or immediately before a revised-rollout suffix).
    pub id_is_trailing_uuid: bool,
}

impl SessionLayout {
    /// Whether `filename` is one of this layout's transcript files.
    pub fn matches(&self, filename: &str) -> bool {
        filename.starts_with(self.name_prefix)
            && std::path::Path::new(filename)
                .extension()
                .is_some_and(|e| e == self.extension)
    }

    /// The session id carried by a transcript filename: its stem (the name with
    /// the extension stripped), or the Codex native thread UUID when
    /// `id_is_trailing_uuid`. Revised Codex rollouts carry a separate rollout
    /// UUID after `_`; `None` when the name is not ours or lacks a valid id.
    pub fn session_id(&self, filename: &str) -> Option<String> {
        if !self.matches(filename) {
            return None;
        }
        let stem = std::path::Path::new(filename)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())?;
        if !self.id_is_trailing_uuid {
            return Some(stem);
        }
        let thread_stem = if let Some((thread, rollout)) = stem.rsplit_once('_') {
            if !is_uuid(rollout) {
                return None;
            }
            thread
        } else {
            &stem
        };
        let tail = thread_stem.get(thread_stem.len().checked_sub(UUID_LEN)?..)?;
        let boundary_ok = thread_stem.len() == UUID_LEN
            || thread_stem[..thread_stem.len() - UUID_LEN].ends_with('-');
        (boundary_ok && is_uuid(tail)).then(|| tail.to_string())
    }
}

/// Length of a hyphenated UUID (`8-4-4-4-12`).
const UUID_LEN: usize = 36;

/// Whether `s` is a hyphenated UUID (`8-4-4-4-12` hex digits).
fn is_uuid(s: &str) -> bool {
    s.len() == UUID_LEN
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// A one-line, credential-free summary parsed from a transcript's head. Never a
/// transcript body — a single truncated line and the recorded working dir.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSummary {
    /// The working directory the session recorded, mapped to a worktree/project
    /// by the caller. `None` when the transcript head carried none.
    pub cwd: Option<String>,
    /// A truncated single line describing the session (its first user turn).
    pub summary: String,
}

/// One discovered session, as `agent.sessions` projects it. Assembled by the
/// svc walker from a [`SessionLayout`] match plus a [`SessionSummary`] parse.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct SessionRecord {
    pub harness: String,
    pub id: String,
    /// The session's worktree/project, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Last-modified time, Unix seconds.
    pub mtime: i64,
    /// A truncated one-line summary — never transcript bodies or credentials.
    pub summary: String,
    /// `true` when the session's worktree is not one thegn tracks (harness
    /// stores are host-wide; toktrack/codeg show the host-wide view is expected).
    #[serde(default)]
    pub unlinked: bool,
}

/// A harness's native project-local skill root, relative to the worktree.
/// The host appends only a core-validated skill package name.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct SkillLayout {
    pub project_root: &'static str,
}

// --- the seam ---------------------------------------------------------------

/// One coding-agent CLI. Object-safe (`&dyn Harness`), no `async fn`. Required
/// ops describe identity + launch; optional ops are present iff the matching
/// [`HarnessCaps`] bit is set (`caps_agree_with_ops`).
pub trait Harness: Send + Sync {
    /// Stable registry id (`"claude"`, `"codex"`).
    fn id(&self) -> &'static str;
    /// Human display name (`"Claude"`, `"Codex"`).
    fn display_name(&self) -> &'static str;
    /// The interactive launch program (`"claude"`, `"codex"`). The command a
    /// bare provider id resolves to.
    fn interactive_command(&self) -> &'static str;
    /// argv performing an interactive login into the credential home.
    fn login_argv(&self) -> &'static [&'static str];
    /// The relocatable credential home, when this harness has one. `None` for a
    /// harness with no per-account home (`aider` keeps no login; Antigravity's
    /// token is at a fixed path).
    fn home(&self) -> Option<HomeSpec>;
    /// Whether a headless run needs a model login or key inside the sandbox it
    /// runs in. True unless a harness that works without one overrides it.
    fn needs_login(&self) -> bool {
        true
    }
    /// Whether env var `key` supplies a model credential this harness can use
    /// in place of its login files. The default suits a multi-provider harness:
    /// any provider's API key.
    fn accepts_login_env(&self, key: &str) -> bool {
        key.ends_with("_API_KEY")
            || crate::provider_credentials::MODEL_CREDENTIAL_ENV.contains(&key)
    }
    /// The headless (non-interactive) command template with a `{prompt}`
    /// placeholder (`"claude -p {prompt} --output-format stream-json --verbose ..."`), or
    /// `None` when the harness has no headless form thegn knows.
    fn headless_template(&self) -> Option<&'static str>;
    /// How this CLI selects a model: a template with a `{model}` placeholder
    /// (`"--model {model}"`, `"-m {model}"`) that is appended to a launch
    /// command when an `[[agents]]`/stage `model` is configured. `None` when
    /// the harness has no model switch thegn knows — a configured `model` is
    /// then a config error, never silently dropped.
    fn model_flag(&self) -> Option<&'static str> {
        None
    }
    /// Native argument tokens for an effort setting supported by this harness
    /// and selected model. `None` means support cannot be established.
    fn effort_args(
        &self,
        _effort: crate::config::AgentEffort,
        _model: Option<&str>,
    ) -> Option<Vec<String>> {
        None
    }
    /// The advertised optional-operation bits.
    fn caps(&self) -> HarnessCaps;

    /// Native project-local skill layout. Vendor path literals belong only in
    /// their harness implementation; unsupported harnesses return `None`.
    fn skill_layout(&self) -> Option<SkillLayout> {
        None
    }

    // --- optional ops (present iff the cap bit is set) ---------------------

    /// The local session-store layout (`SESSIONS`).
    fn session_layout(&self) -> Option<SessionLayout> {
        None
    }
    /// Parse a transcript's head into a credential-free summary (`SESSIONS`).
    fn parse_session_summary(&self, _bytes: &[u8]) -> Option<SessionSummary> {
        None
    }
    /// The command that resumes session `id`, id shell-quoted (`RESUME`).
    /// Callers MUST validate the id shape ([`session_id_ok`]) first.
    fn resume_command(&self, _session_id: &str) -> Option<String> {
        None
    }
    /// Parse local usage/rate-limit state into an [`AccountUsage`] (`USAGE`).
    /// `now` is Unix seconds for relative-reset resolution.
    fn parse_usage(&self, _bytes: &[u8], _now: i64) -> Option<AccountUsage> {
        None
    }
    /// The command that continues the harness's own most recent session in the
    /// worktree, with no id argument (`CONTINUE`). The transport-retry
    /// relaunch form: the caller hands the opening message (`continue where
    /// you left off`) as with an interactive-with-task launch. `None` for a
    /// harness with no id-free continue form — those relaunch cold with a
    /// re-rendered stage prompt instead.
    fn continue_command(&self) -> Option<String> {
        None
    }
    /// Extra launch arguments that make a FRESH launch use the caller-chosen
    /// native session id `native_session_id`, so thegn knows the conversation
    /// identity before the process exists (and can later resume exactly it).
    /// `None` for a harness that cannot be told its session id; those relaunch
    /// cold. Callers MUST pass a freshly generated, shape-valid id.
    fn assign_session_args(&self, _native_session_id: &str) -> Option<String> {
        None
    }
    /// The NON-interactive form of resuming native session `session_id`, as a
    /// command template whose `{prompt}` placeholder is still to be filled
    /// (the id is already shell-quoted). The headless counterpart of
    /// [`Harness::resume_command`]: an autonomous retry must exit when done and
    /// must not block on a permission prompt, exactly like the headless cold
    /// launch. `None` when the harness has no such form. Callers MUST validate
    /// the id shape ([`session_id_ok`]) first.
    fn headless_resume_template(&self, _session_id: &str) -> Option<String> {
        None
    }
    /// The command that creates a new native session from `native_session_id`
    /// (`FORK`). Callers MUST validate the id shape ([`session_id_ok`]) first.
    /// The command is vendor-owned and may use a native fork or resume form;
    /// generic code must never guess one.
    fn fork_command(&self, _native_session_id: &str) -> Option<String> {
        None
    }
    /// The argv tokens (unquoted — the caller shell-quotes each one) that grant
    /// `allow` to **this one process** (`PERMISSIONS`). The mechanism MUST be
    /// command-scoped and documented by the vendor: nothing is written to the
    /// worktree or any settings file, the grant dies with the process, and the
    /// harness's own settings (deny rules, hooks, unknown keys) keep applying.
    /// `None` when thegn cannot attest such a mechanism — a configured
    /// `permissions` list is then refused before launch, never dropped and
    /// never replaced by a skip-permissions mode.
    fn session_permission_args(&self, _allow: &[String]) -> Option<Vec<String>> {
        None
    }
    /// Argv tokens (unquoted) that make an AUTONOMOUS launch load only the
    /// operator's own settings, never the worktree's project/local settings
    /// (whose hooks would run repository-controlled code with harness authority;
    /// THE-434). `None` when the harness has no repository-controlled
    /// executable settings thegn knows of.
    fn autonomous_args(&self) -> Option<Vec<String>> {
        None
    }
    /// Rewrite a recognized launch command for the provider-boundary sandbox
    /// policy. `None` means this harness has no managed policy or the command
    /// form is not recognized.
    fn provider_sandbox_command(&self, _command: &str) -> Option<String> {
        None
    }
    /// Fold one transcript's token counters into a host-wide rollup (`TOKENS`).
    fn fold_transcript(
        &self,
        _bytes: &[u8],
        _default_project: &str,
        _seen: &mut HashSet<String>,
        _acc: &mut TokenRollup,
    ) {
    }
}

// --- the closed registry ----------------------------------------------------

static CODEX: Codex = Codex;
static CLAUDE: Claude = Claude;
static AIDER: Aider = Aider;
static ANTIGRAVITY: Antigravity = Antigravity;
static PI: Pi = Pi;
static HERMES: Hermes = Hermes;

/// The supported harnesses. Closed: an id outside it is an error, never a
/// guessed command. Ordered so the account-switcher projection
/// ([`crate::account::providers`]) keeps its historical `[codex, claude]` order.
pub const HARNESSES: &[&'static dyn Harness] =
    &[&CODEX, &CLAUDE, &AIDER, &ANTIGRAVITY, &PI, &HERMES];

/// Look a harness up by id. `None` for an id outside the closed registry.
pub fn harness(id: &str) -> Option<&'static dyn Harness> {
    HARNESSES.iter().copied().find(|h| h.id() == id)
}

/// Whether a session id is safe to interpolate into a resume command: non-empty,
/// bounded, and only the characters real harness ids use (uuids, iso stamps).
/// Resume ids cross MCP/HTTP/CLI as untrusted input, so an id that fails this is
/// refused rather than interpolated (the resume command shell-quotes on top).
/// A leading `-` is refused too: shell quoting does not stop the vendor CLI
/// parsing `codex resume --dangerously-bypass-approvals-and-sandbox` as a
/// flag, and no real harness id starts with one.
pub fn session_id_ok(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Whether an id is safe to pass as a native fork operand.
///
/// Explicitly rejects a leading `-` (vendor option parsing may treat it as
/// another flag after the fork/resume option); [`session_id_ok`] now refuses
/// it as well, so this stays as the fork call sites' named check.
pub fn fork_session_id_ok(id: &str) -> bool {
    session_id_ok(id) && !id.starts_with('-')
}

// --- Codex ------------------------------------------------------------------

struct Codex;

impl Harness for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn display_name(&self) -> &'static str {
        "Codex"
    }
    fn interactive_command(&self) -> &'static str {
        "codex"
    }
    fn login_argv(&self) -> &'static [&'static str] {
        &["codex", "login"]
    }
    fn home(&self) -> Option<HomeSpec> {
        Some(HomeSpec {
            home_env: "CODEX_HOME",
            default_dir: ".codex",
            auth_marker: "auth.json",
            auth_files: &["auth.json"],
        })
    }
    fn accepts_login_env(&self, key: &str) -> bool {
        matches!(key, "OPENAI_API_KEY" | "CODEX_API_KEY")
    }
    fn headless_template(&self) -> Option<&'static str> {
        Some("codex exec --json {prompt}")
    }
    fn model_flag(&self) -> Option<&'static str> {
        Some("-m {model}")
    }
    fn provider_sandbox_command(&self, command: &str) -> Option<String> {
        codex_provider_sandbox_command(command)
    }
    fn effort_args(
        &self,
        effort: crate::config::AgentEffort,
        _model: Option<&str>,
    ) -> Option<Vec<String>> {
        Some(vec![
            "-c".into(),
            format!("model_reasoning_effort={}", effort.as_str()),
        ])
    }
    fn caps(&self) -> HarnessCaps {
        HarnessCaps::of(&[
            HarnessCaps::SESSIONS,
            HarnessCaps::RESUME,
            HarnessCaps::USAGE,
            HarnessCaps::FORK,
        ])
    }
    fn skill_layout(&self) -> Option<SkillLayout> {
        Some(SkillLayout {
            project_root: ".agents/skills",
        })
    }
    fn session_layout(&self) -> Option<SessionLayout> {
        Some(SessionLayout {
            store_subdir: "sessions",
            name_prefix: "rollout-",
            extension: "jsonl",
            id_is_trailing_uuid: true,
        })
    }
    fn parse_session_summary(&self, bytes: &[u8]) -> Option<SessionSummary> {
        parse_codex_session_summary(bytes)
    }
    fn resume_command(&self, session_id: &str) -> Option<String> {
        Some(format!("codex resume {}", util::sh_quote(session_id)))
    }
    fn fork_command(&self, native_session_id: &str) -> Option<String> {
        Some(format!("codex fork {}", util::sh_quote(native_session_id)))
    }
    fn parse_usage(&self, bytes: &[u8], now: i64) -> Option<AccountUsage> {
        crate::usage::parse_codex_rollup(bytes, now)
    }
}

#[derive(Debug)]
struct ShellWord {
    start: usize,
    end: usize,
    value: String,
}

fn is_shell_operator(ch: char) -> bool {
    matches!(ch, '|' | '&' | ';' | '<' | '>' | '(' | ')')
}

/// Parse shell word boundaries and their literal value while retaining source
/// spans, so option edits do not reformat prompts or unrelated shell syntax.
fn shell_words_with_spans(command: &str) -> Vec<ShellWord> {
    let mut words = Vec::new();
    let mut start = None;
    let mut value = String::new();
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in command.char_indices() {
        if start.is_none() && !ch.is_whitespace() && !is_shell_operator(ch) {
            start = Some(index);
        }
        if escaped {
            value.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                escaped = true;
            } else {
                value.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '\\' => escaped = true,
            c if c.is_whitespace() || is_shell_operator(c) => {
                if let Some(begin) = start.take() {
                    words.push(ShellWord {
                        start: begin,
                        end: index,
                        value: std::mem::take(&mut value),
                    });
                }
                if is_shell_operator(c) {
                    words.push(ShellWord {
                        start: index,
                        end: index + c.len_utf8(),
                        value: c.to_string(),
                    });
                }
            }
            _ => value.push(ch),
        }
    }
    if let Some(begin) = start {
        words.push(ShellWord {
            start: begin,
            end: command.len(),
            value,
        });
    }
    words
}

fn is_sandbox_mode_config(value: &str) -> bool {
    value
        .split_once('=')
        .is_some_and(|(key, _)| key.trim() == "sandbox_mode")
}

fn codex_provider_sandbox_command(command: &str) -> Option<String> {
    let words = shell_words_with_spans(command);
    let exec_index = words.windows(2).position(|pair| {
        pair[0].value.rsplit('/').next() == Some("codex") && pair[1].value == "exec"
    })?;
    let exec_word = &words[exec_index + 1];
    let mut removals = Vec::new();
    let mut auto_review = false;
    let mut index = exec_index + 2;
    while index < words.len() {
        let word = words[index].value.as_str();
        if word == "--" || matches!(word, ";" | "&&" | "||" | "|") {
            break;
        }
        if word == "--sandbox" || word == "-s" {
            if let Some(value) = words.get(index + 1) {
                removals.push((words[index].start, value.end));
                index += 2;
            } else {
                removals.push((words[index].start, words[index].end));
                index += 1;
            }
        } else if word.starts_with("--sandbox=") || (word.starts_with("-s") && word.len() > 2) {
            removals.push((words[index].start, words[index].end));
            index += 1;
        } else if matches!(word, "--approve-for-me" | "--not-so-yolo") {
            auto_review = true;
            removals.push((words[index].start, words[index].end));
            index += 1;
        } else if word == "-c" || word == "--config" {
            if let Some(value) = words.get(index + 1) {
                if is_sandbox_mode_config(&value.value) {
                    removals.push((words[index].start, value.end));
                }
                index += 2;
            } else {
                index += 1;
            }
        } else if let Some(attached) = word
            .strip_prefix("-c")
            .map(|rest| rest.strip_prefix('=').unwrap_or(rest))
            .filter(|rest| !rest.is_empty())
            .or_else(|| word.strip_prefix("--config="))
        {
            if is_sandbox_mode_config(attached) {
                removals.push((words[index].start, words[index].end));
            }
            index += 1;
        } else if matches!(word, "-m" | "--model" | "-p" | "--profile" | "-C" | "--cd") {
            index += 2;
        } else if word.starts_with('-') {
            index += 1;
        } else {
            // `exec`'s first positional token begins the prompt. Never inspect
            // prompt text as options; a following `--` belongs to Codex and
            // remains untouched.
            break;
        }
    }
    let mut result = command.to_string();
    let overrides = if auto_review {
        " -c 'approvals_reviewer=\"auto_review\"' -c 'approval_policy=\"on-request\"' -c 'sandbox_mode=\"danger-full-access\"'"
    } else {
        " -c 'sandbox_mode=\"danger-full-access\"'"
    };
    removals.push((exec_word.end, exec_word.end));
    removals.sort_unstable_by_key(|left| std::cmp::Reverse(left.0));
    for (start, end) in removals {
        if start == end {
            result.insert_str(start, overrides);
        } else {
            result.replace_range(start..end, "");
        }
    }
    Some(result)
}

// --- Claude Code ------------------------------------------------------------

struct Claude;

const CLAUDE_AUTONOMOUS_SETTING_SOURCES: &str = "--setting-sources user";

impl Harness for Claude {
    fn id(&self) -> &'static str {
        "claude"
    }
    fn display_name(&self) -> &'static str {
        "Claude"
    }
    fn interactive_command(&self) -> &'static str {
        "claude"
    }
    fn login_argv(&self) -> &'static [&'static str] {
        &["claude"]
    }
    fn home(&self) -> Option<HomeSpec> {
        Some(HomeSpec {
            home_env: "CLAUDE_CONFIG_DIR",
            default_dir: ".claude",
            auth_marker: ".credentials.json",
            auth_files: &[".credentials.json", ".claude.json"],
        })
    }
    fn accepts_login_env(&self, key: &str) -> bool {
        matches!(
            key,
            "ANTHROPIC_API_KEY" | "ANTHROPIC_AUTH_TOKEN" | "CLAUDE_CODE_OAUTH_TOKEN"
        )
    }
    fn headless_template(&self) -> Option<&'static str> {
        Some(
            "claude -p {prompt} --output-format stream-json --verbose --permission-mode acceptEdits --setting-sources user",
        )
    }
    fn model_flag(&self) -> Option<&'static str> {
        Some("--model {model}")
    }
    fn caps(&self) -> HarnessCaps {
        HarnessCaps::of(&[
            HarnessCaps::SESSIONS,
            HarnessCaps::RESUME,
            HarnessCaps::USAGE,
            HarnessCaps::TOKENS,
            HarnessCaps::CONTINUE,
            HarnessCaps::FORK,
            HarnessCaps::PERMISSIONS,
        ])
    }
    fn session_permission_args(&self, allow: &[String]) -> Option<Vec<String>> {
        // `claude --settings <file-or-json>` (attested from `claude --help`
        // and code.claude.com/docs/en/settings): an inline JSON settings layer
        // for this session only — "doesn't write to any file", sits above
        // user/project/local and below managed settings, and list keys such as
        // `permissions.allow` MERGE with the other scopes, so the worktree's
        // own deny rules, hooks and unknown keys keep applying untouched.
        // `--allowedTools` is deliberately not used: it is variadic and would
        // swallow a following positional prompt.
        let settings = serde_json::json!({ "permissions": { "allow": allow } });
        Some(vec!["--settings".to_string(), settings.to_string()])
    }
    fn autonomous_args(&self) -> Option<Vec<String>> {
        // Claude documents `--setting-sources` values `user`, `project`, and
        // `local`; autonomous thegn workers load only the operator's settings.
        Some(
            CLAUDE_AUTONOMOUS_SETTING_SOURCES
                .split_whitespace()
                .map(str::to_string)
                .collect(),
        )
    }
    fn skill_layout(&self) -> Option<SkillLayout> {
        Some(SkillLayout {
            project_root: ".claude/skills",
        })
    }
    fn session_layout(&self) -> Option<SessionLayout> {
        Some(SessionLayout {
            store_subdir: "projects",
            name_prefix: "",
            extension: "jsonl",
            id_is_trailing_uuid: false,
        })
    }
    fn parse_session_summary(&self, bytes: &[u8]) -> Option<SessionSummary> {
        parse_claude_session_summary(bytes)
    }
    fn resume_command(&self, session_id: &str) -> Option<String> {
        Some(format!("claude --resume {}", util::sh_quote(session_id)))
    }
    fn fork_command(&self, native_session_id: &str) -> Option<String> {
        Some(format!(
            "claude --resume {} --fork-session",
            util::sh_quote(native_session_id)
        ))
    }
    fn headless_resume_template(&self, session_id: &str) -> Option<String> {
        Some(format!(
            "claude -p {{prompt}} --resume {} --permission-mode acceptEdits {}",
            util::sh_quote(session_id),
            CLAUDE_AUTONOMOUS_SETTING_SOURCES
        ))
    }
    fn assign_session_args(&self, native_session_id: &str) -> Option<String> {
        // claude requires a UUID here; the caller generates one.
        Some(format!(
            "--session-id {}",
            util::sh_quote(native_session_id)
        ))
    }
    fn continue_command(&self) -> Option<String> {
        // thegn does not hold claude's native session id (`--resume <id>` needs
        // it), so the id-free continue form is the honest relaunch: the CLI
        // itself picks up its latest session in the worktree.
        Some("claude --continue".into())
    }
    fn parse_usage(&self, bytes: &[u8], _now: i64) -> Option<AccountUsage> {
        // Plan/tier are folded by the svc layer from the credentials file (they
        // are not in this body), exactly as before this seam existed.
        crate::usage::parse_claude_usage(bytes, None)
    }
    fn fold_transcript(
        &self,
        bytes: &[u8],
        default_project: &str,
        seen: &mut HashSet<String>,
        acc: &mut TokenRollup,
    ) {
        crate::usage_tokens::fold_transcript(bytes, default_project, seen, acc);
    }
}

// --- aider (headless form only) ---------------------------------------------

struct Aider;

impl Harness for Aider {
    fn id(&self) -> &'static str {
        "aider"
    }
    fn display_name(&self) -> &'static str {
        "Aider"
    }
    fn interactive_command(&self) -> &'static str {
        "aider"
    }
    fn login_argv(&self) -> &'static [&'static str] {
        // aider authenticates via provider API keys in the environment, not a
        // login flow of its own.
        &[]
    }
    fn home(&self) -> Option<HomeSpec> {
        None
    }
    fn headless_template(&self) -> Option<&'static str> {
        Some("aider --yes --message {prompt}")
    }
    fn model_flag(&self) -> Option<&'static str> {
        Some("--model {model}")
    }
    fn caps(&self) -> HarnessCaps {
        HarnessCaps::NONE
    }
}

// --- pi (interactive + headless; models via `provider/id`) ------------------

/// The `pi` coding agent (`@earendil-works/pi-coding-agent`). Headless is
/// `pi -p <prompt>`; a model is `provider/id` (`model-proxy/standard`), which
/// is how a stage is pointed at the local model proxy's tiers. No credential
/// home projection: pi keeps its providers in `~/.pi/agent` (relocatable via
/// `PI_CODING_AGENT_DIR` — an `[[agents]].env` overlay, not an account switch).
struct Pi;

impl Harness for Pi {
    fn id(&self) -> &'static str {
        "pi"
    }
    fn display_name(&self) -> &'static str {
        "Pi"
    }
    fn interactive_command(&self) -> &'static str {
        "pi"
    }
    fn login_argv(&self) -> &'static [&'static str] {
        &["pi", "auth"]
    }
    fn home(&self) -> Option<HomeSpec> {
        None
    }
    fn headless_template(&self) -> Option<&'static str> {
        Some("pi --mode json -p {prompt}")
    }
    fn model_flag(&self) -> Option<&'static str> {
        Some("--model {model}")
    }
    fn effort_args(
        &self,
        effort: crate::config::AgentEffort,
        _model: Option<&str>,
    ) -> Option<Vec<String>> {
        // Pi's `xhigh` is opt-in through model metadata. Thegn has no catalog
        // metadata for the selected Pi model, so refuse it rather than let Pi
        // clamp the request to a different level.
        if effort == crate::config::AgentEffort::Xhigh {
            return None;
        }
        Some(vec!["--thinking".into(), effort.as_str().into()])
    }
    fn caps(&self) -> HarnessCaps {
        HarnessCaps::of(&[HarnessCaps::CONTINUE])
    }
    fn skill_layout(&self) -> Option<SkillLayout> {
        Some(SkillLayout {
            project_root: ".pi/skills",
        })
    }
    fn continue_command(&self) -> Option<String> {
        // pi's first continue form (THE-86): `pi --continue` picks up the
        // most recent session in the worktree, no id needed.
        Some("pi --continue".into())
    }
}

// --- hermes (interactive launch only) ---------------------------------------

/// Nous Research's `hermes` agent (`hermes-agent`). Launch is the bare `hermes`
/// command; remote environments already install it (`envplan`). ASSUMPTIONS,
/// unverified against a live agent: its state lives in `~/.hermes` (relocatable
/// via `HERMES_HOME`, as the credential carry already assumes), its config is
/// `~/.hermes/config.yaml` with a top-level `mcp_servers:` mapping, and it reads
/// skills from `~/.hermes/skills/<name>/SKILL.md` (user level; no project-local
/// skill root is attested, so there is no [`SkillLayout`] and worktrees are not
/// seeded). No headless form is declared: an unattended launch must not be
/// guessed.
struct Hermes;

impl Harness for Hermes {
    fn id(&self) -> &'static str {
        "hermes"
    }
    fn display_name(&self) -> &'static str {
        "Hermes"
    }
    fn interactive_command(&self) -> &'static str {
        "hermes"
    }
    fn login_argv(&self) -> &'static [&'static str] {
        &["hermes", "setup"]
    }
    fn home(&self) -> Option<HomeSpec> {
        None
    }
    fn headless_template(&self) -> Option<&'static str> {
        None
    }
    fn caps(&self) -> HarnessCaps {
        HarnessCaps::NONE
    }
}

// --- Antigravity (usage only) -----------------------------------------------

struct Antigravity;

impl Harness for Antigravity {
    fn id(&self) -> &'static str {
        "antigravity"
    }
    fn display_name(&self) -> &'static str {
        "Antigravity"
    }
    fn interactive_command(&self) -> &'static str {
        "antigravity"
    }
    fn login_argv(&self) -> &'static [&'static str] {
        &[]
    }
    fn home(&self) -> Option<HomeSpec> {
        // No relocation env var — the token lives at one fixed path — so it is
        // not account-switchable and gets no `account::Provider` projection.
        None
    }
    fn headless_template(&self) -> Option<&'static str> {
        None
    }
    fn caps(&self) -> HarnessCaps {
        HarnessCaps::USAGE
    }
    fn parse_usage(&self, bytes: &[u8], now: i64) -> Option<AccountUsage> {
        crate::usage::parse_antigravity_quota(bytes, now)
    }
}

// --- pure session-summary parsers -------------------------------------------

/// Collapse to a single truncated display line: strip terminal control
/// characters, collapse internal whitespace, redact credential-shaped text via
/// the shared [`crate::log_redact`] policy, and cap at `max` chars with an
/// ellipsis. Never carries newlines, so a summary can never smuggle a second
/// line into a listing.
fn one_line(s: &str, max: usize) -> String {
    // Whitespace controls (newlines, tabs) separate words: keep them for the
    // collapse below instead of gluing the words together.
    let visible: String = s
        .chars()
        .filter(|ch| !ch.is_control() || ch.is_whitespace())
        .collect();
    let collapsed = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    let collapsed = collapsed.trim();
    let redacted = crate::log_redact::redact_text_line(collapsed);
    if redacted.chars().count() <= max {
        return redacted;
    }
    let cut: String = redacted.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// Extract the plain text of a message `content` field, which is either a bare
/// string or Claude's block array (`[{"type":"text","text":"…"}, …]`).
fn message_text(content: &serde_json::Value) -> Option<String> {
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let blocks = content.as_array()?;
    let mut out = String::new();
    for b in blocks {
        if b.get("type").and_then(|t| t.as_str()) == Some("text")
            && let Some(t) = b.get("text").and_then(|t| t.as_str())
        {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(t);
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// Split a transcript head into lines over the raw bytes, skipping any line that
/// is not valid UTF-8 — one stray byte (pasted binary in an early tool result, or
/// a head cut mid-character) must cost only that line, not the whole summary.
fn utf8_lines(bytes: &[u8]) -> impl Iterator<Item = &str> {
    bytes
        .split(|b| *b == b'\n')
        .filter_map(|l| std::str::from_utf8(l).ok())
}

/// One-line cap for a discovered session's summary.
const SUMMARY_MAX: usize = 120;

/// Parse a Claude Code transcript (`projects/**/<id>.jsonl`): the recorded `cwd`
/// and the first user turn's text. Lenient and best-effort — a transcript being
/// written can have a truncated tail — and never returns transcript bodies.
pub fn parse_claude_session_summary(bytes: &[u8]) -> Option<SessionSummary> {
    let mut out = SessionSummary::default();
    let mut found = false;
    for line in utf8_lines(bytes) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        found = true;
        if out.cwd.is_none()
            && let Some(cwd) = v
                .get("cwd")
                .and_then(|c| c.as_str())
                .filter(|s| !s.is_empty())
        {
            out.cwd = Some(cwd.to_string());
        }
        if out.summary.is_empty()
            && v.get("type").and_then(|t| t.as_str()) == Some("user")
            && let Some(content) = v.pointer("/message/content")
            && let Some(t) = message_text(content)
        {
            out.summary = one_line(&t, SUMMARY_MAX);
        }
        if out.cwd.is_some() && !out.summary.is_empty() {
            break;
        }
    }
    found.then_some(out)
}

/// Parse a Codex rollout (`sessions/**/rollout-*.jsonl`): the recorded `cwd`
/// (from a `session_meta` / `turn_context` payload) and the first user message.
/// Lenient — Codex has drifted its record shapes — and credential-free.
pub fn parse_codex_session_summary(bytes: &[u8]) -> Option<SessionSummary> {
    let mut out = SessionSummary::default();
    let mut found = false;
    for line in utf8_lines(bytes) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        found = true;
        // Records may be wrapped under `payload` (with a top-level timestamp).
        let payload = v.get("payload").unwrap_or(&v);
        if out.cwd.is_none() {
            for probe in [payload, &v] {
                if let Some(cwd) = probe
                    .get("cwd")
                    .and_then(|c| c.as_str())
                    .filter(|s| !s.is_empty())
                {
                    out.cwd = Some(cwd.to_string());
                    break;
                }
            }
        }
        if out.summary.is_empty() {
            let ty = payload.get("type").and_then(|t| t.as_str());
            if matches!(ty, Some("user_message") | Some("user"))
                && let Some(msg) = payload
                    .get("message")
                    .and_then(|m| m.as_str())
                    .filter(|s| !s.trim().is_empty())
            {
                out.summary = one_line(msg, SUMMARY_MAX);
            }
        }
        if out.cwd.is_some() && !out.summary.is_empty() {
            break;
        }
    }
    found.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_provider_sandbox_replaces_cli_and_config_selection_before_prompt() {
        let codex = harness("codex").expect("registered Codex harness");
        for command in [
            "codex exec \"--sandbox\" read-only pwd",
            "codex exec -c 'sandbox_mode=\"read-only\"' pwd",
            "codex exec -- -s",
        ] {
            let rewritten = codex
                .provider_sandbox_command(command)
                .expect("Codex has provider sandbox policy");
            assert!(
                rewritten.contains("-c 'sandbox_mode=\"danger-full-access\"'"),
                "{rewritten}"
            );
            assert!(!rewritten.contains("--sandbox"), "{rewritten}");
            if command.contains("-- -s") {
                assert!(rewritten.ends_with("-- -s"), "{rewritten}");
            }
        }
    }

    #[test]
    fn codex_provider_sandbox_preserves_approval_policy_and_other_arguments() {
        let codex = harness("codex").expect("registered Codex harness");
        let rewritten = codex
            .provider_sandbox_command(
                "codex exec --approve-for-me --json --model gpt-5 'change -s in prompt'",
            )
            .expect("Codex has provider sandbox policy");
        assert!(rewritten.contains("--json --model gpt-5 'change -s in prompt'"));
        assert!(!rewritten.contains("--approve-for-me"));
        assert!(rewritten.contains("approvals_reviewer=\"auto_review\""));
        assert!(rewritten.contains("approval_policy=\"on-request\""));
        assert!(rewritten.contains("sandbox_mode=\"danger-full-access\""));
        assert!(!rewritten.contains("sandbox_mode=\"workspace-write\""));
    }

    #[test]
    fn codex_provider_sandbox_rewrites_config_forms_and_keeps_other_config() {
        let codex = harness("codex").expect("registered Codex harness");
        for (command, gone) in [
            (
                r#"codex exec --config 'sandbox_mode="read-only"' pwd"#,
                "read-only",
            ),
            (
                r#"codex exec --config='sandbox_mode="read-only"' pwd"#,
                "read-only",
            ),
            (
                r#"codex exec -c'sandbox_mode="read-only"' pwd"#,
                "read-only",
            ),
            (
                r#"codex exec -c='sandbox_mode="read-only"' pwd"#,
                "read-only",
            ),
            (
                "codex exec -sdanger-full-access pwd",
                "-sdanger-full-access",
            ),
        ] {
            let rewritten = codex
                .provider_sandbox_command(command)
                .expect("Codex has provider sandbox policy");
            assert!(
                rewritten.contains("-c 'sandbox_mode=\"danger-full-access\"'"),
                "{command}: {rewritten}"
            );
            assert!(!rewritten.contains(gone), "{command}: {rewritten}");
        }

        let kept = codex
            .provider_sandbox_command(
                r#"codex exec -c=model_reasoning_effort=high --config 'approval_policy="never"' pwd"#,
            )
            .expect("Codex has provider sandbox policy");
        assert!(kept.contains("-c=model_reasoning_effort=high"), "{kept}");
        assert!(
            kept.contains(r#"--config 'approval_policy="never"'"#),
            "{kept}"
        );
        assert!(
            kept.contains("-c 'sandbox_mode=\"danger-full-access\"'"),
            "{kept}"
        );
    }

    #[test]
    fn codex_provider_sandbox_preserves_attached_redirections_and_prompt() {
        let codex = harness("codex").expect("registered Codex harness");
        for command in [
            "codex exec -sread-only>run.log pwd",
            r#"codex exec --config 'sandbox_mode="read-only"'>run.log pwd"#,
        ] {
            let rewritten = codex
                .provider_sandbox_command(command)
                .expect("Codex has provider sandbox policy");
            assert_eq!(
                rewritten,
                r#"codex exec -c 'sandbox_mode="danger-full-access"' >run.log pwd"#
            );
        }
    }

    // --- caps bitset -------------------------------------------------------

    #[test]
    fn caps_of_contains_and_names() {
        let c = HarnessCaps::of(&[HarnessCaps::SESSIONS, HarnessCaps::USAGE]);
        assert!(c.contains(HarnessCaps::SESSIONS));
        assert!(c.contains(HarnessCaps::USAGE));
        assert!(!c.contains(HarnessCaps::RESUME));
        assert!(!c.contains(HarnessCaps::TOKENS));
        assert_eq!(c.names(), vec!["sessions", "usage"]);
        // NONE contains nothing, including itself (the empty bit is not "in" a set).
        assert!(!HarnessCaps::NONE.contains(HarnessCaps::NONE));
        assert_eq!(HarnessCaps::NONE.names(), Vec::<&str>::new());
        // Serializes as its names.
        assert_eq!(
            serde_json::to_value(c).unwrap(),
            serde_json::json!(["sessions", "usage"])
        );
    }

    // --- registry ----------------------------------------------------------

    #[test]
    fn registry_is_closed_and_ids_unique() {
        let ids: Vec<&str> = HARNESSES.iter().map(|h| h.id()).collect();
        assert_eq!(
            ids,
            vec!["codex", "claude", "aider", "antigravity", "pi", "hermes"]
        );
        let set: HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(set.len(), ids.len(), "duplicate harness id");
        assert!(harness("codex").is_some());
        assert!(
            harness("gemini").is_none(),
            "unknown id is refused, not guessed"
        );
        assert!(harness("").is_none());
    }

    #[test]
    fn skill_layouts_are_native_relative_roots() {
        assert_eq!(
            harness("claude").unwrap().skill_layout(),
            Some(SkillLayout {
                project_root: ".claude/skills"
            })
        );
        assert_eq!(
            harness("codex").unwrap().skill_layout(),
            Some(SkillLayout {
                project_root: ".agents/skills"
            })
        );
        assert_eq!(
            harness("pi").unwrap().skill_layout(),
            Some(SkillLayout {
                project_root: ".pi/skills"
            })
        );
        for id in ["aider", "antigravity", "hermes"] {
            assert_eq!(harness(id).unwrap().skill_layout(), None, "{id}");
        }
    }

    /// The caps⇔ops agreement, per impl. An optional op is present exactly when
    /// its bit is set — the seam invariant that keeps `thegn doctor` honest.
    #[test]
    fn caps_agree_with_ops() {
        for h in HARNESSES {
            let caps = h.caps();
            assert_eq!(
                h.session_layout().is_some(),
                caps.contains(HarnessCaps::SESSIONS),
                "{}: SESSIONS bit vs session_layout()",
                h.id()
            );
            // A SESSIONS harness parses a summary out of its own store; a
            // non-SESSIONS one never returns one.
            assert_eq!(
                h.parse_session_summary(b"{\"cwd\":\"/w\"}").is_some(),
                caps.contains(HarnessCaps::SESSIONS),
                "{}: SESSIONS bit vs parse_session_summary()",
                h.id()
            );
            assert_eq!(
                h.resume_command("abc").is_some(),
                caps.contains(HarnessCaps::RESUME),
                "{}: RESUME bit vs resume_command()",
                h.id()
            );
            assert_eq!(
                h.continue_command().is_some(),
                caps.contains(HarnessCaps::CONTINUE),
                "{}: CONTINUE bit vs continue_command()",
                h.id()
            );
            assert_eq!(
                h.fork_command("abc").is_some(),
                caps.contains(HarnessCaps::FORK),
                "{}: FORK bit vs fork_command()",
                h.id()
            );
            assert_eq!(
                h.session_permission_args(&["Read".to_string()]).is_some(),
                caps.contains(HarnessCaps::PERMISSIONS),
                "{}: PERMISSIONS bit vs session_permission_args()",
                h.id()
            );
            // USAGE: a non-USAGE harness never parses usage; a USAGE one is
            // exercised with a real body in its own unit test below.
            if !caps.contains(HarnessCaps::USAGE) {
                assert!(
                    h.parse_usage(b"{\"limits\":[]}", 0).is_none(),
                    "{}: no USAGE bit but parse_usage returned Some",
                    h.id()
                );
            }
        }
    }

    /// Claude's grant is one `--settings` flag carrying a JSON object whose only
    /// key is `permissions.allow` — the patterns verbatim, in order, as JSON
    /// strings (never spliced into a string by hand).
    #[test]
    fn claude_permission_args_are_one_settings_json_layer() {
        let allow = vec![
            "Read".to_string(),
            "Bash(git log:*)".to_string(),
            "Bash(echo \"it's $(x)\")".to_string(),
        ];
        let args = CLAUDE.session_permission_args(&allow).unwrap();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "--settings");
        let v: serde_json::Value = serde_json::from_str(&args[1]).unwrap();
        assert_eq!(v, serde_json::json!({ "permissions": { "allow": allow } }));
        for h in [&CODEX as &dyn Harness, &PI, &AIDER, &ANTIGRAVITY] {
            assert!(h.session_permission_args(&allow).is_none(), "{}", h.id());
        }
    }

    #[test]
    fn autonomous_args_are_claude_setting_sources_user() {
        assert_eq!(
            harness("claude").unwrap().autonomous_args(),
            Some(vec!["--setting-sources".to_string(), "user".to_string()])
        );
        for h in HARNESSES.iter().filter(|h| h.id() != "claude") {
            assert!(h.autonomous_args().is_none(), "{}", h.id());
        }
    }

    #[test]
    fn autonomous_args_ride_every_claude_headless_form() {
        let harness = harness("claude").unwrap();
        assert!(
            harness
                .headless_template()
                .unwrap()
                .ends_with(" --setting-sources user")
        );
        assert!(
            harness
                .headless_resume_template("abc-1")
                .unwrap()
                .ends_with(" --setting-sources user")
        );
    }

    /// Every RESUME impl yields a command containing its id, shell-quoted, and
    /// refuses to interpolate an id that fails the shape check upstream.
    #[test]
    fn every_resume_impl_quotes_its_id() {
        for h in HARNESSES
            .iter()
            .filter(|h| h.caps().contains(HarnessCaps::RESUME))
        {
            let cmd = h.resume_command("sess-123").expect("resume cmd");
            assert!(cmd.contains("sess-123"), "{}: {cmd}", h.id());
            // A metacharacter-laden id is quoted, never free-standing.
            let nasty = h.resume_command("a b; rm -rf /").expect("resume cmd");
            assert!(
                !nasty.contains("; rm -rf / "),
                "{}: unquoted: {nasty}",
                h.id()
            );
        }
    }

    /// Every FORK impl yields a vendor command containing its id, shell-quoted,
    /// and unsupported harnesses leave the operation reserved.
    #[test]
    fn every_fork_impl_quotes_its_id() {
        for h in HARNESSES
            .iter()
            .filter(|h| h.caps().contains(HarnessCaps::FORK))
        {
            let cmd = h.fork_command("sess-123").expect("fork cmd");
            assert!(cmd.contains("sess-123"), "{}: {cmd}", h.id());
            let nasty = h.fork_command("a b; rm -rf /").expect("fork cmd");
            assert!(
                !nasty.contains("; rm -rf / "),
                "{}: unquoted: {nasty}",
                h.id()
            );
        }
        for id in ["aider", "antigravity", "pi"] {
            let h = harness(id).unwrap();
            assert!(!h.caps().contains(HarnessCaps::FORK));
            assert!(h.fork_command("sess-123").is_none());
        }
    }

    /// Only claude can be told its native session id at launch; every other
    /// harness stays unassignable and so relaunches cold.
    #[test]
    fn headless_resume_is_claude_only_and_matches_the_cold_headless_shape() {
        let t = harness("claude")
            .unwrap()
            .headless_resume_template("abc-1")
            .expect("claude resumes headless");
        assert_eq!(
            t,
            "claude -p {prompt} --resume abc-1 --permission-mode acceptEdits --setting-sources user"
        );
        assert!(
            crate::agent_task::substitute_command(&t, "go", &crate::agent_task::TaskVars::new())
                .is_ok()
        );
        for h in HARNESSES {
            if h.id() != "claude" {
                assert!(h.headless_resume_template("x").is_none(), "{}", h.id());
            }
        }
    }

    #[test]
    fn only_claude_assigns_a_native_session_id() {
        assert_eq!(
            harness("claude")
                .unwrap()
                .assign_session_args("0c1f2d3e-0000-4000-8000-000000000000")
                .as_deref(),
            Some("--session-id 0c1f2d3e-0000-4000-8000-000000000000")
        );
        for h in HARNESSES {
            if h.id() != "claude" {
                assert!(h.assign_session_args("x").is_none(), "{}", h.id());
            }
        }
    }

    /// Pin the harness command builders: Claude exposes assigned-ID launch
    /// args, and one-shot print resumes that same ID with the user-only
    /// settings profile. Host-launch wiring and native ID capture are separate
    /// adapter work; this pure core test does not spawn a CLI.
    #[test]
    fn claude_interactive_and_print_resume_share_the_native_session_id() {
        let id = "0c1f2d3e-0000-4000-8000-000000000000";
        let claude = harness("claude").unwrap();
        let interactive = format!("--session-id {id}");
        let print_resume = format!(
            "claude -p {{prompt}} --resume {id} --permission-mode acceptEdits --setting-sources user"
        );
        assert_eq!(
            claude.assign_session_args(id).as_deref(),
            Some(interactive.as_str())
        );
        assert_eq!(
            claude.headless_resume_template(id).as_deref(),
            Some(print_resume.as_str())
        );
    }

    /// The CONTINUE impls yield the id-free continue forms (THE-86) — and no
    /// session id is interpolated anywhere, because there is no id to hold.
    #[test]
    fn continue_impls_are_id_free_forms() {
        assert_eq!(
            harness("claude").unwrap().continue_command().as_deref(),
            Some("claude --continue")
        );
        assert_eq!(
            harness("pi").unwrap().continue_command().as_deref(),
            Some("pi --continue")
        );
        // Harnesses without an id-free continue form advertise no CONTINUE bit
        // (`caps_agree_with_ops` pins bit ⇔ op) — they relaunch cold.
        for id in ["codex", "aider", "antigravity"] {
            assert!(
                harness(id).unwrap().continue_command().is_none(),
                "{id} must have no continue form"
            );
        }
    }

    #[test]
    fn session_id_shape_is_strict() {
        assert!(session_id_ok("2026-08-25T10_00_00-abc.def"));
        assert!(session_id_ok("0c1f2e3d-uuid"));
        assert!(!session_id_ok(""));
        assert!(!session_id_ok("has space"));
        assert!(!session_id_ok("with/slash"));
        assert!(!session_id_ok("semi;colon"));
        assert!(!session_id_ok(&"x".repeat(257)));
    }

    #[test]
    fn option_shaped_session_ids_are_refused_for_every_resume_form() {
        // Regression: `session_id_ok` admitted a leading `-`, so an untrusted
        // resume id (MCP/HTTP/CLI) such as this one became
        // `codex resume --dangerously-bypass-approvals-and-sandbox` — shell
        // quoting keeps it one word, but the vendor CLI still parses a flag.
        for id in [
            "--dangerously-bypass-approvals-and-sandbox",
            "--dangerously-skip-permissions",
            "-c",
            "-",
        ] {
            assert!(!session_id_ok(id), "{id}");
            assert!(!fork_session_id_ok(id), "{id}");
        }
        // Real ids keep passing: UUIDs and ISO-stamp ids with interior dashes.
        assert!(session_id_ok("0c1f2e3d-4a5b-4c6d-8e7f-0123456789ab"));
        assert!(session_id_ok("2026-08-25T10_00_00-abc"));
    }

    // --- home / login facts ------------------------------------------------

    #[test]
    fn home_facts_match_the_pre_seam_provider_table() {
        // These are the exact facts `account::PROVIDERS` held before the seam.
        let codex = harness("codex").unwrap().home().unwrap();
        assert_eq!(codex.home_env, "CODEX_HOME");
        assert_eq!(codex.default_dir, ".codex");
        assert_eq!(codex.auth_marker, "auth.json");
        assert!(codex.is_relocatable());
        assert_eq!(harness("codex").unwrap().login_argv(), &["codex", "login"]);

        let claude = harness("claude").unwrap().home().unwrap();
        assert_eq!(claude.home_env, "CLAUDE_CONFIG_DIR");
        assert_eq!(claude.default_dir, ".claude");
        assert_eq!(claude.auth_marker, ".credentials.json");
        assert_eq!(harness("claude").unwrap().login_argv(), &["claude"]);

        // The auth marker is always the first auth-critical file.
        for h in HARNESSES
            .iter()
            .filter_map(|h| h.home().map(|s| (h.id(), s)))
        {
            assert_eq!(
                h.1.auth_files.first().copied(),
                Some(h.1.auth_marker),
                "{}",
                h.0
            );
        }

        // aider and antigravity have no relocatable home (not account-switchable).
        assert!(harness("aider").unwrap().home().is_none());
        assert!(harness("antigravity").unwrap().home().is_none());
    }

    #[test]
    fn login_env_is_vendor_scoped_and_every_harness_needs_a_login() {
        for h in HARNESSES {
            assert!(h.needs_login(), "{}", h.id());
            assert!(!h.accepts_login_env("GH_TOKEN"), "{}", h.id());
        }
        for (id, key, want) in [
            ("claude", "ANTHROPIC_API_KEY", true),
            ("claude", "CLAUDE_CODE_OAUTH_TOKEN", true),
            ("claude", "OPENAI_API_KEY", false),
            ("codex", "OPENAI_API_KEY", true),
            ("codex", "ANTHROPIC_API_KEY", false),
            ("pi", "ANTHROPIC_AUTH_TOKEN", true),
            ("pi", "DEEPSEEK_API_KEY", true),
        ] {
            assert_eq!(
                harness(id).unwrap().accepts_login_env(key),
                want,
                "{id} {key}"
            );
        }
    }

    #[test]
    fn headless_templates_match_the_pre_seam_match_arms() {
        assert_eq!(
            harness("claude").unwrap().headless_template(),
            Some(
                "claude -p {prompt} --output-format stream-json --verbose --permission-mode acceptEdits --setting-sources user"
            )
        );
        assert_eq!(
            harness("codex").unwrap().headless_template(),
            Some("codex exec --json {prompt}")
        );
        assert_eq!(
            harness("aider").unwrap().headless_template(),
            Some("aider --yes --message {prompt}")
        );
        // Antigravity is a usage-only harness with no headless launch form.
        assert_eq!(harness("antigravity").unwrap().headless_template(), None);
    }

    /// Every declared headless template must be a valid command template — the
    /// same contract `agent_task` enforces on configured commands.
    #[test]
    fn headless_templates_are_valid_command_templates() {
        use crate::agent_task::{COMMAND_VARS, validate_template};
        for h in HARNESSES {
            if let Some(t) = h.headless_template() {
                assert_eq!(
                    validate_template(t, COMMAND_VARS, true),
                    Ok(()),
                    "{}: headless template is not a valid command template: {t}",
                    h.id()
                );
            }
        }
    }

    /// Every model flag is a template over exactly `{model}`, and every
    /// harness with a headless form can be pointed at a model (a stage `model`
    /// on a launchable harness must never be a silent no-op).
    #[test]
    fn model_flags_are_model_templates() {
        for h in HARNESSES {
            if let Some(t) = h.model_flag() {
                assert!(
                    t.contains("{model}"),
                    "{}: model flag lacks {{model}}: {t}",
                    h.id()
                );
                assert!(
                    !t.contains("{prompt}"),
                    "{}: model flag must not take the prompt",
                    h.id()
                );
            }
            if h.headless_template().is_some() {
                assert!(
                    h.model_flag().is_some(),
                    "{}: launchable but no model flag",
                    h.id()
                );
            }
        }
        assert_eq!(
            harness("pi").unwrap().headless_template(),
            Some("pi --mode json -p {prompt}")
        );
        assert_eq!(harness("codex").unwrap().model_flag(), Some("-m {model}"));
    }

    // --- session layout ----------------------------------------------------

    #[test]
    fn session_layout_matches_its_own_fixture() {
        let codex = harness("codex").unwrap().session_layout().unwrap();
        assert_eq!(codex.store_subdir, "sessions");
        assert!(codex.matches("rollout-2026-08-12T10-00-00-abc.jsonl"));
        assert!(
            !codex.matches("history.jsonl"),
            "non-rollout is not a session"
        );
        assert!(!codex.matches("rollout-2026.txt"), "wrong extension");
        // This is Codex's native thread ID, not the rollout filename stem.
        let rollout = "rollout-2026-08-12T10-00-00-0199a0b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b.jsonl";
        assert!(codex.matches(rollout));
        assert_eq!(
            codex.session_id(rollout).as_deref(),
            Some("0199a0b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b")
        );
        let revised = "rollout-2026-08-12T10-00-00-0199a0b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b_0299a0b2-3c4d-7e5f-8a9b-0c1d2e3f4a5c.jsonl";
        assert_eq!(
            codex.session_id(revised).as_deref(),
            Some("0199a0b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b"),
            "revised rollout IDs remain the native thread UUID"
        );
        assert_eq!(
            codex.session_id("rollout-2026-08-12T10-00-00-abc.jsonl"),
            None,
            "a rollout without a trailing uuid has no resumable id"
        );

        let claude = harness("claude").unwrap().session_layout().unwrap();
        assert_eq!(claude.store_subdir, "projects");
        assert!(claude.matches("0c1f-uuid.jsonl"));
        assert!(!claude.matches("notes.md"));
        assert_eq!(
            claude.session_id("0c1f-uuid.jsonl").as_deref(),
            Some("0c1f-uuid")
        );
        assert_eq!(claude.session_id("notes.md"), None);
    }

    // --- session summaries (pure parsers) ----------------------------------

    #[test]
    fn claude_session_summary_extracts_cwd_and_first_user_turn() {
        let lines = [
            r#"{"type":"summary","summary":"prior"}"#,
            r#"{"type":"user","cwd":"/home/u/code/thegn","message":{"role":"user","content":"Fix the flaky test in usage.rs please"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"sure"}]}}"#,
        ];
        let s = parse_claude_session_summary(lines.join("\n").as_bytes()).unwrap();
        assert_eq!(s.cwd.as_deref(), Some("/home/u/code/thegn"));
        assert_eq!(s.summary, "Fix the flaky test in usage.rs please");
    }

    #[test]
    fn claude_summary_reads_content_blocks_and_truncates() {
        let long = "x".repeat(400);
        let line = format!(
            r#"{{"type":"user","cwd":"/w","message":{{"content":[{{"type":"text","text":"{long}"}}]}}}}"#
        );
        let s = parse_claude_session_summary(line.as_bytes()).unwrap();
        assert!(s.summary.ends_with('…'));
        assert!(s.summary.chars().count() <= SUMMARY_MAX);
    }

    #[test]
    fn codex_session_summary_extracts_cwd_and_user_message() {
        let lines = [
            r#"{"timestamp":"t","type":"session_meta","payload":{"cwd":"/srv/app","id":"x"}}"#,
            r#"{"timestamp":"t","type":"event_msg","payload":{"type":"user_message","message":"Add a --json flag"}}"#,
        ];
        let s = parse_codex_session_summary(lines.join("\n").as_bytes()).unwrap();
        assert_eq!(s.cwd.as_deref(), Some("/srv/app"));
        assert_eq!(s.summary, "Add a --json flag");
    }

    #[test]
    fn session_summary_parsers_degrade_on_junk() {
        // Not JSON at all → None (nothing found).
        assert!(parse_claude_session_summary(b"not json\n").is_none());
        assert!(parse_codex_session_summary(b"").is_none());
        // JSON with no cwd/user turn → Some, but empty fields.
        let s = parse_claude_session_summary(br#"{"type":"system"}"#).unwrap();
        assert!(s.cwd.is_none() && s.summary.is_empty());
    }

    #[test]
    fn session_summary_parsers_skip_invalid_utf8_lines() {
        // An early line with an invalid byte (pasted binary in a tool result)
        // must not hide the cwd and first user turn on later lines.
        let mut claude = br#"{"type":"tool_result","content":"bin"#.to_vec();
        claude.extend_from_slice(b"\xff\xfe\"}\n");
        claude.extend_from_slice(br#"{"type":"user","cwd":"/w","message":{"content":"Fix it"}}"#);
        let s = parse_claude_session_summary(&claude).unwrap();
        assert_eq!(s.cwd.as_deref(), Some("/w"));
        assert_eq!(s.summary, "Fix it");

        let mut codex = b"\xc3\n".to_vec();
        codex.extend_from_slice(br#"{"type":"session_meta","payload":{"cwd":"/srv/app"}}"#);
        codex.extend_from_slice(b"\n");
        codex.extend_from_slice(
            br#"{"type":"event_msg","payload":{"type":"user_message","message":"Add a flag"}}"#,
        );
        let s = parse_codex_session_summary(&codex).unwrap();
        assert_eq!(s.cwd.as_deref(), Some("/srv/app"));
        assert_eq!(s.summary, "Add a flag");
    }

    #[test]
    fn one_line_collapses_and_truncates() {
        assert_eq!(one_line("  hello   world \n", 40), "hello world");
        assert_eq!(one_line("a\nb\nc", 40), "a b c");
        assert_eq!(one_line(&"ab".repeat(100), 5), "abab…");
        assert_eq!(one_line("", 5), "");
    }

    #[test]
    fn session_summaries_redact_credentials_before_truncation() {
        // Regression: one_line returned `Authorization: Bearer ...` verbatim,
        // reaching the HTTP agent.sessions record that promises to be
        // credential-free.
        let claude =
            br#"{"type":"user","cwd":"/w","message":{"content":"Authorization: Bearer secret-sentinel"}}"#;
        let s = parse_claude_session_summary(claude).unwrap();
        assert_eq!(s.summary, "Authorization: Bearer ***redacted***");
        assert!(!s.summary.contains("secret-sentinel"));

        let codex =
            br#"{"type":"event_msg","payload":{"type":"user_message","message":"Authorization: Bearer secret-sentinel"}}"#;
        let s = parse_codex_session_summary(codex).unwrap();
        assert_eq!(s.summary, "Authorization: Bearer ***redacted***");
        assert!(!s.summary.contains("secret-sentinel"));

        // Redaction happens before the length cap: a long secret token must not
        // leak its prefix through truncation.
        assert_eq!(
            one_line(
                &format!("Authorization: Bearer {}", "s".repeat(200)),
                SUMMARY_MAX
            ),
            "Authorization: Bearer ***redacted***"
        );

        // Ordinary user-turn summaries are preserved verbatim.
        let claude_ok =
            br#"{"type":"user","cwd":"/w","message":{"content":"Fix the flaky test in usage.rs please"}}"#;
        assert_eq!(
            parse_claude_session_summary(claude_ok).unwrap().summary,
            "Fix the flaky test in usage.rs please"
        );
        let codex_ok =
            br#"{"type":"event_msg","payload":{"type":"user_message","message":"Add a flag"}}"#;
        assert_eq!(
            parse_codex_session_summary(codex_ok).unwrap().summary,
            "Add a flag"
        );
    }

    #[test]
    fn session_summaries_strip_terminal_control_characters() {
        // Regression: a decoded ESC/BEL in a user turn survived one_line and
        // was written straight to the operator's terminal by `agent sessions`.
        let claude =
            br#"{"type":"user","cwd":"/w","message":{"content":"save \u001b[2J the \u0007 screen"}}"#;
        let s = parse_claude_session_summary(claude).unwrap();
        assert!(!s.summary.chars().any(char::is_control), "{:?}", s.summary);
        assert!(!s.summary.contains('\u{1b}'));
        assert!(s.summary.contains("save"));
        assert!(s.summary.contains("screen"));

        let codex =
            br#"{"type":"event_msg","payload":{"type":"user_message","message":"save \u001b[2J the \u0007 screen"}}"#;
        let s = parse_codex_session_summary(codex).unwrap();
        assert!(!s.summary.chars().any(char::is_control), "{:?}", s.summary);
        assert!(s.summary.contains("save"));
        assert!(s.summary.contains("screen"));
        assert_eq!(one_line("a\u{1b}[2Jb\u{7}c", 40), "a[2Jbc");
    }

    // --- per-impl usage parity (delegation is behaviour-identical) ---------

    #[test]
    fn codex_usage_delegates_to_the_pure_parser() {
        let line = r#"{"payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":42.0,"window_minutes":300}}}}"#;
        let via_seam = harness("codex").unwrap().parse_usage(line.as_bytes(), 1000);
        let direct = crate::usage::parse_codex_rollup(line.as_bytes(), 1000);
        assert_eq!(via_seam, direct);
        assert!(via_seam.is_some(), "the fixture has rate-limit data");
    }

    #[test]
    fn claude_usage_delegates_to_the_pure_parser() {
        let body = r#"{"limits":[{"kind":"session","percent":80.0}]}"#;
        let via_seam = harness("claude").unwrap().parse_usage(body.as_bytes(), 0);
        let direct = crate::usage::parse_claude_usage(body.as_bytes(), None);
        assert_eq!(via_seam, direct);
        assert!(via_seam.is_some());
    }

    #[test]
    fn antigravity_usage_delegates_to_the_pure_parser() {
        let body = r#"{"quotas":[{"name":"daily","usedPercent":10.0}]}"#;
        let via_seam = harness("antigravity")
            .unwrap()
            .parse_usage(body.as_bytes(), 5);
        let direct = crate::usage::parse_antigravity_quota(body.as_bytes(), 5);
        assert_eq!(via_seam, direct);
        assert!(via_seam.is_some());
    }

    #[test]
    fn claude_fold_transcript_delegates_to_the_pure_fold() {
        let line = r#"{"requestId":"r1","message":{"id":"m1","model":"claude","usage":{"input_tokens":10,"output_tokens":2}}}"#;
        let mut seen_a = HashSet::new();
        let mut acc_a = TokenRollup::default();
        harness("claude").unwrap().fold_transcript(
            line.as_bytes(),
            "proj",
            &mut seen_a,
            &mut acc_a,
        );
        let mut seen_b = HashSet::new();
        let mut acc_b = TokenRollup::default();
        crate::usage_tokens::fold_transcript(line.as_bytes(), "proj", &mut seen_b, &mut acc_b);
        assert_eq!(acc_a, acc_b);
        assert_eq!(acc_a.total.input, 10);
    }

    #[test]
    fn session_record_serde_round_trips() {
        let rec = SessionRecord {
            harness: "claude".into(),
            id: "abc".into(),
            worktree: Some("/w".into()),
            mtime: 123,
            summary: "hi".into(),
            unlinked: true,
        };
        let j = serde_json::to_string(&rec).unwrap();
        let back: SessionRecord = serde_json::from_str(&j).unwrap();
        assert_eq!(back, rec);
    }
}
