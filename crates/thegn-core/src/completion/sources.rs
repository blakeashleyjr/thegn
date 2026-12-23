//! The value sources behind [`CATALOG`](super::CATALOG).
//!
//! A source is a seam in the repo's sense: an object-safe trait, a `kind` that
//! is implemented-or-`reserved`, and no vendor knowledge outside its own
//! implementation. Three families:
//!
//! - **DB-derived** ([`DbSource`]) — the only I/O in this module. See the
//!   read-only contract below; it is the load-bearing part of the whole change.
//! - **config-derived** ([`ConfigSource`], and the pure
//!   [`config_candidates`] behind it) — pure functions over an already-loaded
//!   [`Config`], so the caller decides when (and whether) to pay for the load.
//!   The one exception is `profile`, which also lists the profile roots under
//!   `<base>/profiles/` (bounded, read-only, like the theme directory).
//! - **in-process** ([`StaticSource`]) — theme presets plus bounded local theme
//!   metadata, capability ids, and action ids. This path never creates state.
//!
//! ## The read-only contract
//!
//! Pressing `<TAB>` on a machine that has never run thegn must leave the
//! filesystem untouched. So the DB is opened with
//! `OpenFlags::SQLITE_OPEN_READ_ONLY` — the **first** `OpenFlags` use in this
//! codebase, and deliberately so:
//!
//! - [`crate::db::Db::open`] creates the state directory and runs a one-shot
//!   startup prune;
//! - `Db::init` sets `journal_mode=WAL`, which is a **header write**, runs
//!   migrations, and takes a 5 s busy timeout.
//!
//! Any of those on a keypress is a contract violation, so this path never calls
//! them. `SQLITE_OPEN_READ_ONLY` (no `CREATE`) makes "the DB does not exist" an
//! open error rather than a fresh file, and the busy timeout is 50 ms rather
//! than 5 s because the user is waiting with their hand on the keyboard.
//!
//! Every failure — missing file, locked DB, unrecognised schema, a column that
//! moved — yields an **empty vector**, never an error. The shell then falls
//! back to filename completion, which is exactly today's behaviour.

use std::collections::BinaryHeap;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::Deadline;
use super::candidate::Candidate;
use super::catalog::SourceKind;
use crate::config::Config;

const MAX_THEME_FILES: usize = 256;
const MAX_THEME_FILE_BYTES: usize = 64 * 1024;
/// Bounds on the `<base>/profiles/` listing behind `--profile` completion:
/// entries inspected, and names kept (the lexically smallest, so the cap is
/// deterministic).
const MAX_PROFILE_DIR_ENTRIES: usize = 4096;
const MAX_PROFILE_DIRS: usize = 256;

/// Busy timeout for the read-only handle. Short on purpose: a `<TAB>` that
/// blocks behind a compositor's write transaction should give up and complete
/// nothing rather than stall the keypress.
const BUSY_TIMEOUT_MS: u64 = 50;
/// SQLite virtual-machine steps between deadline checks during query execution.
const SQLITE_PROGRESS_OPS: i32 = 1_000;

/// A source of candidate values for one [`SourceKind`].
///
/// Object-safe (no generics, no `async fn`) so the host can hold a
/// `Box<dyn CompletionSource>` per slot and pay for it only when that slot is
/// the one being completed.
pub trait CompletionSource: Send + Sync {
    /// Which kind this source serves.
    fn kind(&self) -> SourceKind;

    /// Candidates for the word being completed. `current` is the partial word;
    /// implementations may use it to bound their own work, but need not filter
    /// on it — [`super::candidate::refine`] is the authority on filtering.
    ///
    /// Returning an empty vector is always a valid answer, and is what every
    /// error path does.
    fn candidates(&self, current: &str, deadline: &Deadline) -> Vec<Candidate>;
}

// ── DB-derived ───────────────────────────────────────────────────────────────

/// The state DB's path.
///
/// Mirrors the private `db::db_path` deliberately: taking a dependency on the
/// `Db` type is exactly the mistake this path must not make (see the module
/// doc), and this is a one-line join that has not moved in the schema's life.
pub fn state_db_path() -> PathBuf {
    crate::util::xdg_state_home().join("thegn/thegn.db")
}

/// A read-only reader over the state DB, serving one [`SourceKind`].
pub struct DbSource {
    kind: SourceKind,
    path: PathBuf,
}

impl DbSource {
    /// A source for `kind` over the process's state DB.
    ///
    /// # Panics
    /// Never at runtime for a catalog-derived kind; debug-asserts that `kind`
    /// is actually DB-derived, which is a catalog bug if it fires.
    pub fn new(kind: SourceKind) -> Self {
        Self::at(kind, state_db_path())
    }

    /// A source for `kind` over an explicit DB path (tests, and any future
    /// profile-scoped caller that resolves the path itself).
    pub fn at(kind: SourceKind, path: impl Into<PathBuf>) -> Self {
        debug_assert!(kind.reads_db(), "{kind:?} is not a DB-derived kind");
        Self {
            kind,
            path: path.into(),
        }
    }

    /// The query for this kind: `(value, description)`, most useful first.
    ///
    /// `expires_at` on a lease is stored in **milliseconds** (see
    /// `db_control::put_lease`), hence the `* 1000`.
    fn query(&self) -> &'static str {
        match self.kind {
            SourceKind::Worktree => {
                "SELECT worktree, COALESCE(branch, '') FROM worktrees \
                 ORDER BY created_at DESC"
            }
            SourceKind::Repo => {
                "SELECT COALESCE(name, ''), path FROM repos \
                 ORDER BY last_opened DESC"
            }
            SourceKind::Session => {
                "SELECT DISTINCT session_id, '' FROM session_leases \
                 WHERE expires_at IS NULL OR expires_at > strftime('%s', 'now') * 1000 \
                 ORDER BY session_id"
            }
            // The `host <verb> <name>` slots resolve their argument as a
            // `[host.<name>]` alias (`HostId::named(name)` /
            // `Config::host_binding(name)`), while the stored ids
            // (`host:gpu`, `anon-ssh:…`, `local`, `cloud:…`) do not encode an
            // alias: an accepted `host:gpu` became `host:host:gpu`. Only
            // `host:` rows are offered, with the prefix stripped in Rust so
            // SQLite's NUL-terminated `substr` cannot turn `host:gpu\0other`
            // into the different alias `gpu`. Configured cloud hosts resolve
            // to `HostId::cloud` (and `host drain <alias>` can persist the
            // alias only as `hosts.name`), so their alias remains a gap that
            // needs config context; follow-up.
            SourceKind::Host => {
                "SELECT host_id, COALESCE(reach_kind, '') FROM hosts \
                 WHERE substr(host_id, 1, 5) = 'host:' AND length(host_id) > 5 \
                 ORDER BY last_used DESC"
            }
            // Unreachable via `new`/`at` (debug-asserted); an empty query is
            // the fail-open answer rather than a panic on a <TAB>.
            _ => "",
        }
    }

    /// Open the DB read-only. `None` for every failure — see the module doc.
    fn open(path: &Path) -> Option<rusqlite::Connection> {
        // READ_ONLY, and NOT `Db::open`/`open_at`: no dir creation, no WAL
        // pragma, no migration, no startup prune. NO_MUTEX matches rusqlite's
        // own default threading mode; without CREATE, a missing file is an
        // error here instead of a new (empty, unmigrated) DB on disk.
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = rusqlite::Connection::open_with_flags(path, flags).ok()?;
        conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS))
            .ok()?;
        Some(conn)
    }
}

impl CompletionSource for DbSource {
    fn kind(&self) -> SourceKind {
        self.kind
    }

    fn candidates(&self, current: &str, deadline: &Deadline) -> Vec<Candidate> {
        let sql = self.query();
        if sql.is_empty() || deadline.expired() {
            return Vec::new();
        }
        let Some(mut conn) = Self::open(&self.path) else {
            return Vec::new();
        };
        // Every step from here is `ok()?`-shaped: an unrecognised schema (a
        // renamed column, a table this build predates) must complete nothing,
        // not fail the keypress.
        let deadline = *deadline;
        let rows = (|| -> Option<Vec<Candidate>> {
            conn.progress_handler(SQLITE_PROGRESS_OPS, Some(move || deadline.expired()))
                .ok()?;
            let mut stmt = conn.prepare(sql).ok()?;
            let mapped = stmt
                .query_map([], |r| {
                    Ok(Candidate::described(
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                    ))
                })
                .ok()?;
            Some(collect_db_candidates(mapped, self.kind, current, || {
                deadline.expired()
            }))
        })();
        rows.unwrap_or_default()
    }
}

/// Expand DB rows to their selectable values before applying the cap. Filtering
/// and de-duplication here keeps metadata and aliases from spending slots that
/// cannot survive the host's final candidate refinement.
fn collect_db_candidates(
    rows: impl IntoIterator<Item = rusqlite::Result<Candidate>>,
    kind: SourceKind,
    current: &str,
    mut expired: impl FnMut() -> bool,
) -> Vec<Candidate> {
    let mut rows = rows.into_iter();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    while out.len() < super::MAX_CANDIDATES && !expired() {
        let Some(row) = rows.next() else {
            break;
        };
        let Ok(row) = row else {
            continue;
        };
        let aliases = match kind {
            SourceKind::Worktree => {
                let mut candidates = vec![row.clone()];
                if let Some(branch) = row.description.as_deref() {
                    candidates.push(Candidate::described(branch, &row.value));
                }
                candidates
            }
            SourceKind::Repo => {
                let mut candidates = Vec::with_capacity(2);
                if !row.value.is_empty() {
                    candidates.push(row.clone());
                }
                if let Some(path) = row.description.as_deref() {
                    candidates.push(Candidate::described(path, &row.value));
                }
                candidates
            }
            SourceKind::Host => {
                let Some(alias) = row.value.strip_prefix("host:") else {
                    continue;
                };
                if alias.is_empty() {
                    continue;
                }
                let alias = alias.to_owned();
                vec![Candidate::described(
                    alias,
                    row.description.unwrap_or_default(),
                )]
            }
            _ => vec![row],
        };
        for candidate in aliases {
            if !super::candidate::sanitize_value(&candidate.value)
                || !candidate.value.starts_with(current)
                || !seen.insert(candidate.value.clone())
            {
                continue;
            }
            out.push(candidate);
            if out.len() >= super::MAX_CANDIDATES || expired() {
                break;
            }
        }
    }
    out
}

// ── config-derived ───────────────────────────────────────────────────────────

/// Candidates a config-derived kind yields for `cfg`. A pure function over the
/// config struct: no I/O, so the whole family unit-tests off `Config::default`
/// plus a literal.
pub fn config_candidates(kind: SourceKind, cfg: &Config) -> Vec<Candidate> {
    match kind {
        SourceKind::Env => cfg.env.keys().map(Candidate::new).collect(),
        SourceKind::Profile => cfg.profiles.keys().map(Candidate::new).collect(),
        SourceKind::Agent => cfg
            .agents
            .iter()
            .map(|a| Candidate::described(&a.name, &a.command))
            .collect(),
        SourceKind::Tool => cfg
            .tools
            .iter()
            .map(|t| Candidate::described(&t.name, &t.command))
            .collect(),
        SourceKind::Automation => cfg
            .effective_automations()
            .rules
            .iter()
            .map(|rule| Candidate::described(&rule.name, &rule.when))
            .collect(),
        SourceKind::Plugin => cfg
            .plugins
            .iter()
            .map(|p| Candidate::described(p.manifest.id.as_str(), &p.manifest.name))
            .collect(),
        SourceKind::Stage => cfg
            .pipeline
            .stages
            .iter()
            .filter_map(|s| s.stage_name().map(|n| Candidate::described(n, &s.agent)))
            .collect(),
        SourceKind::McpServer => cfg.mcp_servers.keys().map(Candidate::new).collect(),
        SourceKind::InboxAccount => cfg
            .inbox
            .accounts
            .iter()
            .map(|a| Candidate::described(&a.name, a.kind.as_str()))
            .collect(),
        SourceKind::ConfigKey => config_key_candidates(cfg),
        _ => Vec::new(),
    }
}

/// Every dotted key `thegn config get|set` (and `--set KEY=VALUE`) accepts,
/// derived from the config inspection tree so it can never drift from the
/// struct. Both leaves (`theme.accent`) and the tables above them (`theme`) are
/// offered — `config get theme` prints the whole table.
///
/// The serialization alone misses every top-level table that is
/// `skip_serializing_if = "is_empty"` and unset (`profiles`, `profile_order`,
/// `env`, `identities`, …), so the top-level property names of the config's
/// JSON schema are merged in: those keys are valid whether or not this config
/// sets them.
pub fn config_key_candidates(cfg: &Config) -> Vec<Candidate> {
    let mut out = Vec::new();
    if let Some(value) = cfg.inspection_tree() {
        flatten_keys(&value, &mut String::new(), &mut out);
    }
    let seen: std::collections::HashSet<String> = out.iter().map(|c| c.value.clone()).collect();
    out.extend(
        schema_root_keys()
            .iter()
            .filter(|key| !seen.contains(key.as_str()))
            .map(Candidate::new),
    );
    out
}

/// Top-level property names of `schema_for!(Config)`, generated once per
/// process (a completion request is one process, so at most once per `<TAB>`).
fn schema_root_keys() -> &'static [String] {
    static KEYS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| {
        let schema = schemars::schema_for!(Config);
        schema
            .as_value()
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .map(|props| {
                props
                    .keys()
                    .filter(|k| !k.is_empty() && !k.contains('.'))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Depth-first walk emitting `a`, `a.b`, `a.b.c`. Arrays are leaves: their
/// elements are addressed by index, which is not a thing `config set` takes.
/// A map key containing `.` (or empty) is skipped with its subtree: its dotted
/// path would be ambiguous with a nested key and `config set` cannot address
/// it.
fn flatten_keys(value: &serde_json::Value, prefix: &mut String, out: &mut Vec<Candidate>) {
    let serde_json::Value::Object(map) = value else {
        return;
    };
    for (k, v) in map {
        if k.is_empty() || k.contains('.') {
            continue;
        }
        let base = prefix.len();
        if base > 0 {
            prefix.push('.');
        }
        prefix.push_str(k);
        out.push(Candidate::new(prefix.as_str()));
        flatten_keys(v, prefix, out);
        prefix.truncate(base);
    }
}

/// A [`CompletionSource`] over an already-loaded config. Borrowed, so the host
/// loads the config at most once per request no matter how many config-derived
/// slots are involved.
pub struct ConfigSource<'a> {
    kind: SourceKind,
    cfg: &'a Config,
}

impl<'a> ConfigSource<'a> {
    pub fn new(kind: SourceKind, cfg: &'a Config) -> Self {
        debug_assert!(kind.reads_config(), "{kind:?} is not a config-derived kind");
        Self { kind, cfg }
    }
}

impl CompletionSource for ConfigSource<'_> {
    fn kind(&self) -> SourceKind {
        self.kind
    }

    fn candidates(&self, current: &str, deadline: &Deadline) -> Vec<Candidate> {
        if deadline.expired() {
            return Vec::new();
        }
        match self.kind {
            SourceKind::Profile => profile_candidates(self.cfg, current, deadline),
            kind => config_candidates(kind, self.cfg),
        }
    }
}

/// Process profiles `--profile` can select: the `[profiles.<name>]` config
/// tables merged with the profile roots that exist on disk under
/// `<base>/profiles/`. A profile created by `thegn --profile work` has a root
/// but usually no config table, so the config alone misses the common case.
pub fn profile_candidates(cfg: &Config, current: &str, deadline: &Deadline) -> Vec<Candidate> {
    // The completion path has run `profile::reroot` for any selected profile
    // other than the value currently under the cursor, so step back out of the
    // active root.
    let base = crate::profile::base_for(&crate::profile::active());
    profile_candidates_from_dir(cfg, &base.join("profiles"), current, deadline)
}

/// The listing is read-only and bounded (like the theme source): it never
/// creates `profiles/`, inspects at most `MAX_PROFILE_DIR_ENTRIES` entries
/// and keeps at most `MAX_PROFILE_DIRS` names. Only directories whose name
/// is already the normalized selector are offered — anything else would not
/// select that directory when typed back.
fn profile_candidates_from_dir(
    cfg: &Config,
    dir: &Path,
    current: &str,
    deadline: &Deadline,
) -> Vec<Candidate> {
    let mut names: std::collections::BTreeSet<String> = cfg
        .profiles
        .keys()
        .filter(|name| name.starts_with(current))
        .cloned()
        .collect();
    let mut on_disk = std::collections::BTreeSet::new();
    let is_real_directory =
        std::fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.file_type().is_dir());
    if is_real_directory
        && !deadline.expired()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.take(MAX_PROFILE_DIR_ENTRIES).flatten() {
            if deadline.expired() {
                break;
            }
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !name.starts_with(current)
                || name == "default"
                || crate::profile::normalize_name(&name) != name
            {
                continue;
            }
            on_disk.insert(name);
            if on_disk.len() > MAX_PROFILE_DIRS {
                on_disk.pop_last();
            }
        }
    }
    names.extend(on_disk);
    names.into_iter().map(Candidate::new).collect()
}

// ── in-process ───────────────────────────────────────────────────────────────

/// The selectable merged built-in and local theme catalog, read under a fresh
/// budget from the environment. A caller that already holds the request's
/// [`Deadline`] uses [`theme_candidates_within`] instead.
pub fn theme_candidates() -> Vec<Candidate> {
    theme_candidates_within(&Deadline::from_env())
}

/// The selectable merged built-in and local theme catalog, giving up on the
/// local theme directory once `deadline` expires.
pub fn theme_candidates_within(deadline: &Deadline) -> Vec<Candidate> {
    theme_candidates_from_dir(&crate::util::thegn_config_dir().join("themes"), deadline)
}

/// The local theme files are up to `MAX_THEME_FILES` reads and TOML parses.
/// `expired` is checked between operations: before the scan, per directory
/// entry, before each file open, after each read before parsing, and after the
/// file loop before collision counting. Expiry yields the built-in presets
/// alone rather than a partial local list: which local themes are selectable
/// depends on all of them (colliding names and ids hide each other), so a
/// prefix of the scan could offer a theme the full scan would hide.
fn theme_candidates_from_dir(dir: &Path, deadline: &Deadline) -> Vec<Candidate> {
    let mut expired = || deadline.expired();
    let mut normalize: fn(&str) -> String = crate::theme_identity::identity;
    theme_candidates_from_dir_with(dir, &mut expired, &mut normalize)
}

fn theme_candidates_from_dir_with(
    dir: &Path,
    expired: &mut impl FnMut() -> bool,
    normalize: &mut impl FnMut(&str) -> String,
) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = crate::theme::PRESETS
        .iter()
        .map(|p| Candidate::new(*p))
        .collect();
    if expired() {
        return out;
    }
    let mut identities: std::collections::HashSet<String> = crate::theme::PRESETS
        .iter()
        .map(|name| normalize(name))
        .collect();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut paths = BinaryHeap::with_capacity(MAX_THEME_FILES + 1);
    for entry in entries.flatten() {
        if expired() {
            return out;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml")
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        if paths.len() < MAX_THEME_FILES {
            paths.push(path);
        } else if paths
            .peek()
            .is_some_and(|largest| path.as_path() < largest.as_path())
        {
            paths.pop();
            paths.push(path);
        }
    }
    let mut paths = paths.into_vec();
    paths.sort();
    let mut users = Vec::new();
    for path in paths {
        if expired() {
            return out;
        }
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let size = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
        if size > MAX_THEME_FILE_BYTES {
            continue;
        }
        let mut bytes = Vec::with_capacity(size.min(MAX_THEME_FILE_BYTES + 1));
        if file
            .by_ref()
            .take((MAX_THEME_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() > MAX_THEME_FILE_BYTES
        {
            continue;
        }
        if expired() {
            return out;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(theme) = crate::theme_user::UserTheme::from_toml(text) else {
            continue;
        };
        let identity = normalize(&theme.meta.name);
        let expected = format!("{identity}.toml");
        if !identity.is_empty()
            && path.file_name().and_then(|name| name.to_str()) == Some(expected.as_str())
            // `identities` holds exactly the preset identities here, so this is
            // `theme_identity::is_builtin` without re-normalising every preset
            // name once per local theme file.
            && !identities.contains(&identity)
        {
            users.push((identity, theme));
        }
    }
    if expired() {
        return out;
    }
    let mut identity_counts = std::collections::HashMap::<String, usize>::new();
    let mut id_counts = std::collections::HashMap::<crate::theme_identity::ThemeId, usize>::new();
    for (identity, theme) in &users {
        *identity_counts.entry(identity.clone()).or_default() += 1;
        *id_counts.entry(theme.id()).or_default() += 1;
    }
    let mut names = users
        .into_iter()
        .filter(|(identity, theme)| {
            identity_counts.get(identity) == Some(&1)
                && id_counts.get(&theme.id()) == Some(&1)
                && identities.insert(identity.clone())
        })
        .map(|(_, theme)| theme.meta.name)
        .collect::<Vec<_>>();
    names.sort();
    out.extend(names.into_iter().map(Candidate::new));
    out
}

/// Capability ids, from the one capability catalog. This is the right direction
/// of projection: completion consumes the catalog, it does not add a row to it.
pub fn capability_candidates() -> Vec<Candidate> {
    crate::capability::CATALOG
        .iter()
        .map(|c| Candidate::described(c.id.as_str(), c.summary))
        .collect()
}

/// Bindable action ids, from the keymap registry.
pub fn action_candidates() -> Vec<Candidate> {
    crate::keymap::BUILTINS
        .iter()
        .map(|a| Candidate::described(a.id, a.menu_label))
        .collect()
}

/// Embedded skill package names. User directories remain host-owned and are
/// not traversed by a shell keypress.
pub fn skill_candidates() -> Vec<Candidate> {
    crate::skills::SkillRegistry::embedded()
        .map(|registry| {
            registry
                .iter()
                .map(|(name, skill)| Candidate::described(name, &skill.description))
                .collect()
        })
        .unwrap_or_default()
}

/// Candidates for a kind that needs neither the DB nor the config, under a
/// fresh budget from the environment.
pub fn in_process_candidates(kind: SourceKind) -> Vec<Candidate> {
    in_process_candidates_within(kind, &Deadline::from_env())
}

/// Candidates for a kind that needs neither the DB nor the config. Only the
/// theme kind does I/O (the local theme directory), and it stops at `deadline`.
pub fn in_process_candidates_within(kind: SourceKind, deadline: &Deadline) -> Vec<Candidate> {
    match kind {
        SourceKind::Theme => theme_candidates_within(deadline),
        SourceKind::Capability => capability_candidates(),
        SourceKind::Action => action_candidates(),
        SourceKind::Skill => skill_candidates(),
        SourceKind::VoiceModel => ["tiny", "tiny.en", "base", "base.en", "small", "small.en"]
            .into_iter()
            .map(Candidate::new)
            .collect(),
        _ => Vec::new(),
    }
}

/// A [`CompletionSource`] for the in-process kinds: values produced on demand
/// under the request's deadline, or an explicit fixed list in tests.
pub struct StaticSource {
    kind: SourceKind,
    /// `None` for an in-process kind: its values are produced when asked for,
    /// under the request's deadline, not when the source is constructed.
    values: Option<Vec<Candidate>>,
}

impl StaticSource {
    /// The in-process source for `kind`. Constructing it does no work; the
    /// theme kind reads the local theme directory only in
    /// [`CompletionSource::candidates`], after the deadline check.
    pub fn new(kind: SourceKind) -> Self {
        Self { kind, values: None }
    }

    /// An explicit list (tests).
    pub fn with(kind: SourceKind, values: Vec<Candidate>) -> Self {
        Self {
            kind,
            values: Some(values),
        }
    }
}

impl CompletionSource for StaticSource {
    fn kind(&self) -> SourceKind {
        self.kind
    }

    fn candidates(&self, _current: &str, deadline: &Deadline) -> Vec<Candidate> {
        if deadline.expired() {
            return Vec::new();
        }
        match &self.values {
            Some(values) => values.clone(),
            None => in_process_candidates_within(self.kind, deadline),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::completion::candidate::refine;
    use crate::db::Db;

    fn budget() -> Deadline {
        Deadline::new(60_000)
    }

    fn expired() -> Deadline {
        Deadline::starting_at(
            std::time::Instant::now() - std::time::Duration::from_secs(1),
            1,
        )
    }

    /// A deadline predicate that turns true on its `at`th check (1-based), so
    /// scan expiry is deterministic rather than timing-dependent.
    fn expires_on_check(at: usize) -> impl FnMut() -> bool {
        let mut checks = 0;
        move || {
            checks += 1;
            checks >= at
        }
    }

    #[test]
    fn config_keys_complete_with_the_default_budget() {
        let cfg = crate::config::Config::default();
        let deadline = Deadline::new(crate::completion::DEFAULT_BUDGET_MS);
        let keys =
            ConfigSource::new(SourceKind::ConfigKey, &cfg).candidates("theme.acc", &deadline);
        assert!(keys.iter().any(|key| key.value == "theme.accent"));
        let placement_keys = config_key_candidates(&cfg);
        for key in [
            "placement.mode",
            "placement.pack_strategy",
            "placement.on_exhaustion",
        ] {
            assert!(
                placement_keys
                    .iter()
                    .any(|candidate| candidate.value == key),
                "missing effective placement preference completion for {key}"
            );
        }
    }

    /// A seeded temp DB, built through the real `Db::open_at` path (the
    /// `db_tests.rs` fixture shape) so the schema is genuinely the current one.
    fn seeded() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state/thegn.db");
        {
            let db = Db::open_at(&path).expect("open");
            let conn = db.conn();
            conn.execute(
                "INSERT INTO worktrees (worktree, session_name, tab_name, repo_path, branch, created_at) \
                 VALUES ('/wt/alpha', 's', 'alpha', '/code/alpha', 'tg/alpha', 20)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO worktrees (worktree, session_name, tab_name, repo_path, branch, created_at) \
                 VALUES ('/wt/beta', 's', 'beta', '/code/beta', '', 10)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO repos (path, name, last_opened) VALUES ('/code/alpha', 'alpha', 20)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO repos (path, name, last_opened) VALUES ('/code/beta', '', 10)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO hosts (host_id, name, last_used) \
                 VALUES ('host:build-host-1', 'build-host-1', 5)",
                [],
            )
            .unwrap();
            // Host rows no `host <verb>` can address: the local host, an inline
            // `[env.*.ssh]` target and a cloud template have no config alias.
            for id in [
                "local",
                "anon-ssh:me@build-host-2:22",
                "cloud:sprites/base",
                "host:",
            ] {
                conn.execute(
                    "INSERT INTO hosts (host_id, name, last_used) VALUES (?1, 'x', 9)",
                    [id],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO session_leases (session_id, daemon_id, kind, created_at, expires_at) \
                 VALUES ('live-1', 'd', 'relay', 1, NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_leases (session_id, daemon_id, kind, created_at, expires_at) \
                 VALUES ('gone-1', 'd', 'relay', 1, 1)",
                [],
            )
            .unwrap();
        }
        (dir, path)
    }

    fn values(kind: SourceKind, path: &Path, current: &str) -> Vec<String> {
        let src = DbSource::at(kind, path);
        refine(src.candidates(current, &budget()), current)
            .into_iter()
            .map(|c| c.value)
            .collect()
    }

    #[test]
    fn worktrees_offer_paths_and_their_recorded_branches() {
        let (_d, path) = seeded();
        let all = values(SourceKind::Worktree, &path, "");
        assert!(all.contains(&"/wt/alpha".to_string()));
        assert!(all.contains(&"/wt/beta".to_string()));
        // The branch column is offered too — `wt rm` takes either — and the
        // empty branch on /wt/beta does not become a blank candidate.
        assert!(all.contains(&"tg/alpha".to_string()));
        assert!(!all.iter().any(String::is_empty));
        // Newest first.
        assert_eq!(all[0], "/wt/alpha");
        assert_eq!(values(SourceKind::Worktree, &path, "tg/"), ["tg/alpha"]);
    }

    #[test]
    fn repos_offer_names_and_paths() {
        let (_d, path) = seeded();
        let all = values(SourceKind::Repo, &path, "");
        assert!(all.contains(&"alpha".to_string()));
        assert!(all.contains(&"/code/alpha".to_string()));
        // The name-less row still completes by path, and never as "".
        assert!(all.contains(&"/code/beta".to_string()));
        assert!(!all.iter().any(String::is_empty));
    }

    #[test]
    fn an_old_matching_row_survives_the_row_cap() {
        // Regression: rows were capped at MAX_CANDIDATES * 4 BEFORE prefix
        // filtering, so with enough newer worktrees an older one (or its
        // branch) could never be completed, whatever the user typed.
        let (_d, path) = seeded();
        {
            let db = Db::open_at(&path).expect("open");
            let conn = db.conn();
            conn.execute(
                "INSERT INTO worktrees (worktree, session_name, tab_name, repo_path, branch, created_at) \
                 VALUES ('/old/target', 's', 'target', '/code/t', 'tg/target', 0)",
                [],
            )
            .unwrap();
            let n = super::super::MAX_CANDIDATES * 4 + 10;
            for i in 0..n {
                conn.execute(
                    "INSERT INTO worktrees (worktree, session_name, tab_name, repo_path, branch, created_at) \
                     VALUES (?1, 's', 'x', '/code/x', NULL, ?2)",
                    rusqlite::params![format!("/wt/new-{i:05}"), 1000 + i as i64],
                )
                .unwrap();
            }
        }
        assert_eq!(
            values(SourceKind::Worktree, &path, "/old/"),
            ["/old/target"]
        );
        assert_eq!(values(SourceKind::Worktree, &path, "tg/tar"), ["tg/target"]);
    }

    #[test]
    fn repo_alias_duplicates_do_not_consume_the_completion_cap() {
        let (_d, path) = seeded();
        {
            let db = Db::open_at(&path).expect("open");
            let conn = db.conn();
            conn.execute("DELETE FROM repos", []).unwrap();
            for index in 0..800 {
                conn.execute(
                    "INSERT INTO repos (path, name, last_opened) VALUES (?1, 'shared', ?2)",
                    rusqlite::params![format!("/code/shared-{index:04}"), 10_000 - index],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO repos (path, name, last_opened) VALUES ('/code/shadow', 'shadow', 0)",
                [],
            )
            .unwrap();
        }
        assert_eq!(values(SourceKind::Repo, &path, "sha"), ["shared", "shadow"]);
    }

    #[test]
    fn host_descriptions_are_metadata_not_selectable_prefix_matches() {
        let (_d, path) = seeded();
        assert!(
            DbSource::at(SourceKind::Host, &path)
                .candidates("ssh", &budget())
                .is_empty()
        );
        assert_eq!(values(SourceKind::Host, &path, "build-"), ["build-host-1"]);
    }

    #[test]
    fn hosts_complete_the_alias_the_host_verbs_take_not_the_stored_id() {
        // Regression: the source offered `hosts.host_id` verbatim. Every
        // `host <verb> <name>` slot resolves its argument as a `[host.<name>]`
        // alias (`HostId::named(name)` / `Config::host_binding(name)`), so an
        // accepted `host:build-host-1` became `host:host:build-host-1` and the
        // verb failed. The stored id does not encode an alias: `local`,
        // `anon-ssh:…` and `cloud:…` rows have none, and a configured cloud
        // host resolves to `HostId::cloud`, so its alias is a remaining gap
        // needing config context.
        let (_d, path) = seeded();
        let hosts = values(SourceKind::Host, &path, "");
        assert_eq!(hosts, ["build-host-1"]);
        for alias in &hosts {
            let reconstructed = crate::host::HostId::named(alias);
            assert_eq!(
                reconstructed.as_str(),
                "host:build-host-1",
                "{alias} must reconstruct the seeded host id"
            );
            let parsed = crate::host::HostId::parse(reconstructed.as_str());
            assert_eq!(parsed, Some(reconstructed));
        }
        // The stored id spelling completes nothing.
        assert!(values(SourceKind::Host, &path, "host:").is_empty());
        assert!(values(SourceKind::Host, &path, "anon-").is_empty());
    }

    #[test]
    fn host_ids_with_embedded_nul_do_not_alias_another_host() {
        let (_d, path) = seeded();
        {
            let db = Db::open_at(&path).expect("open");
            let conn = db.conn();
            let poisoned = "host:gpu\0other";
            conn.execute(
                "INSERT INTO hosts (host_id, name, last_used) VALUES (?1, 'x', 100)",
                [poisoned],
            )
            .unwrap();
        }
        assert!(values(SourceKind::Host, &path, "gpu").is_empty());
        assert_eq!(values(SourceKind::Host, &path, ""), ["build-host-1"]);
    }

    #[test]
    fn db_candidate_collection_stops_when_its_budget_expires() {
        let consumed = std::cell::Cell::new(0);
        let rows = std::iter::from_fn(|| {
            consumed.set(consumed.get() + 1);
            Some(Ok(Candidate::new(format!("repo-{}", consumed.get()))))
        });
        let checks = std::cell::Cell::new(0);
        let out = collect_db_candidates(rows, SourceKind::Repo, "", || {
            checks.set(checks.get() + 1);
            checks.get() >= 3
        });
        assert_eq!(out.len(), 1);
        assert_eq!(consumed.get(), 1);
    }

    #[test]
    fn sessions_exclude_expired_leases_and_hosts_come_from_the_hosts_table() {
        let (_d, path) = seeded();
        assert_eq!(values(SourceKind::Session, &path, ""), ["live-1"]);
        let hosts = values(SourceKind::Host, &path, "");
        assert_eq!(hosts, ["build-host-1"]);
        let described = DbSource::at(SourceKind::Host, &path).candidates("", &budget());
        assert_eq!(described[0].description.as_deref(), Some("ssh"));
    }

    #[test]
    fn a_missing_or_unreadable_db_completes_nothing_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope/thegn.db");
        for kind in [
            SourceKind::Worktree,
            SourceKind::Repo,
            SourceKind::Session,
            SourceKind::Host,
        ] {
            assert!(
                DbSource::at(kind, &missing)
                    .candidates("", &budget())
                    .is_empty()
            );
        }
        // READ_ONLY without CREATE: the keypress left the filesystem alone.
        assert!(!missing.exists());
        assert!(!missing.parent().unwrap().exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        // A file that is not a database at all is the same non-event.
        let junk = dir.path().join("junk.db");
        std::fs::write(&junk, b"not a database").unwrap();
        assert!(
            DbSource::at(SourceKind::Repo, &junk)
                .candidates("", &budget())
                .is_empty()
        );
    }

    #[test]
    fn a_schema_without_the_expected_table_completes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("CREATE TABLE unrelated (x TEXT)", [])
            .unwrap();
        assert!(
            DbSource::at(SourceKind::Worktree, &path)
                .candidates("", &budget())
                .is_empty()
        );
    }

    #[test]
    fn an_expired_deadline_short_circuits_every_source() {
        let (_d, path) = seeded();
        let cfg = Config::default();
        assert!(
            DbSource::at(SourceKind::Repo, &path)
                .candidates("", &expired())
                .is_empty()
        );
        assert!(
            ConfigSource::new(SourceKind::Env, &cfg)
                .candidates("", &expired())
                .is_empty()
        );
        assert!(
            StaticSource::new(SourceKind::Theme)
                .candidates("", &expired())
                .is_empty()
        );
    }

    #[test]
    fn theme_completion_filters_junk_before_a_deterministic_file_cap() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..300 {
            std::fs::write(dir.path().join(format!("{index:03}-junk.txt")), b"junk").unwrap();
        }
        let cfg = Config::default();
        for index in 0..=MAX_THEME_FILES {
            let name = format!("user-{index:03}");
            let theme = crate::theme_user::UserTheme::from_palette(&name, &cfg.palette());
            std::fs::write(
                dir.path().join(format!("{name}.toml")),
                theme.to_toml().unwrap(),
            )
            .unwrap();
        }

        let candidates = theme_candidates_from_dir(dir.path(), &budget());
        let users = candidates
            .into_iter()
            .map(|candidate| candidate.value)
            .filter(|name| name.starts_with("user-"))
            .collect::<Vec<_>>();
        assert_eq!(users.len(), MAX_THEME_FILES);
        assert_eq!(users.first().map(String::as_str), Some("user-000"));
        assert_eq!(users.last().map(String::as_str), Some("user-255"));
        assert!(!users.iter().any(|name| name == "user-256"));
    }

    fn write_user_theme(dir: &Path, name: &str) {
        let theme = crate::theme_user::UserTheme::from_palette(name, &Config::default().palette());
        std::fs::write(dir.join(format!("{name}.toml")), theme.to_toml().unwrap()).unwrap();
    }

    fn scan_theme_dir_with_expiry(
        dir: &Path,
        mut expired: impl FnMut() -> bool,
    ) -> Vec<Candidate> {
        let mut normalize: fn(&str) -> String = crate::theme_identity::identity;
        theme_candidates_from_dir_with(dir, &mut expired, &mut normalize)
    }

    #[test]
    fn theme_completion_skips_the_local_directory_once_the_deadline_expired() {
        // Regression: the local theme scan (up to `MAX_THEME_FILES` reads and
        // TOML parses) ignored the request budget entirely.
        let dir = tempfile::tempdir().unwrap();
        write_user_theme(dir.path(), "user-late");
        let names = |deadline: &Deadline| {
            theme_candidates_from_dir(dir.path(), deadline)
                .into_iter()
                .map(|candidate| candidate.value)
                .collect::<Vec<_>>()
        };
        assert!(names(&budget()).iter().any(|name| name == "user-late"));
        // Out of budget: the presets alone, in their own order, nothing local.
        assert_eq!(names(&expired()), crate::theme::PRESETS);
    }

    #[test]
    fn theme_scan_expiring_after_the_final_files_read_yields_presets_only() {
        // Expiring after the final read but before parsing must discard the
        // local theme rather than parse it and return it alongside presets.
        let dir = tempfile::tempdir().unwrap();
        write_user_theme(dir.path(), "user-late");
        let names: Vec<_> = scan_theme_dir_with_expiry(dir.path(), expires_on_check(4))
            .into_iter()
            .map(|candidate| candidate.value)
            .collect();
        assert_eq!(names, crate::theme::PRESETS);
    }

    #[test]
    fn theme_scan_expiring_after_collecting_a_local_candidate_yields_presets_only() {
        // By the fifth check the local theme has been parsed and collected;
        // expiry before collision counting still returns presets alone.
        let dir = tempfile::tempdir().unwrap();
        write_user_theme(dir.path(), "user-late");
        let names: Vec<_> = scan_theme_dir_with_expiry(dir.path(), expires_on_check(5))
            .into_iter()
            .map(|candidate| candidate.value)
            .collect();
        assert_eq!(names, crate::theme::PRESETS);
    }

    #[test]
    fn theme_scan_checks_the_deadline_after_each_read_and_after_the_loop() {
        let dir = tempfile::tempdir().unwrap();
        write_user_theme(dir.path(), "user-late");
        let checks = std::cell::Cell::new(0);
        let visited = scan_theme_dir_with_expiry(dir.path(), || {
            checks.set(checks.get() + 1);
            false
        });
        assert!(
            visited
                .iter()
                .any(|candidate| candidate.value == "user-late")
        );
        // Initial + one entry + open + post-read + post-loop.
        assert_eq!(checks.get(), 5);
    }

    #[test]
    fn theme_scan_normalizes_presets_once_not_per_local_theme() {
        // Regression: the per-file `is_builtin` check re-normalized every
        // preset name for each local theme file. Only one normalization per
        // preset plus one per local file should happen.
        let dir = tempfile::tempdir().unwrap();
        write_user_theme(dir.path(), "user-one");
        write_user_theme(dir.path(), "user-two");
        let mut normalize_calls = 0usize;
        let mut expired = || false;
        let candidates = theme_candidates_from_dir_with(
            dir.path(),
            &mut expired,
            &mut |name: &str| {
                normalize_calls += 1;
                crate::theme_identity::identity(name)
            },
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.value == "user-one")
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.value == "user-two")
        );
        assert_eq!(
            normalize_calls,
            crate::theme::PRESETS.len() + 2,
            "preset identities must be normalized once, plus one per local file"
        );
    }

    #[test]
    fn static_theme_source_reads_the_theme_directory_lazily() {
        // Regression: `StaticSource::new(Theme)` read and parsed every local
        // theme at construction, before `candidates` could check the deadline.
        // A theme written after construction is only visible if the read
        // happens in `candidates`.
        let dir = tempfile::tempdir().unwrap();
        let themes = dir.path().join("themes");
        std::fs::create_dir(&themes).unwrap();
        let _g = crate::testenv::EnvGuard::set(&[(
            crate::util::THEGN_CONFIG_DIR_ENV,
            dir.path().to_str().unwrap(),
        )]);
        let source = StaticSource::new(SourceKind::Theme);
        write_user_theme(&themes, "user-lazy");
        assert!(source.candidates("", &expired()).is_empty());
        assert!(
            source
                .candidates("", &budget())
                .iter()
                .any(|candidate| candidate.value == "user-lazy")
        );
    }

    #[test]
    fn theme_completion_never_offers_a_local_file_claiming_a_preset_identity() {
        // Pins the built-in check now done against the preset identity set.
        let dir = tempfile::tempdir().unwrap();
        let preset = crate::theme::PRESETS[0];
        write_user_theme(dir.path(), preset);
        write_user_theme(dir.path(), "user-own");
        let candidates = theme_candidates_from_dir(dir.path(), &budget());
        assert_eq!(
            candidates.iter().filter(|c| c.value == preset).count(),
            1,
            "the preset is offered once, by the built-in list"
        );
        assert!(candidates.iter().any(|c| c.value == "user-own"));
        assert_eq!(
            candidates.len(),
            crate::theme::PRESETS.len() + 1,
            "{candidates:?}"
        );
    }

    #[test]
    fn theme_completion_filters_preset_claimant_before_id_collision_counting() {
        // A local file whose normalized name claims a preset identity is
        // filtered before persisted-ID counts. Otherwise it would collide with
        // a legitimate local theme sharing that ID and hide both.
        let dir = tempfile::tempdir().unwrap();
        let preset = crate::theme::PRESETS[0];
        let cfg = Config::default();
        let claimant_name = preset.to_uppercase();
        assert_ne!(claimant_name, preset);
        assert_eq!(crate::theme_identity::identity(&claimant_name), preset);
        let mut claimant =
            crate::theme_user::UserTheme::from_palette(claimant_name, &cfg.palette());
        let legitimate = crate::theme_user::UserTheme::from_palette("user-local", &cfg.palette());
        claimant.meta.id = legitimate.meta.id.clone();
        std::fs::write(
            dir.path().join(format!("{preset}.toml")),
            claimant.to_toml().unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("user-local.toml"),
            legitimate.to_toml().unwrap(),
        )
        .unwrap();

        let candidates = theme_candidates_from_dir(dir.path(), &budget());
        let names: Vec<&str> = candidates.iter().map(|c| c.value.as_str()).collect();
        assert!(names.contains(&"user-local"), "{names:?}");
        assert_eq!(names.iter().filter(|name| **name == preset).count(), 1);
        assert_eq!(names.len(), crate::theme::PRESETS.len() + 1, "{names:?}");
    }

    #[test]
    fn theme_completion_excludes_distinct_names_with_a_duplicate_persisted_id() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        let mut first = crate::theme_user::UserTheme::from_palette("first", &cfg.palette());
        let mut second = crate::theme_user::UserTheme::from_palette("second", &cfg.palette());
        second.meta.id = first.meta.id.clone();
        first.meta.name = "First Theme".into();
        second.meta.name = "Second Theme".into();
        std::fs::write(
            dir.path().join("first-theme.toml"),
            first.to_toml().unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("second-theme.toml"),
            second.to_toml().unwrap(),
        )
        .unwrap();

        let candidates = theme_candidates_from_dir(dir.path(), &budget());
        assert!(!candidates.iter().any(|candidate| {
            candidate.value == "First Theme" || candidate.value == "Second Theme"
        }));
    }

    #[test]
    fn db_source_kind_round_trips_and_unknown_kinds_are_inert() {
        let (_d, path) = seeded();
        let src = DbSource::at(SourceKind::Repo, &path);
        assert_eq!(src.kind(), SourceKind::Repo);
        // Constructed past the debug assert (release builds), a non-DB kind has
        // no query and completes nothing rather than panicking on a <TAB>.
        let bogus = DbSource {
            kind: SourceKind::Theme,
            path,
        };
        assert!(bogus.candidates("", &budget()).is_empty());
    }

    #[test]
    fn config_sources_are_pure_over_the_config_struct() {
        let mut cfg = Config::default();
        cfg.env.insert("nix".into(), Default::default());
        cfg.env.insert("docker".into(), Default::default());
        cfg.profiles.insert("work".into(), Default::default());
        cfg.mcp_servers.insert("git".into(), Default::default());
        let named = |name: &str, command: &str| crate::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: name.into(),
            command: command.into(),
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
        };
        cfg.agents.push(named("claude", "claude --dangerously"));
        cfg.tools.push(named("lazygit", "lazygit"));
        cfg.automations
            .rules
            .push(crate::config_automations::AutomationRuleConfig {
                name: "notify-on-done".into(),
                when: "agent_finished".into(),
                ..Default::default()
            });

        let names = |k| {
            config_candidates(k, &cfg)
                .into_iter()
                .map(|c| c.value)
                .collect::<Vec<_>>()
        };
        // BTreeMap order: deterministic, which is what a shell list wants.
        assert_eq!(names(SourceKind::Env), ["docker", "nix"]);
        assert_eq!(names(SourceKind::Profile), ["work"]);
        assert_eq!(names(SourceKind::McpServer), ["git"]);
        assert!(names(SourceKind::InboxAccount).is_empty());
        assert_eq!(names(SourceKind::Agent), ["claude"]);
        assert_eq!(names(SourceKind::Tool), ["lazygit"]);
        assert_eq!(names(SourceKind::Automation), ["notify-on-done"]);
        assert_eq!(
            config_candidates(SourceKind::Agent, &cfg)[0]
                .description
                .as_deref(),
            Some("claude --dangerously")
        );
        // A kind this family does not serve is empty, not a panic.
        assert!(config_candidates(SourceKind::Worktree, &cfg).is_empty());
        assert!(config_candidates(SourceKind::Plugin, &cfg).is_empty());

        let src = ConfigSource::new(SourceKind::Env, &cfg);
        assert_eq!(src.kind(), SourceKind::Env);
        assert_eq!(src.candidates("", &budget()).len(), 2);
    }

    #[test]
    fn profile_completion_merges_on_disk_profile_roots_with_config_tables() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        // `thegn --profile work` creates a root but no `[profiles.work]` table.
        std::fs::create_dir_all(profiles.join("work")).unwrap();
        std::fs::create_dir_all(profiles.join("shared")).unwrap();
        // Junk the selector could never name back is not offered.
        std::fs::create_dir_all(profiles.join("Not A Slug")).unwrap();
        std::fs::write(profiles.join("stray-file"), "").unwrap();
        let mut cfg = Config::default();
        cfg.profiles.insert("shared".into(), Default::default());
        cfg.profiles
            .insert("keybinds-only".into(), Default::default());

        let names: Vec<String> = profile_candidates_from_dir(&cfg, &profiles, "", &budget())
            .into_iter()
            .map(|c| c.value)
            .collect();
        assert_eq!(names, ["keybinds-only", "shared", "work"]);

        // A missing `profiles/` completes the config tables and creates nothing.
        let missing = dir.path().join("absent").join("profiles");
        let names: Vec<String> = profile_candidates_from_dir(&cfg, &missing, "", &budget())
            .into_iter()
            .map(|c| c.value)
            .collect();
        assert_eq!(names, ["keybinds-only", "shared"]);
        assert!(!dir.path().join("absent").exists());
    }

    #[test]
    fn profile_dir_listing_is_capped_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..MAX_PROFILE_DIRS + 5 {
            std::fs::create_dir(dir.path().join(format!("p{i:04}"))).unwrap();
        }
        let names: Vec<String> =
            profile_candidates_from_dir(&Config::default(), dir.path(), "", &budget())
                .into_iter()
                .map(|c| c.value)
                .collect();
        assert_eq!(names.len(), MAX_PROFILE_DIRS);
        assert_eq!(names.first().map(String::as_str), Some("p0000"));
        assert_eq!(
            names.last().cloned(),
            Some(format!("p{:04}", MAX_PROFILE_DIRS - 1))
        );
    }

    #[test]
    fn profile_dir_prefix_is_applied_before_the_retention_cap() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..MAX_PROFILE_DIRS {
            std::fs::create_dir(dir.path().join(format!("a{i:04}"))).unwrap();
        }
        std::fs::create_dir(dir.path().join("work")).unwrap();

        let names: Vec<String> =
            profile_candidates_from_dir(&Config::default(), dir.path(), "w", &budget())
                .into_iter()
                .map(|candidate| candidate.value)
                .collect();
        assert_eq!(names, ["work"]);

        let expired: Vec<String> =
            profile_candidates_from_dir(&Config::default(), dir.path(), "w", &Deadline::new(0))
                .into_iter()
                .map(|candidate| candidate.value)
                .collect();
        assert!(expired.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn profile_dir_listing_rejects_a_symlinked_profiles_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(outside.join("work")).unwrap();
        let profiles = dir.path().join("profiles");
        symlink(&outside, &profiles).unwrap();

        let names: Vec<String> =
            profile_candidates_from_dir(&Config::default(), &profiles, "", &budget())
                .into_iter()
                .map(|candidate| candidate.value)
                .collect();
        assert!(names.is_empty());
    }

    #[test]
    fn empty_by_default_tables_still_complete_as_config_keys() {
        let cfg = Config::default();
        let keys: Vec<String> = config_key_candidates(&cfg)
            .into_iter()
            .map(|c| c.value)
            .collect();
        // `skip_serializing_if = "is_empty"` drops these from a default
        // config's serialization, but each is a valid `config get|set` key.
        for key in ["profiles", "profile_order", "env", "identities"] {
            assert!(keys.iter().any(|k| k == key), "missing {key}");
        }
        // Merged, not duplicated.
        let mut sorted = keys.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), keys.len());
        let profile_keys: Vec<String> = refine(config_key_candidates(&cfg), "prof")
            .into_iter()
            .map(|c| c.value)
            .collect();
        assert!(profile_keys.contains(&"profile_order".to_string()));
        // A suggested key is usable by the same config lookup path in both
        // JSON and text mode; omitted empty arrays resolve to their typed value.
        assert_eq!(cfg.value_at("profile_order"), Some(serde_json::json!([])));
        assert_eq!(cfg.get_dotted("profile_order").as_deref(), Some(""));
        assert_eq!(cfg.value_at("unknown_config_key"), None);
        assert_eq!(cfg.value_at("profiles.unknown"), None);
    }

    #[test]
    fn dotted_map_keys_are_not_offered_as_ambiguous_paths() {
        let mut out = Vec::new();
        flatten_keys(
            &serde_json::json!({"env": {"a.b": {"c": 1}, "plain": {"c": 1}}}),
            &mut String::new(),
            &mut out,
        );
        let vals: Vec<&str> = out.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(vals, ["env", "env.plain", "env.plain.c"]);
    }

    #[test]
    fn config_keys_come_from_the_config_struct_itself() {
        let cfg = Config::default();
        let keys: Vec<String> = config_key_candidates(&cfg)
            .into_iter()
            .map(|c| c.value)
            .collect();
        // Both the table and its leaves are addressable.
        assert!(keys.contains(&"theme".to_string()));
        assert!(keys.contains(&"theme.accent".to_string()));
        assert!(keys.contains(&"theme.colors".to_string()));
        assert!(keys.contains(&"base_branch".to_string()));
        // Every key is dotted, never padded, never empty.
        for k in &keys {
            assert!(
                !k.is_empty() && !k.starts_with('.') && !k.ends_with('.'),
                "{k}"
            );
        }
        // Prefix filtering is what makes the (large) list usable.
        let themed = refine(config_key_candidates(&cfg), "theme.");
        assert!(themed.len() >= 5);
        assert!(themed.iter().all(|c| c.value.starts_with("theme.")));
    }

    #[test]
    fn flatten_keys_ignores_non_object_roots() {
        let mut out = Vec::new();
        flatten_keys(&serde_json::json!(["a", "b"]), &mut String::new(), &mut out);
        assert!(out.is_empty());
        // Arrays are leaves: `[[agents]]` completes as `agents`, not `agents.0`.
        let mut out = Vec::new();
        flatten_keys(
            &serde_json::json!({"agents": [{"name": "x"}], "t": {"k": 1}}),
            &mut String::new(),
            &mut out,
        );
        let vals: Vec<&str> = out.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(vals, ["agents", "t", "t.k"]);
    }

    #[test]
    fn in_process_sources_project_the_existing_catalogs() {
        let themes: Vec<String> = theme_candidates().into_iter().map(|c| c.value).collect();
        assert!(themes.contains(&"prism".to_string()));
        assert!(themes.len() >= crate::theme::PRESETS.len());

        let caps = capability_candidates();
        assert_eq!(caps.len(), crate::capability::CATALOG.len());
        assert!(caps.iter().any(|c| c.value == "sessions.list"));
        assert!(caps.iter().all(|c| c.description.is_some()));

        let actions = action_candidates();
        assert_eq!(actions.len(), crate::keymap::BUILTINS.len());
        assert!(actions.iter().any(|c| c.value == "new-worktree"));

        let skills = skill_candidates();
        assert_eq!(
            skills.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            ["lead", "mq", "pipeline", "supervise", "thegn"]
        );
        assert!(skills.iter().all(|c| c.description.is_some()));

        assert_eq!(
            in_process_candidates(SourceKind::Theme)
                .iter()
                .filter(|candidate| crate::theme::PRESETS.contains(&candidate.value.as_str()))
                .count(),
            crate::theme::PRESETS.len()
        );
        assert!(in_process_candidates(SourceKind::Worktree).is_empty());

        let s = StaticSource::new(SourceKind::Capability);
        assert_eq!(s.kind(), SourceKind::Capability);
        assert_eq!(s.candidates("", &budget()).len(), caps.len());
        let explicit = StaticSource::with(SourceKind::Action, vec![Candidate::new("x")]);
        assert_eq!(explicit.candidates("", &budget()).len(), 1);
    }

    #[test]
    fn state_db_path_lives_under_the_state_home() {
        // Not spelled out as a literal: `xdg_state_home` is per-OS, and this
        // module must not grow a platform `#[cfg]` to assert its own path.
        let p = state_db_path();
        assert!(p.ends_with("thegn/thegn.db"), "{}", p.display());
        assert_eq!(p, crate::util::xdg_state_home().join("thegn/thegn.db"));
        // `DbSource::new` is `at(kind, state_db_path())` and opens nothing until
        // it is asked for candidates, so constructing one here is free.
        assert_eq!(DbSource::new(SourceKind::Repo).kind(), SourceKind::Repo);
    }
}
