//! The usage-tracker I/O seam (roadmap V 300): find each harness's credential
//! homes, read their local state, and hand the bytes to the pure parsers in
//! [`thegn_core::usage`]. This is the untested-by-coverage edge (filesystem +
//! network); the parsing/formatting/discovery logic it feeds is unit-tested in
//! core.
//!
//! Graceful degradation is the whole contract: [`gather`] **never errors**. A
//! missing file, a disabled provider, a network failure, or an unparseable body
//! all yield that account as [`thegn_core::usage::UsageState::Unavailable`] with a short reason,
//! mirroring orca's `unavailable` bar. Accounts are independent — one failing
//! never hides the others.
//!
//! **Per credential home, not per provider.** Both Codex and Claude Code locate
//! their entire credential home from one env var (`CODEX_HOME` /
//! `CLAUDE_CONFIG_DIR`), which is how a machine ends up with several logins side
//! by side — thegn's own `[[accounts]]` switcher works by pointing those vars at
//! different directories, and Claude Code's `--profile` convention parks them
//! under `~/.claude-profiles/`. So the homes are enumerated
//! (`candidate_homes`) and each is gathered separately; reading only the one
//! home the env var currently points at would show one account out of eight.
//!
//! Source per provider: **Codex** first reads the latest local rollout's
//! `token_count` rate-limit snapshot, then can ask its local `codex app-server`
//! when live consent is enabled; **Claude** reads the documented status-line
//! JSON snapshot; **Antigravity** uses its opt-in local-token quota request.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use thegn_core::account;
use thegn_core::config::UsageConfig;
use thegn_core::usage::{self, AccountUsage, HomeCandidate, HomeOrigin, UsageHome};

/// Anthropic's undocumented per-account usage endpoint, available only behind
/// the separate, explicit unsupported-source consent.
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// Google Cloud Code quota summary (the closed-app path Antigravity companions use).
const ANTIGRAVITY_QUOTA_URL: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";
/// Cap every live fetch so a hung endpoint can't wedge the gather thread.
const FETCH_TIMEOUT: Duration = Duration::from_secs(6);
/// How many live per-account fetches run at once. Small on purpose: this is a
/// background poll against someone else's rate-limited endpoint, and eight
/// simultaneous requests to ask "am I near my limit" would be a poor joke.
const FETCH_CONCURRENCY: usize = 4;
static CLAUDE_IDENTITY_CACHE: OnceLock<Mutex<HashMap<PathBuf, thegn_core::usage::ClaudeIdentity>>> =
    OnceLock::new();

fn resolve_identity(
    home: &Path,
    parsed: Option<thegn_core::usage::ClaudeIdentity>,
    cache: &mut HashMap<PathBuf, thegn_core::usage::ClaudeIdentity>,
) -> Option<thegn_core::usage::ClaudeIdentity> {
    if let Some(identity) = parsed {
        cache.insert(home.to_path_buf(), identity.clone());
        Some(identity)
    } else {
        cache.get(home).cloned()
    }
}

/// Parse a harness's usage bytes through the seam — the one dispatch point for
/// per-vendor usage parsing. Delegates to the same pure parsers in
/// `thegn_core::usage`, so routing the three call sites through here is
/// behaviour-identical while the vendor knowledge lives in one place.
fn harness_parse_usage(id: &str, bytes: &[u8], now: i64) -> Option<AccountUsage> {
    thegn_core::harness::harness(id).and_then(|h| h.parse_usage(bytes, now))
}

/// Gather usage for every tracked account. Runs on a blocking thread (the host
/// calls it from the blocking pool). Never panics or errors — unreadable
/// accounts come back `Unavailable`.
///
/// `registered` carries credential homes the caller already knows about (thegn's
/// own `[[accounts]]` registry, which lives behind the DB and so can't be read
/// from here). Pass an empty slice when there are none.
pub fn gather_with(cfg: &UsageConfig, registered: &[HomeCandidate]) -> Vec<AccountUsage> {
    gather_if_enabled(cfg, || gather_enabled(cfg, registered))
}

fn gather_if_enabled(
    cfg: &UsageConfig,
    gather: impl FnOnce() -> Vec<AccountUsage>,
) -> Vec<AccountUsage> {
    if !cfg.enabled {
        return Vec::new();
    }
    gather()
}

fn gather_enabled(cfg: &UsageConfig, registered: &[HomeCandidate]) -> Vec<AccountUsage> {
    gather_enabled_at(cfg, registered, ANTIGRAVITY_QUOTA_URL)
}

fn gather_enabled_at(
    cfg: &UsageConfig,
    registered: &[HomeCandidate],
    antigravity_endpoint: &str,
) -> Vec<AccountUsage> {
    let now = thegn_core::util::now();
    let mut homes = usage::discover_homes(&candidate_homes(cfg, registered));
    homes.retain(|home| home.provider != "antigravity" || home.dir.is_dir());

    let mut rows: Vec<AccountUsage> = Vec::new();
    let (claude_homes, other_homes): (Vec<_>, Vec<_>) =
        homes.into_iter().partition(|h| h.provider == "claude");
    let (net_homes, local_homes): (Vec<_>, Vec<_>) = other_homes
        .into_iter()
        .partition(|h| h.provider == "antigravity");
    let client = if cfg.allow_network && (!net_homes.is_empty() || !claude_homes.is_empty()) {
        shared_client()
    } else {
        None
    };
    for home in &local_homes {
        rows.push(match home.provider.as_str() {
            "codex" => codex_usage(cfg, home, now),
            other => AccountUsage::unavailable(other, other, "unknown provider"),
        });
    }
    for home in &claude_homes {
        rows.push(claude_usage(cfg, client, home));
    }
    rows.extend(fetch_concurrently(&net_homes, |home| {
        match home.provider.as_str() {
            "claude" => claude_usage(cfg, client, home),
            "antigravity" => antigravity_usage_at(cfg, client, home, now, antigravity_endpoint),
            other => AccountUsage::unavailable(other, other, "unknown provider"),
        }
    }));
    // Rows come back grouped by local-vs-network above, so restore the
    // provider order the user configured before handing them to the UI.
    rows.sort_by_key(|r| {
        cfg.providers
            .iter()
            .position(|p| *p == r.provider)
            .unwrap_or(usize::MAX)
    });
    let now = thegn_core::util::now();
    for row in &mut rows {
        if row.state == thegn_core::usage::UsageState::Ok {
            if row.fetched_at.is_none() {
                row.fetched_at = Some(now);
            }
            if row.provider != "codex" || row.observed_at.is_none() {
                row.stale = false;
            } else if row
                .observed_at
                .is_some_and(|at| now.saturating_sub(at) > stale_after_secs(cfg))
            {
                row.stale = true;
            }
        }
    }
    let rows = usage::dedupe_by_identity(rows);
    for row in &rows {
        log_gathered_row(row);
    }
    rows
}

/// How old a local Codex snapshot may be before its row is marked stale: two
/// of the polls that actually run. The cadence is floored at 60 s
/// ([`UsageConfig::effective_poll_secs`]), so a configured `0` must not make
/// every snapshot stale the moment it is read.
fn stale_after_secs(cfg: &UsageConfig) -> i64 {
    i64::try_from(cfg.effective_poll_secs().saturating_mul(2)).unwrap_or(i64::MAX)
}

/// Run `fetch` for each home, at most `FETCH_CONCURRENCY` at a time, keeping
/// the input order. A panicking fetch must not poison the whole gather: the
/// account it was for reports unreadable under its own provider and home.
fn fetch_concurrently(
    homes: &[UsageHome],
    fetch: impl Fn(&UsageHome) -> AccountUsage + Sync,
) -> Vec<AccountUsage> {
    let fetch = &fetch;
    let mut rows = Vec::with_capacity(homes.len());
    for chunk in homes.chunks(FETCH_CONCURRENCY) {
        std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|home| (home, s.spawn(move || fetch(home))))
                .collect();
            for (home, h) in handles {
                rows.push(h.join().unwrap_or_else(|_| {
                    let label = home.fallback_label(&format!(".{}", home.provider));
                    AccountUsage::unavailable(&home.provider, &label, "gather panicked")
                        .with_home(&home.dir)
                }));
            }
        });
    }
    rows
}

fn log_gathered_row(row: &AccountUsage) {
    tracing::debug!(
        target: "thegn::usage",
        account = %row.account_label,
        reason = ?row.reason,
        "usage account gathered"
    );
}

/// [`gather_with`] with no caller-supplied homes.
pub fn gather(cfg: &UsageConfig) -> Vec<AccountUsage> {
    gather_with(cfg, &[])
}

// --- host-wide transcript token rollup -------------------------------------

/// Cap on transcript files read in one rollup. A long-lived machine accumulates
/// thousands; reading every one on a background poll is not worth it, and the
/// newest N describe the period the rollup is about anyway. When the cap bites,
/// the caller says so rather than presenting a truncated total as complete.
const MAX_TRANSCRIPTS: usize = 2000;

/// How far back a rollup reads. Deliberately its own constant rather than
/// `[usage] history_days`: that key sizes the per-window sparkline, and coupling
/// the two would mean turning the sparkline off silently shrank the token totals
/// to a day. A month is long enough to be a useful number and short enough that
/// the scan stays bounded on a busy machine.
const ROLLUP_DAYS: u64 = 30;

/// The outcome of a rollup scan.
pub struct RollupResult {
    pub rollup: thegn_core::usage_tokens::TokenRollup,
    /// Files omitted by a scan cap or containing lines that could not be read.
    /// Non-zero means the totals are a floor, not a complete total.
    pub skipped: usize,
}

/// Aggregate token counts from the harnesses' local transcripts, host-wide.
///
/// **Not attributable to an account**, for two independent reasons: transcript
/// records carry no account field, and credential homes routinely share one
/// transcript directory (profiles commonly symlink `projects/` at a single
/// tree). Homes are canonicalized and de-duplicated here precisely because of
/// that sharing — without it, eight profiles pointing at one directory would
/// count every token eight times.
///
/// Only files modified within `ROLLUP_DAYS` are read, so the scan cost tracks
/// the window being reported rather than the machine's whole history.
pub fn token_rollup(cfg: &UsageConfig) -> Option<RollupResult> {
    if !cfg.enabled || !cfg.token_rollups {
        return None;
    }
    let homes = usage::discover_homes(&candidate_homes(cfg, &[]));
    let cutoff =
        std::time::SystemTime::now().checked_sub(Duration::from_secs(ROLLUP_DAYS * 86_400))?;

    // Canonicalize: `projects/` is frequently a symlink shared by every profile.
    let mut roots: Vec<PathBuf> = Vec::new();
    for home in homes.iter().filter(|h| h.provider == "claude") {
        let dir = home.dir.join("projects");
        let Ok(real) = dir.canonicalize() else {
            continue;
        };
        if !roots.contains(&real) {
            roots.push(real);
        }
    }

    let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for root in &roots {
        collect_transcripts(root, cutoff, &mut files);
    }
    // Newest first, so the cap keeps the most relevant files.
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let omitted_by_cap = files.len().saturating_sub(MAX_TRANSCRIPTS);
    files.truncate(MAX_TRANSCRIPTS);

    let mut result = rollup_transcripts(&files);
    result.skipped += omitted_by_cap;
    Some(result)
}

/// Fold the supplied transcripts into one rollup. A transcript that cannot be
/// opened or read is counted in `skipped` while its valid neighbors and its
/// already-folded records still contribute.
fn rollup_transcripts(files: &[(std::time::SystemTime, PathBuf)]) -> RollupResult {
    let mut skipped = 0usize;
    let mut rollup = thegn_core::usage_tokens::TokenRollup::default();
    // One `seen` set across every file: a resumed session re-writes earlier
    // responses into a new transcript, and per-file dedup would count them twice.
    let mut seen = std::collections::HashSet::new();
    for (_, path) in files {
        let default_project = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) => {
                // A transcript that was listed but cannot be read is omitted
                // data: the totals are a floor and must say so.
                skipped += 1;
                tracing::debug!(
                    target: "thegn::usage",
                    path = %path.display(),
                    %error,
                    "token rollup could not open transcript"
                );
                continue;
            }
        };
        // The transcript token fold is Claude's `TOKENS` seam op; it
        // delegates to the same `usage_tokens::fold_transcript` as before.
        let Some(h) = thegn_core::harness::harness("claude") else {
            continue;
        };
        // Streamed in bounded line-aligned chunks: a multi-GB transcript must
        // not be loaded whole onto the blocking pool.
        let mut file_seen = seen.clone();
        let mut file_rollup = thegn_core::usage_tokens::TokenRollup::default();
        let incomplete_lines = stream_transcript_chunks(
            &mut std::io::BufReader::new(file),
            TRANSCRIPT_LINE_CAP,
            TRANSCRIPT_CHUNK_BYTES,
            |chunk| h.fold_transcript(chunk, &default_project, &mut file_seen, &mut file_rollup),
        );
        if incomplete_lines > 0 {
            skipped += 1;
            tracing::debug!(
                target: "thegn::usage",
                path = %path.display(),
                incomplete_lines,
                "token rollup omitted incomplete transcript lines"
            );
        }
        seen = file_seen;
        rollup.merge(&file_rollup);
    }
    RollupResult { rollup, skipped }
}

/// Longest transcript line the token rollup reads. Lines carrying inline
/// attachments can run to megabytes; anything past this is skipped rather than
/// buffered.
const TRANSCRIPT_LINE_CAP: usize = 16 * 1024 * 1024;

/// Whole lines are batched up to roughly this many bytes per fold call, so peak
/// memory per transcript is about one chunk plus one line, whatever the file size.
const TRANSCRIPT_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Feed `reader` to `fold` as chunks of whole lines, each chunk roughly
/// `chunk_bytes` long, never buffering a line past `line_cap`. Over-cap lines
/// and invalid UTF-8 records are skipped; return their count. A read error ends
/// the stream, keeping what was already folded, and counts as one more
/// incomplete line: the rest of the file was never read.
fn stream_transcript_chunks(
    reader: &mut impl std::io::BufRead,
    line_cap: usize,
    chunk_bytes: usize,
    mut fold: impl FnMut(&[u8]),
) -> usize {
    let mut chunk = Vec::new();
    let mut line = Vec::new();
    let mut incomplete = 0;
    loop {
        match read_bounded_line(reader, &mut line, line_cap) {
            Ok(BoundedLine::Line) => {
                if std::str::from_utf8(&line).is_err() {
                    incomplete += 1;
                    continue;
                }
                chunk.extend_from_slice(&line);
                if line.last() != Some(&b'\n') {
                    chunk.push(b'\n');
                }
                if chunk.len() >= chunk_bytes {
                    fold(&chunk);
                    chunk.clear();
                }
            }
            Ok(BoundedLine::TooLong) => {
                incomplete += 1;
                if skip_rest_of_line(reader).is_err() {
                    break;
                }
            }
            Ok(BoundedLine::Eof) => break,
            Err(_) => {
                incomplete += 1;
                break;
            }
        }
    }
    if !chunk.is_empty() {
        fold(&chunk);
    }
    incomplete
}

/// Every `*.jsonl` under `root` modified at or after `cutoff`, with its mtime.
fn collect_transcripts(
    root: &Path,
    cutoff: std::time::SystemTime,
    out: &mut Vec<(std::time::SystemTime, PathBuf)>,
) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            if mtime >= cutoff {
                out.push((mtime, path));
            }
        }
    }
}

// --- credential-home enumeration -------------------------------------------

/// Both ambient Codex homes that exist on disk: the `$CODEX_HOME` override and
/// `~/.codex`. `account::effective_config_dir` picks only one of them; usage
/// wants every login the user might have, and discovery dedupes equal paths.
fn ambient_codex_dirs(p: &account::Provider) -> Vec<PathBuf> {
    let env_dir = std::env::var(p.home_env) // best-effort: optional input: the variable may legitimately be unset
        .ok()
        .filter(|value| !value.is_empty())
        .map(|value| thegn_core::util::expand_tilde(&value));
    let default_dir = std::env::var("HOME") // best-effort: optional input: the variable may legitimately be unset
        .ok()
        .filter(|home| !home.is_empty())
        .map(|home| format!("{home}/{}", p.default_dir));
    env_dir
        .into_iter()
        .chain(default_dir)
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .collect()
}

/// Every credential home worth considering, before core's
/// [`usage::discover_homes`] dedupes and orders them. Five sources: the caller's
/// registry, each harness's own default home (for Codex both `$CODEX_HOME` and
/// `~/.codex`), the `[usage] codex_homes` list, a scan of the profile roots, and
/// the explicit `[[usage.accounts]]` entries (which come last so their labels
/// and `enabled = false` win the dedup).
///
/// **Explicit beats implicit.** A provider that has an enabled
/// `[[usage.accounts]]` entry naming a `dir` does **not** also contribute its
/// default home ([`thegn_core::usage::has_configured_home`] is the rule): the
/// configured dir is the user saying where that provider lives, so the default
/// home stays a zero-config fallback for providers left unconfigured. Appending
/// both used to mean the ambient `~/.claude` was scanned even when the config
/// never mentioned it — double-counting sessions and tokens where the two homes
/// overlap, and making discovery depend on whatever happens to exist under
/// `$HOME` (which no fixture can suppress). `discover_profiles` is unchanged and
/// still governs the profile-root scan on its own.
pub(crate) fn candidate_homes(
    cfg: &UsageConfig,
    registered: &[HomeCandidate],
) -> Vec<HomeCandidate> {
    let mut out: Vec<HomeCandidate> = registered.to_vec();

    for provider_id in &cfg.providers {
        // Explicit beats implicit: a provider whose home is configured does not
        // also get its default home (see the doc comment).
        if usage::has_configured_home(&cfg.accounts, provider_id) {
            continue;
        }
        // Antigravity has no `account::Provider` entry, so add its default home
        // only when no enabled configured home above suppresses this fallback.
        let dirs: Vec<PathBuf> = match account::provider(provider_id) {
            // Codex's `$CODEX_HOME` and `~/.codex` are independent logins: the
            // env var does not replace the default home here.
            Some(p) if provider_id == "codex" => ambient_codex_dirs(p),
            Some(p) => account::effective_config_dir(p)
                .map(PathBuf::from)
                .into_iter()
                .collect(),
            None if provider_id == "antigravity" => antigravity_home().into_iter().collect(),
            None => Vec::new(),
        };
        for dir in dirs {
            out.push(HomeCandidate {
                provider: provider_id.clone(),
                dir,
                origin: HomeOrigin::Default,
                label: None,
                enabled: true,
            });
        }
    }

    if cfg.providers.iter().any(|provider| provider == "codex") {
        for dir in cfg.codex_homes.iter().filter(|dir| !dir.trim().is_empty()) {
            out.push(HomeCandidate {
                provider: "codex".into(),
                dir: PathBuf::from(thegn_core::util::expand_tilde(dir)),
                origin: HomeOrigin::Default,
                label: None,
                enabled: true,
            });
        }
    }

    if cfg.discover_profiles {
        let roots = discovery_roots(cfg);
        for root in &roots {
            out.extend(
                scan_profile_root(root, &cfg.providers)
                    .into_iter()
                    .filter(|candidate| discovered_root_is_current(root, &candidate.provider, cfg)),
            );
        }
    }

    for a in &cfg.accounts {
        if a.dir.trim().is_empty() || a.provider.trim().is_empty() {
            continue;
        }
        let label = [a.label.as_str(), a.name.as_str()]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .map(str::to_string);
        out.push(HomeCandidate {
            provider: a.provider.clone(),
            dir: PathBuf::from(thegn_core::util::expand_tilde(&a.dir)),
            origin: HomeOrigin::Configured,
            label,
            enabled: a.enabled,
        });
    }
    out
}

/// Profile roots currently admitted by gather. Cache-only projections use this
/// same policy so a discovered home cannot be gathered and then hidden.
pub fn discovery_roots(cfg: &UsageConfig) -> Vec<PathBuf> {
    if !cfg.discover_profiles {
        return Vec::new();
    }
    let mut roots: Vec<PathBuf> = cfg
        .profile_roots
        .iter()
        .map(|root| PathBuf::from(thegn_core::util::expand_tilde(root)))
        .collect();
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    for provider_id in &cfg.providers {
        let Some(spec) = account::provider(provider_id) else {
            continue;
        };
        let Some(home) = account::effective_config_dir(spec).map(PathBuf::from) else {
            continue;
        };
        if let Some(root) = derived_profile_root(&home, spec.default_dir, user_home.as_deref())
            && !roots.contains(&root)
        {
            roots.push(root);
        }
    }
    roots
}

/// The profile root implied by an active credential home shaped like
/// `<root>/<profile>/<default_dir>` (a fake `$HOME` under a profile root).
///
/// The ambient `$HOME/<default_dir>` has the same shape, but its "profile" is
/// the user's real home and its "root" is the directory holding every user's
/// home (`/home`). Scanning that would read other accounts' credential homes,
/// which `profile_roots` never asked for, so it implies no root.
fn derived_profile_root(
    home: &Path,
    default_dir: &str,
    user_home: Option<&Path>,
) -> Option<PathBuf> {
    if home.file_name().is_none_or(|name| name != default_dir) {
        return None;
    }
    let profile = home.parent()?;
    if let Some(user_home) = user_home {
        let same_identity = match (
            thegn_core::util::file_identity(user_home),
            thegn_core::util::file_identity(profile),
        ) {
            (Some(user_home_id), Some(profile_id)) => user_home_id == profile_id,
            _ => false,
        };
        if same_identity || user_home == profile {
            return None;
        }
    }
    let root = profile.parent()?;
    root.parent()?;
    Some(root.to_path_buf())
}

/// Whether the current config admits a discovered account under `root`.
/// Callers must retain the explicit-home and provider checks they already
/// apply; this helper owns the profile-scan scope only.
pub fn discovered_root_is_current(root: &Path, provider: &str, cfg: &UsageConfig) -> bool {
    cfg.providers.iter().any(|enabled| enabled == provider)
        && discovery_roots(cfg)
            .iter()
            .any(|candidate| candidate == root)
}

/// Scan one profile root for credential homes: for each immediate child, a
/// provider claims it when its auth marker is present either at the child itself
/// or one level in under the provider's default dir name.
///
/// Both layouts are real. `~/.claude-profiles/<name>` is a fake `$HOME`, so the
/// credentials are at `<name>/.claude/.credentials.json`; but a directory
/// adopted as a `CLAUDE_CONFIG_DIR` holds them at its own top level. Checking
/// only one of the two would miss half the setups.
fn scan_profile_root(root: &Path, providers: &[String]) -> Vec<HomeCandidate> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new(); // absent root is the normal case, not an error
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let child = entry.path();
        if !child.is_dir() {
            continue;
        }
        for provider_id in providers {
            let Some(p) = account::provider(provider_id) else {
                continue;
            };
            let nested = child.join(p.default_dir);
            let home = if nested.join(p.auth_marker).is_file() {
                nested
            } else if child.join(p.auth_marker).is_file() {
                child.clone()
            } else {
                continue;
            };
            out.push(HomeCandidate {
                provider: provider_id.clone(),
                dir: home,
                origin: HomeOrigin::Discovered,
                label: None,
                enabled: true,
            });
        }
    }
    out
}

/// A blocking HTTP client for the live fetches, or `None` if it can't be built
/// (then the network-backed providers degrade to `Unavailable`).
static CLIENT: OnceLock<Option<reqwest::blocking::Client>> = OnceLock::new();
#[cfg(test)]
static CLIENT_BUILDS: AtomicUsize = AtomicUsize::new(0);

fn shared_client() -> Option<&'static reqwest::blocking::Client> {
    CLIENT
        .get_or_init(|| {
            #[cfg(test)]
            CLIENT_BUILDS.fetch_add(1, Ordering::SeqCst);
            crate::blocking_reqwest_client_builder()
                .timeout(FETCH_TIMEOUT)
                .user_agent("thegn-usage")
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()
        })
        .as_ref()
}

/// Retain only a normalized delta-seconds Retry-After value. Arbitrary header
/// text can contain secrets and is later included in the gathered-row log.
fn safe_retry_after(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| seconds.to_string())
}

// --- Codex: local rollout plus consent-gated app-server --------------------

/// The most-recently-modified `rollout-*.jsonl` under `root` (recursively).
fn newest_rollout(root: &Path) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("rollout-") && name.ends_with(".jsonl")) {
                continue;
            }
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
                best = Some((mtime, path));
            }
        }
    }
    best.map(|(_, p)| p)
}

fn codex_usage(cfg: &UsageConfig, home: &UsageHome, now: i64) -> AccountUsage {
    codex_usage_with(cfg, home, now, codex_app_server_snapshot)
}

/// Why a Codex app-server probe produced no snapshot. Only `Unavailable` means
/// the server could not be started or handshaken; the others are replies from a
/// running server and must not read as "app-server unavailable".
#[derive(Debug, PartialEq, Eq)]
enum CodexProbeError {
    /// Spawn or `initialize` handshake failure.
    Unavailable,
    /// The server answered, but the account is not a ChatGPT sign-in.
    UnsupportedAccount,
    /// The server answered the account/rate-limit queries with a non-auth failure
    /// (or the connection dropped after the handshake).
    QueryFailed,
}

fn codex_signed_out_note(dir: &Path) -> String {
    format!(
        "signed out — run `codex login` (CODEX_HOME={})",
        dir.display()
    )
}

fn codex_usage_with(
    cfg: &UsageConfig,
    home: &UsageHome,
    now: i64,
    app_server: impl FnOnce(&Path) -> Result<Option<serde_json::Value>, CodexProbeError>,
) -> AccountUsage {
    let label = home.fallback_label(".codex");
    let unavailable = |reason: thegn_core::usage::UsageReason, note: &str| {
        AccountUsage::unavailable("codex", &label, note)
            .with_home(&home.dir)
            .with_reason(reason, note)
    };
    if home.dir.is_dir()
        && let Some(path) = newest_rollout(&home.dir.join("sessions"))
    {
        match std::fs::read(path) {
            Ok(bytes) => {
                if let Some(mut account) = thegn_core::usage::parse_codex_rollup(&bytes, now) {
                    account.account_label = label;
                    account.fetched_at = account.observed_at;
                    return account.with_home(&home.dir);
                }
                if !cfg.allow_network {
                    return unavailable(
                        thegn_core::usage::UsageReason::Other("no local rate-limit data".into()),
                        "no local rate-limit data",
                    );
                }
            }
            Err(error) => {
                tracing::debug!(target: "thegn::usage", home = %home.dir.display(), %error, "could not read Codex usage rollout");
                if !cfg.allow_network {
                    return unavailable(
                        thegn_core::usage::UsageReason::Other("rollout unreadable".into()),
                        "local usage unreadable",
                    );
                }
            }
        }
    }
    // An existing home with no login can never answer a probe, whatever the
    // consent setting says, so it is signed out rather than "live fetch off" or
    // "app-server unavailable". A usable local rollout was already returned above.
    if home.dir.is_dir() && !codex_home_has_login(&home.dir) {
        return unavailable(
            thegn_core::usage::UsageReason::SignedOut,
            &codex_signed_out_note(&home.dir),
        );
    }
    if !cfg.allow_network {
        return unavailable(thegn_core::usage::UsageReason::ConsentOff, "live fetch off");
    }
    if !home.dir.is_dir() {
        return unavailable(
            thegn_core::usage::UsageReason::NotInstalled,
            "not installed",
        );
    }
    match app_server(&home.dir) {
        Ok(Some(snapshot)) => match parse_codex_app_server(&snapshot, now) {
            Some(mut account) => {
                account.account_label = label;
                account.with_home(&home.dir)
            }
            None => unavailable(
                thegn_core::usage::UsageReason::Other("no rate-limit data".into()),
                "no rate-limit data",
            ),
        },
        Ok(None) => unavailable(
            thegn_core::usage::UsageReason::SignedOut,
            &codex_signed_out_note(&home.dir),
        ),
        Err(CodexProbeError::Unavailable) => unavailable(
            thegn_core::usage::UsageReason::Other("app-server unavailable".into()),
            "app-server unavailable",
        ),
        Err(CodexProbeError::UnsupportedAccount) => unavailable(
            thegn_core::usage::UsageReason::Other("unsupported account".into()),
            "unsupported Codex account (not a ChatGPT sign-in)",
        ),
        Err(CodexProbeError::QueryFailed) => unavailable(
            thegn_core::usage::UsageReason::Other("usage query failed".into()),
            "usage query failed",
        ),
    }
}

/// Whether `dir` holds a Codex login marker (`auth.json`).
fn codex_home_has_login(dir: &Path) -> bool {
    account::provider("codex").is_some_and(|p| dir.join(p.auth_marker).is_file())
}

/// The Codex JSON-RPC conversation after the process has started: handshake,
/// `account/read`, then `account/rateLimits/read`. Split from the process
/// plumbing so replies can be classified without a real `codex`.
///
/// A null account or an authentication-required error on either read is signed
/// out (`Ok(None)`); `Unavailable` is reserved for a failed handshake.
fn codex_probe_session(
    mut input: impl std::io::Write,
    output: &mut impl std::io::BufRead,
) -> Result<Option<serde_json::Value>, CodexProbeError> {
    use CodexProbeError::{QueryFailed, Unavailable, UnsupportedAccount};
    let request = |id: u64, method: &str, params: serde_json::Value| {
        serde_json::json!({"id": id, "method": method, "params": params}).to_string()
    };
    writeln!(input, "{}", request(1, "initialize", serde_json::json!({
        "clientInfo": {"name": "thegn", "title": "thegn usage", "version": env!("CARGO_PKG_VERSION")}
    }))).map_err(|_| Unavailable)?;
    input.flush().map_err(|_| Unavailable)?;
    read_app_server_response(output, 1).map_err(|()| Unavailable)?;
    writeln!(
        input,
        "{}",
        serde_json::json!({"method":"initialized","params":{}})
    )
    .map_err(|_| QueryFailed)?;
    writeln!(
        input,
        "{}",
        request(2, "account/read", serde_json::json!({"refreshToken":false}))
    )
    .map_err(|_| QueryFailed)?;
    input.flush().map_err(|_| QueryFailed)?;
    let reply =
        read_app_server_message(output, 2, APP_SERVER_LINE_CAP).map_err(|()| QueryFailed)?;
    if let Some(error) = reply.get("error") {
        return if app_server_error_is_auth(error) {
            Ok(None)
        } else {
            Err(QueryFailed)
        };
    }
    let account = reply.get("result").ok_or(QueryFailed)?;
    let Some(account) = account.get("account").filter(|account| !account.is_null()) else {
        return Ok(None);
    };
    if account.get("type").and_then(serde_json::Value::as_str) != Some("chatgpt") {
        return Err(UnsupportedAccount);
    }
    writeln!(
        input,
        "{}",
        request(3, "account/rateLimits/read", serde_json::json!({}))
    )
    .map_err(|_| QueryFailed)?;
    input.flush().map_err(|_| QueryFailed)?;
    drop(input);
    let reply =
        read_app_server_message(output, 3, APP_SERVER_LINE_CAP).map_err(|()| QueryFailed)?;
    if let Some(error) = reply.get("error") {
        // A home with no login answers `account/read` with a null account,
        // and some versions fail the rate-limit read instead.
        return if app_server_error_is_auth(error) {
            Ok(None)
        } else {
            Err(QueryFailed)
        };
    }
    reply.get("result").cloned().map(Some).ok_or(QueryFailed)
}

fn codex_app_server_snapshot(home: &Path) -> Result<Option<serde_json::Value>, CodexProbeError> {
    use std::io::BufReader;
    use std::process::{Command, Stdio};

    let child = Command::new("codex")
        .args(["app-server", "--listen", "stdio://"])
        .env("CODEX_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| CodexProbeError::Unavailable)?;
    let child = std::sync::Arc::new(Mutex::new(child));
    let watchdog_child = std::sync::Arc::clone(&child);
    let (finish_tx, finish_rx) = std::sync::mpsc::channel();
    // The watchdog returns whether it fired. When it does, it exits and drops
    // `finish_rx`, so the later `finish_tx.send` failing is the normal timeout
    // path, not an error — see `finish_watchdog`.
    let watchdog = thegn_core::thread_name::spawn_named("thegn-codex-wd", move || {
        let timed_out = finish_rx.recv_timeout(FETCH_TIMEOUT).is_err();
        if timed_out {
            let mut child = watchdog_child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match child.kill() {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
                Err(error) => {
                    tracing::debug!(%error, "could not stop Codex app-server after timeout")
                }
            }
        }
        timed_out
    });
    let result = (|| {
        let (input, output) = {
            let mut child = child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                child.stdin.take().ok_or(CodexProbeError::Unavailable)?,
                child.stdout.take().ok_or(CodexProbeError::Unavailable)?,
            )
        };
        codex_probe_session(input, &mut BufReader::new(output))
    })();
    if watchdog_should_warn(
        finish_watchdog(&finish_tx, watchdog).map_err(|()| CodexProbeError::Unavailable)?,
    ) {
        tracing::warn!("Codex app-server usage watchdog stopped unexpectedly");
    }
    let mut child = child
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let kill_succeeded = match child.kill() {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => true,
        Err(error) => {
            tracing::debug!(%error, "could not stop Codex app-server after request");
            false
        }
    };
    let wait_result = child.wait().map_err(|_| CodexProbeError::QueryFailed);
    if !kill_succeeded {
        return Err(CodexProbeError::QueryFailed);
    }
    wait_result?;
    result
}

/// Longest single line accepted from `codex app-server`. Its JSON-RPC replies
/// are a few KiB; a line past this is a misbehaving server, and reading it
/// unbounded would grow memory without limit before the watchdog fires.
const APP_SERVER_LINE_CAP: usize = 1024 * 1024;

/// How the Codex app-server watchdog ended.
#[derive(Debug, PartialEq, Eq)]
enum WatchdogEnd {
    /// The request finished first and the watchdog was told to stand down.
    Finished,
    /// The watchdog's timeout fired and it killed the child. A normal outcome
    /// for a slow or hung server, not worth a warning.
    TimedOut,
    /// The watchdog had already exited without timing out — should not happen.
    Unexpected,
}

fn watchdog_should_warn(end: WatchdogEnd) -> bool {
    end == WatchdogEnd::Unexpected
}

/// Tell the watchdog the request is done and join it. A failed send only means
/// the watchdog already exited, which is expected when it timed out, so the
/// outcome comes from the watchdog's own report rather than from the send.
fn finish_watchdog(
    finish_tx: &std::sync::mpsc::Sender<()>,
    watchdog: std::thread::JoinHandle<bool>,
) -> Result<WatchdogEnd, ()> {
    let sent = finish_tx.send(()).is_ok();
    let timed_out = watchdog.join().map_err(|_| ())?;
    Ok(match (timed_out, sent) {
        (true, _) => WatchdogEnd::TimedOut,
        (false, true) => WatchdogEnd::Finished,
        (false, false) => WatchdogEnd::Unexpected,
    })
}

fn read_app_server_response(
    output: &mut impl std::io::BufRead,
    id: u64,
) -> Result<serde_json::Value, ()> {
    read_app_server_response_capped(output, id, APP_SERVER_LINE_CAP)
}

fn read_app_server_response_capped(
    output: &mut impl std::io::BufRead,
    id: u64,
    cap: usize,
) -> Result<serde_json::Value, ()> {
    let value = read_app_server_message(output, id, cap)?;
    if value.get("error").is_some() {
        return Err(());
    }
    value.get("result").cloned().ok_or(())
}

/// Whether a JSON-RPC `error` object says the home has no usable login.
fn app_server_error_is_auth(error: &serde_json::Value) -> bool {
    error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|message| {
            let message = message.to_ascii_lowercase();
            message.contains("authentication required") || message.contains("not logged in")
        })
}

/// The whole JSON-RPC message answering request `id`, error replies included.
fn read_app_server_message(
    output: &mut impl std::io::BufRead,
    id: u64,
    cap: usize,
) -> Result<serde_json::Value, ()> {
    let mut line = Vec::new();
    loop {
        match read_bounded_line(output, &mut line, cap).map_err(|_| ())? {
            BoundedLine::Eof | BoundedLine::TooLong => return Err(()),
            BoundedLine::Line => {}
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        if value.get("id").and_then(serde_json::Value::as_u64) == Some(id) {
            return Ok(value);
        }
    }
}

/// What [`read_bounded_line`] found.
#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    /// The reader was already at end of input; `buf` is empty.
    Eof,
    /// One line (with its `\n`, or the unterminated tail) is in `buf`.
    Line,
    /// The line is longer than the cap. `buf` holds its first `cap + 1` bytes
    /// and the rest of the line is still unread.
    TooLong,
}

/// Read one `\n`-terminated line into `buf` (cleared first), never buffering
/// more than `cap + 1` bytes, so a peer that writes one enormous line cannot
/// grow memory without bound.
fn read_bounded_line(
    reader: &mut impl std::io::BufRead,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<BoundedLine> {
    use std::io::{BufRead, Read};
    buf.clear();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    if reader.by_ref().take(limit).read_until(b'\n', buf)? == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > cap && buf.last() != Some(&b'\n') {
        return Ok(BoundedLine::TooLong);
    }
    Ok(BoundedLine::Line)
}

/// Consume the rest of the current line (through its `\n`, or to end of input)
/// without buffering it.
fn skip_rest_of_line(reader: &mut impl std::io::BufRead) -> std::io::Result<()> {
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(());
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = available.len();
        reader.consume(len);
    }
}

fn parse_codex_app_server(snapshot: &serde_json::Value, now: i64) -> Option<AccountUsage> {
    let buckets = snapshot.get("rateLimitsByLimitId").unwrap_or(snapshot);
    let codex = buckets
        .get("codex")
        .or_else(|| snapshot.get("rateLimits"))?;
    let mut windows = Vec::new();
    for name in ["primary", "secondary"] {
        let Some(window) = codex.get(name).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(used) = window
            .get("usedPercent")
            .and_then(serde_json::Value::as_f64)
        else {
            continue;
        };
        let minutes = window
            .get("windowDurationMins")
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok());
        let resets_at = window.get("resetsAt").and_then(serde_json::Value::as_i64);
        if resets_at.is_some_and(|reset| reset <= now) {
            continue;
        }
        let label = if minutes.is_some_and(|m| m >= 7 * 24 * 60) {
            "weekly"
        } else if name == "primary" {
            "session"
        } else {
            "weekly"
        };
        windows.push(thegn_core::usage::UsageWindow::with_len(
            label,
            used as f32,
            resets_at,
            minutes,
        ));
    }
    (!windows.is_empty()).then(|| AccountUsage::ok("codex", "Codex", None, windows))
}

// --- Claude: documented status-line snapshot, with explicit legacy fallback -

fn claude_statusline_snapshot(home: &Path) -> PathBuf {
    home.join(".thegn").join("claude-statusline.json")
}

fn parse_claude_statusline(bytes: &[u8], now: i64) -> Option<AccountUsage> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let limits = value.get("rate_limits")?;
    let mut windows = Vec::new();
    for (source, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
        let Some(window) = limits.get(source).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(used) = window
            .get("used_percentage")
            .and_then(serde_json::Value::as_f64)
        else {
            continue;
        };
        let reset = window.get("resets_at").and_then(serde_json::Value::as_i64);
        if reset.is_some_and(|at| at <= now) {
            continue;
        }
        windows.push(thegn_core::usage::UsageWindow::new(
            label,
            used as f32,
            reset,
        ));
    }
    (!windows.is_empty()).then(|| AccountUsage::ok("claude", "Claude", None, windows))
}

/// Read `<home>/.credentials.json` and extract the OAuth token + plan.
fn claude_credentials(home: &Path) -> Option<thegn_core::usage::ClaudeCreds> {
    let bytes = std::fs::read(home.join(".credentials.json")).ok()?;
    usage::parse_claude_credentials(&bytes)
}

/// Read `<home>/.claude.json` for the account's identity (email / org / tiers).
/// Absent on a home that has only ever been used headlessly, hence optional.
fn claude_identity(home: &UsageHome) -> Option<thegn_core::usage::ClaudeIdentity> {
    let home_env = std::env::var_os("HOME").map(PathBuf::from);
    let (local, fallback) = claude_identity_paths(home, home_env.as_deref());
    claude_identity_at(&local, fallback.as_deref())
}

fn claude_identity_paths(home: &UsageHome, home_env: Option<&Path>) -> (PathBuf, Option<PathBuf>) {
    let local = home.dir.join(".claude.json");
    let fallback = home_env
        .map(|root| root.join(".claude"))
        .filter(|default_home| {
            home.origin == HomeOrigin::Default && default_home.as_path() == home.dir.as_path()
        })
        .map(|default_home| {
            default_home
                .parent()
                .unwrap_or(&default_home)
                .join(".claude.json")
        });
    (local, fallback)
}

fn claude_identity_at(
    local: &Path,
    fallback: Option<&Path>,
) -> Option<thegn_core::usage::ClaudeIdentity> {
    std::fs::read(local)
        .ok()
        .and_then(|bytes| usage::parse_claude_identity(&bytes))
        .or_else(|| {
            let bytes = std::fs::read(fallback?).ok()?;
            usage::parse_claude_identity(&bytes)
        })
}

fn claude_usage(
    cfg: &UsageConfig,
    client: Option<&reqwest::blocking::Client>,
    home: &UsageHome,
) -> AccountUsage {
    claude_usage_with(
        cfg,
        client,
        home,
        |path| std::fs::read(path).ok(),
        claude_credentials,
    )
}

fn claude_usage_with(
    cfg: &UsageConfig,
    client: Option<&reqwest::blocking::Client>,
    home: &UsageHome,
    read_snapshot: impl FnOnce(&Path) -> Option<Vec<u8>>,
    read_credentials: impl FnOnce(&Path) -> Option<thegn_core::usage::ClaudeCreds>,
) -> AccountUsage {
    let label = home.fallback_label(".claude");
    let path = claude_statusline_snapshot(&home.dir);
    if let Some(bytes) = read_snapshot(&path)
        && let Some(mut usage) = parse_claude_statusline(&bytes, thegn_core::util::now())
    {
        usage.account_label = label;
        return usage.with_home(&home.dir);
    }
    claude_usage_at_with(cfg, client, home, CLAUDE_USAGE_URL, read_credentials)
}

#[cfg(test)]
fn claude_usage_at(
    cfg: &UsageConfig,
    client: Option<&reqwest::blocking::Client>,
    home: &UsageHome,
    endpoint: &str,
) -> AccountUsage {
    claude_usage_at_with(cfg, client, home, endpoint, claude_credentials)
}

fn claude_usage_at_with(
    cfg: &UsageConfig,
    client: Option<&reqwest::blocking::Client>,
    home: &UsageHome,
    endpoint: &str,
    read_credentials: impl FnOnce(&Path) -> Option<thegn_core::usage::ClaudeCreds>,
) -> AccountUsage {
    let label = home.fallback_label(".claude");
    if !cfg.allow_network {
        let mut row = AccountUsage::unavailable("claude", &label, "live fetch off")
            .with_reason(thegn_core::usage::UsageReason::ConsentOff, "live fetch off")
            .with_home(&home.dir);
        if let Some(label) = home
            .label
            .as_deref()
            .map(thegn_core::usage::sanitize_usage_label)
            .filter(|label| !label.is_empty())
        {
            row.account_label = label;
        }
        return row;
    }
    let identity_cache = CLAUDE_IDENTITY_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let identity = {
        let parsed = claude_identity(home);
        let mut cache = identity_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        resolve_identity(&home.dir, parsed, &mut cache)
    };
    // Every row — including the failures — carries the home and whatever
    // identity we could read. An "unavailable" row that can't say *which*
    // account it is about is useless on a machine with eight of them.
    let finish = |u: AccountUsage| {
        let u = u.with_home(&home.dir);
        let mut u = match &identity {
            Some(id) => u.with_identity(id),
            None => u,
        };
        // A configured label is the user's own name for this account and beats
        // the identity-derived one; `with_identity` still supplies the key and
        // the email/org/tier fields.
        if let Some(label) = home
            .label
            .as_deref()
            .map(thegn_core::usage::sanitize_usage_label)
            .filter(|label| !label.is_empty())
        {
            u.account_label = label;
        }
        u
    };
    let unavailable = |reason: thegn_core::usage::UsageReason, note: &str| {
        finish(AccountUsage::unavailable("claude", &label, note).with_reason(reason, note))
    };

    let Some(creds) = read_credentials(&home.dir) else {
        return unavailable(thegn_core::usage::UsageReason::SignedOut, "signed out");
    };
    if creds.token.trim().is_empty() {
        return unavailable(thegn_core::usage::UsageReason::SignedOut, "signed out");
    }
    if creds
        .expires_at
        .is_some_and(|expires| expires <= thegn_core::util::now())
    {
        return unavailable(
            thegn_core::usage::UsageReason::SessionExpired,
            "session expired",
        );
    }
    let Some(client) = client else {
        return unavailable(
            thegn_core::usage::UsageReason::Other("no http client".into()),
            "no http client",
        );
    };
    let resp = client
        .get(endpoint)
        .bearer_auth(&creds.token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("anthropic-version", "2023-06-01")
        .send();
    match resp {
        Ok(r) if r.status().is_success() => match r.bytes() {
            // Routed through the harness seam; plan/tier come from the local
            // credentials file (not this body), folded in below exactly as
            // before — behaviour-identical.
            Ok(body) => match harness_parse_usage("claude", &body, thegn_core::util::now()) {
                Some(mut u) => {
                    u.account_label = label;
                    u.plan = creds.plan.clone();
                    // The credentials file's tier is the fallback for homes
                    // whose `.claude.json` is missing or has no oauthAccount.
                    u.rate_limit_tier = creds.rate_limit_tier.clone();
                    finish(u)
                }
                None => unavailable(
                    thegn_core::usage::UsageReason::Other("no windows".into()),
                    "no windows",
                ),
            },
            Err(_) => unavailable(
                thegn_core::usage::UsageReason::Other("read failed".into()),
                "read failed",
            ),
        },
        Ok(r) if r.status().as_u16() == 401 => unavailable(
            thegn_core::usage::UsageReason::SessionExpired,
            "session expired",
        ),
        Ok(r) if r.status().as_u16() == 429 => {
            let retry_after = safe_retry_after(r.headers());
            unavailable(
                thegn_core::usage::UsageReason::RateLimited { retry_after },
                "rate limited",
            )
        }
        Ok(r) => {
            let status = r.status().as_u16();
            unavailable(
                thegn_core::usage::UsageReason::Http(status),
                &format!("HTTP {status}"),
            )
        }
        Err(error) if error.is_timeout() || error.is_connect() => {
            unavailable(thegn_core::usage::UsageReason::Unreachable, "unreachable")
        }
        Err(_) => unavailable(
            thegn_core::usage::UsageReason::Other("fetch failed".into()),
            "fetch failed",
        ),
    }
}

// --- Antigravity: local token + live POST (schema unverified) -------------

/// Antigravity's default credential dir. Configured homes can override it.
fn antigravity_home() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(Path::new(&home).join(".gemini").join("antigravity-cli"))
}

/// Read the Antigravity OAuth token from its plain-file fallback
/// (`<home>/antigravity-oauth-token`, by default
/// `~/.gemini/antigravity-cli/antigravity-oauth-token`). The OS-keychain path is
/// out of scope for v1, so a keychain-only login reports `Unavailable`.
///
/// The token is read from the **home being fetched**, never from the fixed
/// default path: a `[[usage.accounts]]` entry naming its own `dir` must send
/// that dir's token, or N configured entries would all re-send the default
/// token and produce N duplicate rows.
fn antigravity_token(home: &Path) -> Option<String> {
    let path = home.join("antigravity-oauth-token");
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // The fallback file is usually the bare token, occasionally a JSON wrapper.
    if trimmed.starts_with('{') {
        let v: serde_json::Value = serde_json::from_str(trimmed).ok()?;
        for key in ["access_token", "accessToken", "token"] {
            if let Some(t) = v
                .get(key)
                .and_then(|t| t.as_str())
                .filter(|t| !t.is_empty())
            {
                return Some(t.to_string());
            }
        }
        return None;
    }
    Some(trimmed.to_string())
}

fn antigravity_usage_at(
    cfg: &UsageConfig,
    client: Option<&reqwest::blocking::Client>,
    home: &UsageHome,
    now: i64,
    endpoint: &str,
) -> AccountUsage {
    antigravity_usage_at_with(cfg, client, home, now, endpoint, antigravity_token)
}

fn antigravity_home_row(home: &UsageHome, mut row: AccountUsage) -> AccountUsage {
    row = row.with_home(home.dir.clone());
    // A configured label reaches the chrome as text: filter it like every
    // other provider's label, and keep the generic one if nothing is left.
    if let Some(label) = home
        .label
        .as_deref()
        .map(thegn_core::usage::sanitize_usage_label)
        .filter(|label| !label.is_empty())
    {
        row.account_label = label;
    }
    row
}

fn antigravity_usage_at_with(
    cfg: &UsageConfig,
    client: Option<&reqwest::blocking::Client>,
    home: &UsageHome,
    now: i64,
    endpoint: &str,
    read_token: impl FnOnce(&Path) -> Option<String>,
) -> AccountUsage {
    if !cfg.allow_network {
        return antigravity_home_row(
            home,
            AccountUsage::unavailable("antigravity", "Antigravity", "live fetch off")
                .with_reason(thegn_core::usage::UsageReason::ConsentOff, "live fetch off"),
        );
    }
    let Some(token) = read_token(&home.dir) else {
        return antigravity_home_row(
            home,
            AccountUsage::unavailable("antigravity", "Antigravity", "signed out")
                .with_reason(thegn_core::usage::UsageReason::SignedOut, "signed out"),
        );
    };
    let Some(client) = client else {
        return antigravity_home_row(
            home,
            AccountUsage::unavailable("antigravity", "Antigravity", "no http client"),
        );
    };
    let resp = client
        .post(endpoint)
        .bearer_auth(&token)
        .header("Content-Type", "application/json")
        .body("{}")
        .send();
    antigravity_home_row(
        home,
        match resp {
            Ok(r) if r.status().is_success() => match r.bytes() {
                Ok(body) => harness_parse_usage("antigravity", &body, now).unwrap_or_else(|| {
                    AccountUsage::unavailable("antigravity", "Antigravity", "unrecognized quota")
                }),
                Err(_) => AccountUsage::unavailable("antigravity", "Antigravity", "read failed"),
            },
            Ok(r) if r.status().as_u16() == 429 => {
                let retry_after = safe_retry_after(r.headers());
                AccountUsage::unavailable("antigravity", "Antigravity", "rate limited").with_reason(
                    thegn_core::usage::UsageReason::RateLimited { retry_after },
                    "rate limited",
                )
            }
            Ok(r) if r.status().as_u16() == 401 => {
                AccountUsage::unavailable("antigravity", "Antigravity", "session expired")
                    .with_reason(
                        thegn_core::usage::UsageReason::SessionExpired,
                        "session expired",
                    )
            }
            Ok(r) => {
                let status = r.status().as_u16();
                AccountUsage::unavailable("antigravity", "Antigravity", format!("HTTP {status}"))
                    .with_reason(
                        thegn_core::usage::UsageReason::Http(status),
                        format!("HTTP {status}"),
                    )
            }
            Err(error) if error.is_timeout() || error.is_connect() => {
                AccountUsage::unavailable("antigravity", "Antigravity", "unreachable")
                    .with_reason(thegn_core::usage::UsageReason::Unreachable, "unreachable")
            }
            Err(_) => AccountUsage::unavailable("antigravity", "Antigravity", "fetch failed"),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_statusline_maps_present_windows_and_ignores_missing_or_expired_ones() {
        let populated = br#"{
            "rate_limits": {
                "five_hour": {"used_percentage": 42.5, "resets_at": 2000},
                "seven_day": {"used_percentage": 81, "resets_at": 3000}
            }
        }"#;
        let parsed = parse_claude_statusline(populated, 1000).expect("status-line usage");
        assert_eq!(parsed.windows.len(), 2);
        assert_eq!(parsed.windows[0].label, "5h");
        assert_eq!(parsed.windows[0].used_percent, 42.5);
        assert_eq!(parsed.windows[0].resets_at, Some(2000));
        assert_eq!(parsed.windows[1].label, "7d");

        let missing = br#"{"rate_limits":{"five_hour":null,"seven_day":{"used_percentage":25,"resets_at":4000}}}"#;
        let parsed = parse_claude_statusline(missing, 1000).expect("remaining window");
        assert_eq!(parsed.windows.len(), 1);
        assert_eq!(parsed.windows[0].label, "7d");

        let expired = br#"{"rate_limits":{"five_hour":{"used_percentage":99,"resets_at":900},"seven_day":{"used_percentage":30,"resets_at":5000}}}"#;
        let parsed = parse_claude_statusline(expired, 1000).expect("unexpired window");
        assert_eq!(parsed.windows.len(), 1);
        assert_eq!(parsed.windows[0].label, "7d");
        assert!(
            parse_claude_statusline(
                br#"{"rate_limits":{"five_hour":{"used_percentage":99,"resets_at":900}}}"#,
                1000
            )
            .is_none()
        );
    }

    #[test]
    fn claude_consent_off_sanitizes_configured_label_without_statusline_snapshot() {
        let home = UsageHome {
            provider: "claude".into(),
            dir: PathBuf::from("/fixture/claude-home"),
            origin: HomeOrigin::Configured,
            label: Some("work\rZAP".into()),
        };
        let cfg = UsageConfig {
            allow_network: false,
            ..hermetic(&["claude"])
        };
        let row = claude_usage_with(&cfg, None, &home, |_| None, |_| None);

        assert_eq!(row.account_label, "workZAP");
        assert_eq!(row.reason, thegn_core::usage::UsageReason::ConsentOff);
        assert!(!row.account_label.chars().any(char::is_control));
    }

    #[test]
    fn claude_legacy_fetch_sanitizes_configured_label() {
        let home = UsageHome {
            provider: "claude".into(),
            dir: PathBuf::from("/fixture/claude-home"),
            origin: HomeOrigin::Configured,
            label: Some(format!("work\rZAP{}", "x".repeat(80))),
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["claude"])
        };
        let row = claude_usage_at_with(&cfg, None, &home, "http://127.0.0.1:1/usage", |_| {
            Some(thegn_core::usage::ClaudeCreds {
                token: "fixture-token".into(),
                plan: None,
                rate_limit_tier: None,
                expires_at: None,
            })
        });

        assert_eq!(row.account_label, format!("workZAP{}", "x".repeat(57)));
        assert!(!row.account_label.chars().any(char::is_control));
        assert!(row.account_label.chars().count() <= 64);
    }

    #[test]
    fn codex_app_server_maps_documented_rate_limit_windows() {
        let snapshot = serde_json::json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "primary": {"usedPercent": 23, "windowDurationMins": 300, "resetsAt": 2000},
                    "secondary": {"usedPercent": 80, "windowDurationMins": 10080, "resetsAt": 3000}
                }
            }
        });
        let parsed = parse_codex_app_server(&snapshot, 1000).expect("Codex limits");
        assert_eq!(parsed.windows.len(), 2);
        assert_eq!(parsed.windows[0].label, "session");
        assert_eq!(parsed.windows[0].window_minutes, Some(300));
        assert_eq!(parsed.windows[1].label, "weekly");
        assert_eq!(parsed.windows[1].used_percent, 80.0);
    }

    #[test]
    fn claude_snapshot_precedes_credentials_and_missing_or_expired_data_stays_unknown() {
        let root = tempfile::tempdir().unwrap();
        let home = UsageHome {
            provider: "claude".into(),
            dir: root.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: Some("Claude fixture".into()),
        };
        let cfg = UsageConfig {
            enabled: true,
            allow_network: true,
            ..hermetic(&["claude"])
        };
        let credential_reads = AtomicUsize::new(0);
        let snapshot =
            br#"{"rate_limits":{"five_hour":{"used_percentage":40,"resets_at":9999999999}}}"#;
        let row = claude_usage_with(
            &cfg,
            None,
            &home,
            |_| Some(snapshot.to_vec()),
            |_| {
                credential_reads.fetch_add(1, Ordering::SeqCst);
                None
            },
        );
        assert_eq!(row.state, thegn_core::usage::UsageState::Ok);
        assert_eq!(credential_reads.load(Ordering::SeqCst), 0);

        let no_snapshot_cfg = UsageConfig {
            allow_network: false,
            ..cfg.clone()
        };
        let missing = claude_usage_with(
            &no_snapshot_cfg,
            None,
            &home,
            |_| None,
            |_| {
                credential_reads.fetch_add(1, Ordering::SeqCst);
                None
            },
        );
        assert_eq!(missing.reason, thegn_core::usage::UsageReason::ConsentOff);
        let expired = claude_usage_with(
            &no_snapshot_cfg,
            None,
            &home,
            |_| {
                Some(
                    br#"{"rate_limits":{"five_hour":{"used_percentage":90,"resets_at":1}}}"#
                        .to_vec(),
                )
            },
            |_| {
                credential_reads.fetch_add(1, Ordering::SeqCst);
                None
            },
        );
        assert_eq!(expired.reason, thegn_core::usage::UsageReason::ConsentOff);
        assert_eq!(credential_reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn codex_app_server_signed_out_and_unavailable_are_unknown_rows() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("auth.json"), b"{}").unwrap();
        let home = UsageHome {
            provider: "codex".into(),
            dir: root.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: Some("Codex fixture".into()),
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["codex"])
        };
        let signed_out = codex_usage_with(&cfg, &home, 1000, |_| Ok(None));
        assert_eq!(signed_out.reason, thegn_core::usage::UsageReason::SignedOut);
        let note = signed_out.note.as_deref().unwrap_or_default();
        assert!(note.starts_with("signed out"), "{note}");
        assert!(note.contains("codex login"), "{note}");
        assert!(note.contains(&root.path().display().to_string()), "{note}");
        assert!(!note.contains("unavailable"), "{note}");
        let unavailable =
            codex_usage_with(&cfg, &home, 1000, |_| Err(CodexProbeError::Unavailable));
        assert_eq!(
            unavailable.state,
            thegn_core::usage::UsageState::Unavailable
        );
        assert_eq!(unavailable.note.as_deref(), Some("app-server unavailable"));
        for (error, expected) in [
            (
                CodexProbeError::UnsupportedAccount,
                "unsupported Codex account",
            ),
            (CodexProbeError::QueryFailed, "usage query failed"),
        ] {
            let row = codex_usage_with(&cfg, &home, 1000, |_| Err(error));
            let note = row.note.as_deref().unwrap_or_default();
            assert!(note.starts_with(expected), "{note}");
            assert!(!note.contains("app-server unavailable"), "{note}");
        }
        let offline = codex_usage_with(&hermetic(&["codex"]), &home, 1000, |_| {
            panic!("network-off Codex gather must not start app-server")
        });
        assert_eq!(offline.reason, thegn_core::usage::UsageReason::ConsentOff);
    }

    #[test]
    fn app_server_auth_required_error_is_recognised() {
        let auth = serde_json::json!({"code": -32600, "message": "authentication required"});
        let other = serde_json::json!({"code": -32603, "message": "boom"});
        assert!(app_server_error_is_auth(&auth));
        assert!(!app_server_error_is_auth(&other));
    }

    #[test]
    fn codex_homes_are_discovered_and_signed_out_one_is_not_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let ambient = temp.path().join("ambient");
        let signed_in = temp.path().join("signed-in");
        let signed_out = temp.path().join("signed-out");
        for dir in [&ambient, &signed_in, &signed_out] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(signed_in.join("auth.json"), b"{}").unwrap();
        let env = thegn_core::testenv::IsolatedState::with_env(&[(
            "CODEX_HOME",
            ambient.to_str().unwrap(),
        )]);
        // `$HOME/.codex` is a second, distinct ambient home.
        let default_home = env.root().join(".codex");
        std::fs::create_dir_all(&default_home).unwrap();
        let cfg = UsageConfig {
            allow_network: true,
            codex_homes: vec![
                signed_in.display().to_string(),
                signed_out.display().to_string(),
                // A duplicate of an ambient home must collapse.
                ambient.display().to_string(),
            ],
            ..hermetic(&["codex"])
        };
        let mut dirs: Vec<PathBuf> = usage::discover_homes(&candidate_homes(&cfg, &[]))
            .into_iter()
            .map(|home| home.dir)
            .collect();
        dirs.sort();
        let mut expected = vec![
            ambient.clone(),
            default_home.clone(),
            signed_in.clone(),
            signed_out.clone(),
        ];
        expected.sort();
        assert_eq!(dirs, expected);

        // The production row path with the app-server injected at the JSON-RPC
        // layer: only the signed-in home may start a probe.
        let rows: Vec<AccountUsage> = usage::discover_homes(&candidate_homes(&cfg, &[]))
            .iter()
            .map(|home| {
                codex_usage_with(&cfg, home, 1000, |dir| {
                    assert_eq!(dir, signed_in, "only the signed-in home may be probed");
                    probe_with_replies(&[
                        serde_json::json!({"id": 1, "result": {}}),
                        serde_json::json!({"id": 2, "result": {"account": {"type": "chatgpt"}}}),
                        serde_json::json!({"id": 3, "result": {
                            "rateLimits": {"primary": {"usedPercent": 10, "windowDurationMins": 300}}
                        }}),
                    ])
                })
            })
            .collect();
        for row in &rows {
            let home = row.home.as_deref().unwrap();
            if home == signed_in {
                assert_eq!(row.state, thegn_core::usage::UsageState::Ok);
                assert_eq!(row.windows[0].used_percent, 10.0);
            } else {
                assert_eq!(row.reason, thegn_core::usage::UsageReason::SignedOut);
                let note = row.note.as_deref().unwrap_or_default();
                assert!(note.contains(&home.display().to_string()), "{note}");
                assert!(!note.contains("unavailable"), "{note}");
            }
        }
    }

    #[test]
    fn codex_home_without_auth_is_signed_out_regardless_of_consent_or_codex() {
        let root = tempfile::tempdir().unwrap();
        let home = UsageHome {
            provider: "codex".into(),
            dir: root.path().to_path_buf(),
            origin: HomeOrigin::Default,
            label: None,
        };
        // No local rollout, no auth.json: signed out with consent off, and with
        // consent on without ever starting (or needing) a codex executable.
        for allow_network in [false, true] {
            let cfg = UsageConfig {
                allow_network,
                ..hermetic(&["codex"])
            };
            let row = codex_usage_with(&cfg, &home, 1000, |_| {
                panic!("a home with no login must not start app-server")
            });
            assert_eq!(row.reason, thegn_core::usage::UsageReason::SignedOut);
            let note = row.note.as_deref().unwrap_or_default();
            assert!(note.contains(&root.path().display().to_string()), "{note}");
            assert!(!note.contains("unavailable"), "{note}");
        }
    }

    /// Feed canned JSON-RPC replies to the production probe conversation.
    fn probe_with_replies(
        replies: &[serde_json::Value],
    ) -> Result<Option<serde_json::Value>, CodexProbeError> {
        let wire: String = replies.iter().map(|reply| format!("{reply}\n")).collect();
        codex_probe_session(
            Vec::<u8>::new(),
            &mut std::io::Cursor::new(wire.into_bytes()),
        )
    }

    #[test]
    fn codex_probe_classifies_replies_without_blaming_the_app_server() {
        let handshake = serde_json::json!({"id": 1, "result": {}});
        let chatgpt = serde_json::json!({"id": 2, "result": {"account": {"type": "chatgpt"}}});
        let auth_error = |id: u64| serde_json::json!({"id": id, "error": {"code": -32600, "message": "authentication required"}});
        let other_error =
            |id: u64| serde_json::json!({"id": id, "error": {"code": -32603, "message": "boom"}});

        // Signed out: null account, or an authentication-required error.
        assert_eq!(
            probe_with_replies(&[
                handshake.clone(),
                serde_json::json!({"id": 2, "result": {"account": null}}),
            ]),
            Ok(None)
        );
        assert_eq!(
            probe_with_replies(&[handshake.clone(), auth_error(2)]),
            Ok(None)
        );
        assert_eq!(
            probe_with_replies(&[handshake.clone(), chatgpt.clone(), auth_error(3)]),
            Ok(None)
        );
        // Post-handshake failures keep their own reasons.
        assert_eq!(
            probe_with_replies(&[handshake.clone(), other_error(2)]),
            Err(CodexProbeError::QueryFailed)
        );
        assert_eq!(
            probe_with_replies(&[handshake.clone(), chatgpt.clone(), other_error(3)]),
            Err(CodexProbeError::QueryFailed)
        );
        assert_eq!(
            probe_with_replies(std::slice::from_ref(&handshake)),
            Err(CodexProbeError::QueryFailed)
        );
        assert_eq!(
            probe_with_replies(&[
                handshake.clone(),
                serde_json::json!({"id": 2, "result": {"account": {"type": "apiKey"}}}),
            ]),
            Err(CodexProbeError::UnsupportedAccount)
        );
        // Only a failed handshake is "unavailable".
        assert_eq!(
            probe_with_replies(&[other_error(1)]),
            Err(CodexProbeError::Unavailable)
        );
        assert_eq!(probe_with_replies(&[]), Err(CodexProbeError::Unavailable));
        // A good conversation returns the rate-limit result.
        let limits = serde_json::json!({"rateLimits": {"primary": {"usedPercent": 1}}});
        assert_eq!(
            probe_with_replies(&[
                handshake,
                chatgpt,
                serde_json::json!({"id": 3, "result": limits.clone()}),
            ]),
            Ok(Some(limits))
        );
    }

    #[test]
    fn codex_probe_signed_out_row_names_the_directory_and_startup_failure_stays_unavailable() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("auth.json"), b"{}").unwrap();
        let home = UsageHome {
            provider: "codex".into(),
            dir: root.path().to_path_buf(),
            origin: HomeOrigin::Default,
            label: None,
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["codex"])
        };
        let signed_out = codex_usage_with(&cfg, &home, 1000, |_| {
            probe_with_replies(&[
                serde_json::json!({"id": 1, "result": {}}),
                serde_json::json!({"id": 2, "error": {"message": "authentication required"}}),
            ])
        });
        assert_eq!(signed_out.reason, thegn_core::usage::UsageReason::SignedOut);
        assert_eq!(
            signed_out.note.as_deref(),
            Some(codex_signed_out_note(root.path()).as_str())
        );
        let startup = codex_usage_with(&cfg, &home, 1000, |_| probe_with_replies(&[]));
        assert_eq!(startup.note.as_deref(), Some("app-server unavailable"));
    }

    #[test]
    fn codex_local_rollout_is_visible_without_consent_and_partial_data_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout-1.jsonl");
        std::fs::write(
            &rollout,
            br#"{"timestamp":1700000000,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":123,"output_tokens":10}},"rate_limits":{"primary":{"used_percent":64.5,"window_minutes":300,"resets_at":1700003600}}}}"#,
        )
        .unwrap();
        let home = UsageHome {
            provider: "codex".into(),
            dir: root.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: Some("Codex fixture".into()),
        };
        let offline = hermetic(&["codex"]);
        let row = codex_usage_with(&offline, &home, 1_700_000_100, |_| {
            panic!("local rollout data must not start app-server")
        });
        assert_eq!(row.state, thegn_core::usage::UsageState::Ok);
        assert_eq!(row.windows[0].used_percent, 64.5);
        assert_eq!(row.tokens.as_ref().map(|tokens| tokens.total), Some(133));
        assert_eq!(row.fetched_at, Some(1_700_000_000));

        std::fs::write(
            &rollout,
            br#"{"timestamp":1700000000,"payload":{"type":"token_count","rate_limits":{"primary":{"resets_at":1700003600}}}}"#,
        )
        .unwrap();
        let partial = codex_usage_with(&offline, &home, 1_700_000_100, |_| {
            panic!("partial local data must not start app-server")
        });
        assert_eq!(partial.state, thegn_core::usage::UsageState::Unavailable);
        assert_eq!(partial.note.as_deref(), Some("no local rate-limit data"));
    }

    #[test]
    fn resolve_identity_falls_back_to_last_good() {
        let home = PathBuf::from("/scratch/claude-home");
        let identity = thegn_core::usage::ClaudeIdentity {
            account_uuid: Some("account".into()),
            organization_uuid: Some("org".into()),
            ..Default::default()
        };
        let mut cache = HashMap::new();
        assert_eq!(
            resolve_identity(&home, Some(identity.clone()), &mut cache),
            Some(identity.clone())
        );
        assert_eq!(resolve_identity(&home, None, &mut cache), Some(identity));
    }

    #[test]
    fn default_home_identity_reads_home_level_fallback_file() {
        let root = tempfile::tempdir().unwrap();
        let default_home = root.path().join(".claude");
        std::fs::create_dir(&default_home).unwrap();
        let fallback = root.path().join(".claude.json");
        std::fs::write(
            &fallback,
            br#"{"oauthAccount":{"emailAddress":"person@example.com","organizationName":"Acme"}}"#,
        )
        .unwrap();
        let home = UsageHome {
            provider: "claude".into(),
            dir: default_home,
            origin: HomeOrigin::Default,
            label: None,
        };
        let (local, fallback_path) = claude_identity_paths(&home, Some(root.path()));
        assert_eq!(fallback_path.as_deref(), Some(fallback.as_path()));
        let identity = claude_identity_at(&local, fallback_path.as_deref())
            .expect("home-level identity fallback");
        assert_eq!(identity.email.as_deref(), Some("person@example.com"));
    }

    #[test]
    fn disabled_config_skips_usage_and_credential_discovery() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"usage-sentinel-never-log"}}"#,
        )
        .unwrap();
        let cfg = UsageConfig {
            enabled: false,
            accounts: vec![thegn_core::usage::UsageAccount {
                name: "fixture".into(),
                provider: "claude".into(),
                dir: dir.path().display().to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(!cfg.enabled);
        assert!(gather(&cfg).is_empty());
        assert!(token_rollup(&cfg).is_none());

        let credential_reads = AtomicUsize::new(0);
        let provider_requests = AtomicUsize::new(0);
        let rows = gather_if_enabled(&cfg, || {
            credential_reads.fetch_add(1, Ordering::SeqCst);
            provider_requests.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        });
        assert!(rows.is_empty());
        assert_eq!(credential_reads.load(Ordering::SeqCst), 0);
        assert_eq!(provider_requests.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn enabled_usage_without_live_consent_skips_both_credential_readers() {
        use std::net::TcpListener;
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/usage", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = requests.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..40 {
                match listener.accept() {
                    Ok((_, _)) => {
                        server_requests.fetch_add(1, Ordering::SeqCst);
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let client = crate::blocking_reqwest_client_builder()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let home = UsageHome {
            provider: "claude".into(),
            dir: PathBuf::from("/fixture/claude-home"),
            origin: HomeOrigin::Configured,
            label: Some("fixture".into()),
        };
        let claude_cfg = UsageConfig {
            enabled: true,
            allow_network: false,
            ..hermetic(&["claude"])
        };
        let claude_reads = AtomicUsize::new(0);
        let row = claude_usage_at_with(&claude_cfg, Some(&client), &home, &endpoint, |_| {
            claude_reads.fetch_add(1, Ordering::SeqCst);
            Some(thegn_core::usage::ClaudeCreds {
                token: "usage-consent-sentinel".into(),
                plan: None,
                rate_limit_tier: None,
                expires_at: None,
            })
        });
        assert_eq!(row.reason, thegn_core::usage::UsageReason::ConsentOff);
        assert_eq!(claude_reads.load(Ordering::SeqCst), 0);

        let antigravity_cfg = UsageConfig {
            enabled: true,
            allow_network: false,
            ..hermetic(&["antigravity"])
        };
        let antigravity_reads = AtomicUsize::new(0);
        let row = antigravity_usage_at_with(
            &antigravity_cfg,
            Some(&client),
            &home,
            thegn_core::util::now(),
            &endpoint,
            |_| {
                antigravity_reads.fetch_add(1, Ordering::SeqCst);
                Some("usage-consent-sentinel".into())
            },
        );
        assert_eq!(row.reason, thegn_core::usage::UsageReason::ConsentOff);
        assert_eq!(antigravity_reads.load(Ordering::SeqCst), 0);
        server.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn invalid_retry_after_is_not_retained_as_loggable_header_text() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "usage-consent-sentinel".parse().unwrap(),
        );
        assert_eq!(safe_retry_after(&headers), None);
        headers.insert(reqwest::header::RETRY_AFTER, "00037".parse().unwrap());
        assert_eq!(safe_retry_after(&headers).as_deref(), Some("37"));
    }

    #[test]
    fn claude_local_credentials_classify_signed_out_expired_and_consent_off() {
        let dir = tempfile::tempdir().unwrap();
        let home = UsageHome {
            provider: "claude".into(),
            dir: dir.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: Some("fixture".into()),
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["claude"])
        };

        std::fs::write(
            dir.path().join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":""}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_usage(&cfg, None, &home).reason,
            thegn_core::usage::UsageReason::SignedOut
        );

        std::fs::write(
            dir.path().join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"x","expiresAt":"2000-01-01T00:00:00Z"}}"#,
        )
        .unwrap();
        // No client is supplied. SessionExpired proves the expired path returns
        // before constructing or sending an HTTP request.
        assert_eq!(
            claude_usage(&cfg, None, &home).reason,
            thegn_core::usage::UsageReason::SessionExpired
        );

        std::fs::write(
            dir.path().join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"x"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_usage(&cfg, None, &home).reason,
            thegn_core::usage::UsageReason::Other("no http client".into())
        );
        let consent_cfg = UsageConfig {
            allow_network: false,
            ..cfg
        };
        std::fs::write(
            dir.path().join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"usage-sentinel-never-log"}}"#,
        )
        .unwrap();
        let row = claude_usage(&consent_cfg, None, &home);
        assert_eq!(row.reason, thegn_core::usage::UsageReason::ConsentOff);
        assert!(!format!("{row:?}").contains("usage-sentinel-never-log"));
    }

    #[test]
    fn absent_antigravity_home_produces_no_row() {
        let missing = std::env::temp_dir().join(format!(
            "tg-antigravity-missing-{}",
            thegn_core::util::now()
        ));
        let cfg = UsageConfig {
            accounts: vec![thegn_core::usage::UsageAccount {
                name: "missing".into(),
                provider: "antigravity".into(),
                dir: missing.display().to_string(),
                ..Default::default()
            }],
            ..hermetic(&["antigravity"])
        };
        assert!(gather(&cfg).is_empty());
    }

    #[test]
    fn codex_app_server_usage_does_not_require_rollout_sessions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.json"), b"{}").unwrap();
        let home = UsageHome {
            provider: "codex".into(),
            dir: dir.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: None,
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["codex"])
        };
        let snapshot = serde_json::json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "primary": {"usedPercent": 23, "windowDurationMins": 300, "resetsAt": 2000}
                }
            }
        });
        let row = codex_usage_with(&cfg, &home, 1000, |_| Ok(Some(snapshot)));
        assert_eq!(row.state, thegn_core::usage::UsageState::Ok);
        assert_eq!(row.windows[0].used_percent, 23.0);
    }

    #[test]
    fn codex_missing_install_has_structured_reason() {
        let dir = tempfile::tempdir().unwrap();
        let home = UsageHome {
            provider: "codex".into(),
            dir: dir.path().join("missing-codex-home"),
            origin: HomeOrigin::Configured,
            label: None,
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["codex"])
        };
        let row = codex_usage_with(&cfg, &home, 0, |_| {
            panic!("missing Codex home must not start app-server")
        });
        assert_eq!(row.reason, thegn_core::usage::UsageReason::NotInstalled);
    }

    #[test]
    fn claude_http_states_preserve_retry_after_status_and_connect_failure() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"x"}}"#,
        )
        .unwrap();
        let home = UsageHome {
            provider: "claude".into(),
            dir: dir.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: None,
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["claude"])
        };
        let client = crate::blocking_reqwest_client_builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 2048];
            let read = socket.read(&mut request).unwrap();
            assert!(read > 0, "request must reach the local server");
            socket
                .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 37\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let url = format!("http://{addr}/usage");
        let limited = claude_usage_at(&cfg, Some(&client), &home, &url);
        server.join().unwrap();
        assert_eq!(
            limited.reason,
            thegn_core::usage::UsageReason::RateLimited {
                retry_after: Some("37".into())
            }
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 2048];
            let _ = socket.read(&mut request);
            socket
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let unavailable =
            claude_usage_at(&cfg, Some(&client), &home, &format!("http://{addr}/usage"));
        server.join().unwrap();
        assert_eq!(
            unavailable.reason,
            thegn_core::usage::UsageReason::Http(503)
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let unreachable =
            claude_usage_at(&cfg, Some(&client), &home, &format!("http://{addr}/usage"));
        assert_eq!(
            unreachable.reason,
            thegn_core::usage::UsageReason::Unreachable
        );
    }

    #[test]
    fn usage_lookup_does_not_follow_redirect_to_another_origin() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"synthetic-token"}}"#,
        )
        .unwrap();
        let home = UsageHome {
            provider: "claude".into(),
            dir: dir.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: None,
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["claude"])
        };

        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let target_url = format!("http://{}/leak", target.local_addr().unwrap());
        let source = TcpListener::bind("127.0.0.1:0").unwrap();
        let source_addr = source.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = source.accept().unwrap();
            let mut request = [0; 2048];
            let read = socket.read(&mut request).unwrap();
            assert!(read > 0, "request must reach the local server");
            write!(
                socket,
                "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });

        let client = shared_client();
        assert!(client.is_some());
        let result = claude_usage_at(&cfg, client, &home, &format!("http://{source_addr}/usage"));
        server.join().unwrap();
        assert_eq!(result.reason, thegn_core::usage::UsageReason::Http(302));
        assert!(matches!(
            target.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[test]
    fn opted_in_rate_limit_poll_does_not_log_invalid_retry_after_credential() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Self;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let sentinel = "usage-log-sentinel-credential";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".credentials.json"),
            format!(r#"{{"claudeAiOauth":{{"accessToken":"{sentinel}"}}}}"#),
        )
        .unwrap();
        let home = UsageHome {
            provider: "claude".into(),
            dir: dir.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: Some("fixture".into()),
        };
        let cfg = UsageConfig {
            enabled: true,
            allow_network: true,
            ..hermetic(&["claude"])
        };
        let client = crate::blocking_reqwest_client_builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 2048];
            let _ = socket.read(&mut request);
            socket
                .write_all(
                    format!(
                        concat!(
                            "HTTP/1.1 429 Too Many Requests\r\n",
                            "Retry-After: {sentinel}\r\n",
                            "Content-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        sentinel = sentinel
                    )
                    .as_bytes(),
                )
                .unwrap();
        });
        let capture = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .without_time()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let row = claude_usage_at(&cfg, Some(&client), &home, &format!("http://{addr}/usage"));
        server.join().unwrap();
        tracing::subscriber::with_default(subscriber, || log_gathered_row(&row));
        let output = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("usage account gathered"), "{output}");
        assert!(!output.contains(sentinel), "{output}");
    }

    /// A config that touches nothing outside what the test sets up: no profile
    /// scan, no explicit accounts. The harnesses' own default homes are still
    /// resolved from the environment, which is why assertions below are about
    /// *states*, never about how many rows came back.
    fn hermetic(providers: &[&str]) -> UsageConfig {
        UsageConfig {
            enabled: true,
            allow_network: false,
            discover_profiles: false,
            profile_roots: Vec::new(),
            providers: providers.iter().map(|s| (*s).to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn gather_ignores_unknown_providers() {
        // An unknown id resolves to no credential home, so it contributes no
        // row — matching what `[usage] providers` documents ("an unknown id is
        // ignored"). It used to emit an "unknown provider" row instead.
        assert!(gather(&hermetic(&["nope"])).is_empty());
    }

    #[test]
    fn claude_and_antigravity_respect_network_off() {
        // With network off, network-backed providers never Ok — they report a
        // deterministic Unavailable reason regardless of local creds.
        for acc in gather(&hermetic(&["claude", "antigravity"])) {
            assert_eq!(acc.state, thegn_core::usage::UsageState::Unavailable);
        }
    }

    #[test]
    fn configured_accounts_add_rename_and_exclude_homes() {
        let tmp = tmpdir("cfgacct");
        let work = tmp.join("work");
        let skip = tmp.join("skip");
        for d in [&work, &skip] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join(".credentials.json"), b"{}").unwrap();
        }
        let cfg = UsageConfig {
            accounts: vec![
                thegn_core::usage::UsageAccount {
                    name: "work".into(),
                    provider: "claude".into(),
                    dir: work.display().to_string(),
                    label: "Work account".into(),
                    enabled: true,
                },
                thegn_core::usage::UsageAccount {
                    name: "skip".into(),
                    provider: "claude".into(),
                    dir: skip.display().to_string(),
                    enabled: false,
                    ..Default::default()
                },
                // A dir-less entry is not a home and must be skipped rather
                // than producing a row for the current working directory.
                thegn_core::usage::UsageAccount {
                    name: "nodir".into(),
                    provider: "claude".into(),
                    ..Default::default()
                },
            ],
            ..hermetic(&["claude"])
        };
        let rows = gather(&cfg);
        assert!(
            rows.iter().any(|r| r.account_label == "Work account"),
            "configured label wins: {:?}",
            rows.iter().map(|r| &r.account_label).collect::<Vec<_>>()
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.home.as_deref() == Some(skip.as_path())),
            "an `enabled = false` entry must be excluded"
        );
        std::fs::remove_dir_all(&tmp).ok(); // best-effort: test tmp cleanup
    }

    #[test]
    fn configured_provider_drops_its_default_home_unconfigured_keeps_it() {
        // Antigravity's default home is derived from `$HOME` alone (it need not
        // exist), which makes both halves of the rule assertable without
        // touching the developer's real credential homes.
        if std::env::var("HOME").is_err() {
            return; // no `$HOME` → no default home to reason about
        }
        let tmp = tmpdir("explicit");
        std::fs::create_dir_all(&tmp).unwrap();

        // (b) No account for the provider → its default home is still offered.
        let bare = candidate_homes(&hermetic(&["antigravity"]), &[]);
        assert!(
            bare.iter()
                .any(|c| c.provider == "antigravity" && c.origin == HomeOrigin::Default),
            "an unconfigured provider keeps its zero-config default home: {bare:?}"
        );

        // (a) An explicit dir for the provider → no default home for it, only
        // the configured one.
        let cfg = UsageConfig {
            accounts: vec![thegn_core::usage::UsageAccount {
                name: "work".into(),
                provider: "antigravity".into(),
                dir: tmp.display().to_string(),
                ..Default::default()
            }],
            ..hermetic(&["antigravity"])
        };
        let homes = candidate_homes(&cfg, &[]);
        assert!(
            !homes
                .iter()
                .any(|c| c.provider == "antigravity" && c.origin == HomeOrigin::Default),
            "an explicit account dir suppresses that provider's default home: {homes:?}"
        );
        assert!(
            homes
                .iter()
                .any(|c| c.origin == HomeOrigin::Configured && c.dir == tmp),
            "the configured home is still there: {homes:?}"
        );

        // A disabled entry is an opt-out of one home, not a statement about
        // where the provider lives, so the default home survives it.
        let cfg = UsageConfig {
            accounts: vec![thegn_core::usage::UsageAccount {
                name: "off".into(),
                provider: "antigravity".into(),
                dir: tmp.display().to_string(),
                enabled: false,
                ..Default::default()
            }],
            ..hermetic(&["antigravity"])
        };
        assert!(
            candidate_homes(&cfg, &[])
                .iter()
                .any(|c| c.provider == "antigravity" && c.origin == HomeOrigin::Default),
            "a disabled entry must not suppress the default home"
        );

        // The rule is per provider: configuring claude leaves codex alone.
        let cfg = UsageConfig {
            accounts: vec![thegn_core::usage::UsageAccount {
                name: "work".into(),
                provider: "claude".into(),
                dir: tmp.display().to_string(),
                ..Default::default()
            }],
            ..hermetic(&["claude", "antigravity"])
        };
        let homes = candidate_homes(&cfg, &[]);
        assert!(
            !homes
                .iter()
                .any(|c| c.provider == "claude" && c.origin == HomeOrigin::Default),
            "{homes:?}"
        );
        assert!(
            homes
                .iter()
                .any(|c| c.provider == "antigravity" && c.origin == HomeOrigin::Default),
            "{homes:?}"
        );
        std::fs::remove_dir_all(&tmp).ok(); // best-effort: test tmp cleanup
    }

    #[test]
    fn scan_profile_root_finds_both_home_layouts() {
        let tmp = tmpdir("scan");
        // `~/.claude-profiles/<name>` is a fake $HOME: creds one level in.
        let nested = tmp.join("alpha").join(".claude");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join(".credentials.json"), b"{}").unwrap();
        // An adopted CLAUDE_CONFIG_DIR holds them at its own top level.
        let flat = tmp.join("beta");
        std::fs::create_dir_all(&flat).unwrap();
        std::fs::write(flat.join(".credentials.json"), b"{}").unwrap();
        // A directory with no auth marker is not a home.
        std::fs::create_dir_all(tmp.join("empty")).unwrap();
        // Neither is a loose file.
        std::fs::write(tmp.join("stray"), b"x").unwrap();

        let found = scan_profile_root(&tmp, &["claude".to_string()]);
        let mut dirs: Vec<_> = found.iter().map(|c| c.dir.clone()).collect();
        dirs.sort();
        assert_eq!(dirs, vec![nested, flat]);
        assert!(found.iter().all(|c| c.origin == HomeOrigin::Discovered));

        // An absent root is the normal case, not an error.
        assert!(scan_profile_root(&tmp.join("nope"), &["claude".to_string()]).is_empty());
        std::fs::remove_dir_all(&tmp).ok(); // best-effort: test tmp cleanup
    }

    #[test]
    fn provider_derived_root_admits_another_enabled_providers_home() {
        let temp = tempfile::tempdir().unwrap();
        let profile_root = temp.path().join("profiles");
        let active_home = profile_root.join("active/.claude");
        let codex_home = profile_root.join("codex/.codex");
        let isolated_codex_home = temp.path().join("codex-home");
        std::fs::create_dir_all(&active_home).unwrap();
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::create_dir_all(&isolated_codex_home).unwrap();
        let claude_marker = account::provider("claude").unwrap().auth_marker;
        let codex_marker = account::provider("codex").unwrap().auth_marker;
        std::fs::write(active_home.join(claude_marker), b"{} ").unwrap();
        std::fs::write(codex_home.join(codex_marker), b"{} ").unwrap();
        let _env = thegn_core::testenv::IsolatedState::with_env(&[
            ("CLAUDE_CONFIG_DIR", active_home.to_str().unwrap()),
            ("CODEX_HOME", isolated_codex_home.to_str().unwrap()),
        ]);
        let cfg = UsageConfig {
            discover_profiles: true,
            profile_roots: Vec::new(),
            providers: vec!["claude".into(), "codex".into()],
            ..Default::default()
        };

        assert!(discovery_roots(&cfg).contains(&profile_root));
        assert!(discovered_root_is_current(&profile_root, "codex", &cfg));
        assert!(candidate_homes(&cfg, &[]).iter().any(|candidate| {
            candidate.provider == "codex"
                && candidate.dir == codex_home
                && candidate.origin == HomeOrigin::Discovered
        }));

        let claude_only = UsageConfig {
            providers: vec!["claude".into()],
            ..cfg
        };
        assert!(!discovered_root_is_current(
            &profile_root,
            "codex",
            &claude_only
        ));
        assert!(
            !candidate_homes(&claude_only, &[])
                .iter()
                .any(|candidate| { candidate.provider == "codex" && candidate.dir == codex_home })
        );
    }

    #[test]
    fn ambient_default_home_does_not_make_the_users_parent_dir_a_profile_root() {
        // `$HOME/.claude` has the `<root>/<profile>/.claude` shape, but its
        // "root" is the directory holding every user's home. It used to be
        // admitted as a profile root, scanning other users' credential homes.
        let temp = tempfile::tempdir().unwrap();
        let user_home = temp.path().join("users/me");
        let neighbour = temp.path().join("users/someone-else/.claude");
        std::fs::create_dir_all(user_home.join(".claude")).unwrap();
        std::fs::create_dir_all(&neighbour).unwrap();
        let marker = account::provider("claude").unwrap().auth_marker;
        std::fs::write(user_home.join(".claude").join(marker), b"{} ").unwrap();
        std::fs::write(neighbour.join(marker), b"{} ").unwrap();
        let aliased_home = user_home.join("../me");
        let mut env = thegn_core::testenv::state_env_all(&user_home);
        env.push(("CLAUDE_CONFIG_DIR", aliased_home.join(".claude")));
        let env: Vec<_> = env
            .iter()
            .map(|(key, value)| (*key, value.to_str().unwrap()))
            .collect();
        let _env = thegn_core::testenv::EnvGuard::set(&env);
        let cfg = UsageConfig {
            discover_profiles: true,
            profile_roots: Vec::new(),
            providers: vec!["claude".into()],
            ..Default::default()
        };

        assert!(
            discovery_roots(&cfg).is_empty(),
            "{:?}",
            discovery_roots(&cfg)
        );
        assert!(
            !candidate_homes(&cfg, &[])
                .iter()
                .any(|candidate| candidate.dir == neighbour),
            "another user's home must not be discovered"
        );
    }

    #[test]
    fn derived_profile_root_only_comes_from_a_profile_home() {
        let user_home = Path::new("/home/me");
        assert_eq!(
            derived_profile_root(
                Path::new("/home/me/.claude-profiles/work/.claude"),
                ".claude",
                Some(user_home)
            ),
            Some(PathBuf::from("/home/me/.claude-profiles"))
        );
        assert_eq!(
            derived_profile_root(Path::new("/home/me/.claude"), ".claude", Some(user_home)),
            None
        );
        assert_eq!(
            derived_profile_root(Path::new("/home/me/elsewhere"), ".claude", Some(user_home)),
            None
        );
        assert_eq!(
            derived_profile_root(Path::new("/p/.claude"), ".claude", None),
            None
        );
    }

    #[test]
    fn panicked_fetch_reports_its_own_provider_and_home() {
        let home = UsageHome {
            provider: "antigravity".into(),
            dir: PathBuf::from("/fixture/antigravity-cli"),
            origin: HomeOrigin::Default,
            label: None,
        };
        let ok = UsageHome {
            provider: "antigravity".into(),
            dir: PathBuf::from("/fixture/other"),
            origin: HomeOrigin::Configured,
            label: Some("other".into()),
        };
        let rows = fetch_concurrently(&[home.clone(), ok], |h| {
            assert!(h.label.is_some(), "fixture fetch panics");
            AccountUsage::unavailable("antigravity", "other", "fixture")
        });
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].provider, "antigravity");
        assert_eq!(rows[0].home.as_deref(), Some(home.dir.as_path()));
        assert_eq!(rows[0].note.as_deref(), Some("gather panicked"));
        assert_eq!(rows[1].note.as_deref(), Some("fixture"));
    }

    #[test]
    fn token_rollup_reads_a_profile_under_another_homes_derived_root() {
        let temp = tempfile::tempdir().unwrap();
        let profile_root = temp.path().join("profiles");
        let active_home = profile_root.join("active/.claude");
        let discovered_home = profile_root.join("work/.claude");
        std::fs::create_dir_all(&active_home).unwrap();
        std::fs::create_dir_all(&discovered_home).unwrap();
        let marker = account::provider("claude").unwrap().auth_marker;
        std::fs::write(active_home.join(marker), b"{} ").unwrap();
        std::fs::write(discovered_home.join(marker), b"{} ").unwrap();
        let transcript_dir = discovered_home.join("projects/project");
        std::fs::create_dir_all(&transcript_dir).unwrap();
        std::fs::write(
            transcript_dir.join("session.jsonl"),
            br#"{"requestId":"r1","timestamp":"2026-08-22T10:00:00.000Z","cwd":"/work/project","message":{"id":"m1","model":"claude-opus-4-8","usage":{"input_tokens":10,"output_tokens":2}}}"#,
        )
        .unwrap();
        let _env = thegn_core::testenv::IsolatedState::with_env(&[(
            "CLAUDE_CONFIG_DIR",
            active_home.to_str().unwrap(),
        )]);
        let cfg = UsageConfig {
            enabled: true,
            token_rollups: true,
            discover_profiles: true,
            profile_roots: Vec::new(),
            providers: vec!["claude".into()],
            ..Default::default()
        };

        let result = token_rollup(&cfg).expect("rollup enabled");
        assert_eq!(result.rollup.total.input, 10);
        assert_eq!(result.rollup.total.output, 2);
    }

    #[test]
    fn token_rollup_reports_capped_and_invalid_lines_while_folding_valid_neighbors() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".claude");
        let project = home.join("projects/project");
        std::fs::create_dir_all(&project).unwrap();
        let marker = account::provider("claude").unwrap().auth_marker;
        std::fs::write(home.join(marker), b"{}").unwrap();
        let mut transcript = br#"{"requestId":"r1","message":{"id":"m1","model":"claude-opus-4-8","usage":{"input_tokens":10,"output_tokens":2}}}"#.to_vec();
        transcript.extend_from_slice(b"\n\xff\n");
        transcript.extend_from_slice(br#"{"requestId":"r2","message":{"id":"m2","model":"claude-opus-4-8","usage":{"input_tokens":5,"output_tokens":1}}}"#);
        transcript.push(b'\n');
        transcript.extend_from_slice(br#"{"requestId":"r3","message":{"id":"m3","model":"claude-opus-4-8","usage":{"input_tokens":100,"output_tokens":10}}}"#);
        transcript.extend(std::iter::repeat_n(b' ', TRANSCRIPT_LINE_CAP));
        transcript.push(b'\n');
        std::fs::write(project.join("session.jsonl"), transcript).unwrap();
        let _env = thegn_core::testenv::IsolatedState::with_env(&[(
            "CLAUDE_CONFIG_DIR",
            home.to_str().unwrap(),
        )]);
        let cfg = UsageConfig {
            enabled: true,
            token_rollups: true,
            providers: vec!["claude".into()],
            ..Default::default()
        };

        let result = token_rollup(&cfg).expect("rollup enabled");
        assert_eq!(result.rollup.records, 2);
        assert_eq!(result.rollup.total.input, 15);
        assert_eq!(result.rollup.total.output, 3);
        assert_eq!(result.skipped, 1, "incomplete transcript must be disclosed");
    }

    #[test]
    fn token_rollup_counts_unopenable_transcript_and_keeps_readable_neighbor() {
        let temp = tempfile::tempdir().unwrap();
        let readable = temp.path().join("readable.jsonl");
        let missing = temp.path().join("missing.jsonl");
        std::fs::write(
            &readable,
            br#"{"requestId":"r1","timestamp":"2026-08-22T10:00:00.000Z","cwd":"/work/project","message":{"id":"m1","model":"claude-opus-4-8","usage":{"input_tokens":10,"output_tokens":2}}}"#,
        )
        .unwrap();
        let files = vec![
            (std::time::SystemTime::now(), missing),
            (std::time::SystemTime::now(), readable),
        ];

        let result = rollup_transcripts(&files);
        assert_eq!(
            result.skipped, 1,
            "a transcript that cannot be opened makes the totals a floor"
        );
        assert_eq!(result.rollup.records, 1);
        assert_eq!(result.rollup.total.input, 10);
        assert_eq!(result.rollup.total.output, 2);
    }

    #[test]
    fn antigravity_gather_keeps_configured_home_rows_distinct() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("antigravity-oauth-token"), "token-a").unwrap();
        std::fs::write(second.join("antigravity-oauth-token"), "token-b").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/quota", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let bytes = stream.read(&mut buffer).unwrap();
                    assert_ne!(bytes, 0, "request ended before its headers");
                    request.extend_from_slice(&buffer[..bytes]);
                }
                let request = String::from_utf8_lossy(&request);
                let percent = if request.contains("Bearer token-a") {
                    31
                } else {
                    assert!(request.contains("Bearer token-b"), "{request}");
                    62
                };
                let body = format!(
                    r#"{{"quotaSummary":{{"quotas":[{{"name":"daily","usedPercent":{percent}}}]}}}}"#
                );
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let cfg = UsageConfig {
            accounts: vec![
                thegn_core::usage::UsageAccount {
                    name: "first".into(),
                    label: "Primary account".into(),
                    provider: "antigravity".into(),
                    dir: first.display().to_string(),
                    ..Default::default()
                },
                thegn_core::usage::UsageAccount {
                    name: "second".into(),
                    label: "Secondary account".into(),
                    provider: "antigravity".into(),
                    dir: second.display().to_string(),
                    ..Default::default()
                },
            ],
            allow_network: true,
            ..hermetic(&["antigravity"])
        };

        let rows = gather_enabled_at(&cfg, &[], &endpoint);
        server.join().unwrap();
        assert_eq!(rows.len(), 2, "both configured accounts survive dedupe");
        assert!(rows.iter().any(|row| {
            row.account_label == "Primary account"
                && row.home.as_deref() == Some(first.as_path())
                && row.windows[0].used_percent == 31.0
        }));
        assert!(rows.iter().any(|row| {
            row.account_label == "Secondary account"
                && row.home.as_deref() == Some(second.as_path())
                && row.windows[0].used_percent == 62.0
        }));
    }

    #[test]
    fn discovered_homes_are_labelled_by_their_profile_dir() {
        let tmp = tmpdir("labels");
        for name in ["regclaude", "regclaude2"] {
            let d = tmp.join(name).join(".claude");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(".credentials.json"), b"{}").unwrap();
        }
        let cfg = UsageConfig {
            discover_profiles: true,
            profile_roots: vec![tmp.display().to_string()],
            ..hermetic(&["claude"])
        };
        let labels: Vec<_> = gather(&cfg).into_iter().map(|r| r.account_label).collect();
        // Every profile's leaf dir is ".claude"; labelling by it would make all
        // rows identical, which is the whole point of the parent fallback.
        assert!(labels.contains(&"regclaude".to_string()), "{labels:?}");
        assert!(labels.contains(&"regclaude2".to_string()), "{labels:?}");
        std::fs::remove_dir_all(&tmp).ok(); // best-effort: test tmp cleanup
    }

    /// A unique scratch dir. Includes the thread id as well as the clock: these
    /// tests run concurrently under nextest and a same-millisecond collision
    /// would have one test deleting another's fixture.
    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tg-usage-{tag}-{}-{:?}",
            thegn_core::util::now(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn newest_rollout_picks_latest_and_ignores_others() {
        let tmp = tmpdir("roll");
        let day = tmp.join("2026").join("08").join("12");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-1-a.jsonl"), b"{}").unwrap();
        // A non-rollout file must be ignored.
        std::fs::write(day.join("history.jsonl"), b"{}").unwrap();
        // Newer file (written second) should win by mtime.
        std::thread::sleep(std::time::Duration::from_millis(10));
        let newer = day.join("rollout-2-b.jsonl");
        std::fs::write(&newer, b"{}").unwrap();
        assert_eq!(newest_rollout(&tmp), Some(newer));
        // Empty tree → None.
        let empty = tmp.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(newest_rollout(&empty), None);
        std::fs::remove_dir_all(&tmp).ok(); // best-effort: test tmp cleanup
    }

    #[test]
    fn repeated_gathers_build_one_client() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".credentials.json"), b"{}").unwrap();
        let cfg = UsageConfig {
            allow_network: true,
            accounts: vec![thegn_core::usage::UsageAccount {
                name: "test-claude".into(),
                provider: "claude".into(),
                dir: home.path().display().to_string(),
                ..Default::default()
            }],
            ..hermetic(&["claude"])
        };

        assert_eq!(gather_with(&cfg, &[]).len(), 1);
        assert_eq!(gather_with(&cfg, &[]).len(), 1);

        assert_eq!(CLIENT_BUILDS.load(Ordering::SeqCst), 1);
    }

    // --- THE-3467 regressions ---------------------------------------------

    #[test]
    fn antigravity_token_is_read_from_each_configured_home() {
        // Two configured homes, two different tokens. The reader used to ignore
        // its home and always read `$HOME/.gemini/antigravity-cli`, so every
        // configured entry re-sent one token.
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("antigravity-oauth-token"), "token-a\n").unwrap();
        std::fs::write(
            b.path().join("antigravity-oauth-token"),
            r#"{"access_token":"token-b"}"#,
        )
        .unwrap();
        assert_eq!(antigravity_token(a.path()).as_deref(), Some("token-a"));
        assert_eq!(antigravity_token(b.path()).as_deref(), Some("token-b"));
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(antigravity_token(empty.path()), None);
    }

    #[test]
    fn antigravity_usage_hands_the_fetched_home_to_the_token_reader() {
        let dir = tempfile::tempdir().unwrap();
        let home = UsageHome {
            provider: "antigravity".into(),
            dir: dir.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: Some("fixture".into()),
        };
        let cfg = UsageConfig {
            allow_network: true,
            ..hermetic(&["antigravity"])
        };
        let mut seen = None;
        let row = antigravity_usage_at_with(&cfg, None, &home, 0, "http://127.0.0.1:9/", |d| {
            seen = Some(d.to_path_buf());
            None
        });
        assert_eq!(row.reason, thegn_core::usage::UsageReason::SignedOut);
        assert_eq!(row.account_label, "fixture");
        assert_eq!(row.home.as_deref(), Some(dir.path()));
        assert_eq!(row.key, format!("antigravity:{}", dir.path().display()));
        assert_eq!(seen.as_deref(), Some(dir.path()));
    }

    #[test]
    fn app_server_reader_rejects_a_line_past_the_cap() {
        // One over-long junk line, then the response being waited for. An
        // unbounded `read_line` buffered the whole junk line, skipped it as
        // non-JSON and returned the response; the bounded reader refuses.
        let mut input = vec![b'x'; APP_SERVER_LINE_CAP + 1];
        input.extend_from_slice(b"\n{\"id\":1,\"result\":{\"ok\":true}}\n");
        let mut reader = std::io::BufReader::with_capacity(16, input.as_slice());
        assert_eq!(read_app_server_response(&mut reader, 1), Err(()));

        // A line within the cap still parses.
        let ok = b"noise\n{\"id\":1,\"result\":{\"ok\":true}}\n";
        let mut reader = std::io::BufReader::new(&ok[..]);
        assert_eq!(
            read_app_server_response(&mut reader, 1),
            Ok(serde_json::json!({"ok": true}))
        );
    }

    #[test]
    fn bounded_line_reader_never_buffers_past_the_cap() {
        let mut input = vec![b'y'; 1000];
        input.extend_from_slice(b"\nshort\ntail");
        let mut reader = std::io::BufReader::with_capacity(8, input.as_slice());
        let mut buf = Vec::new();
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 10).unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(buf.len(), 11);
        skip_rest_of_line(&mut reader).unwrap();
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 10).unwrap(),
            BoundedLine::Line
        );
        assert_eq!(buf, b"short\n");
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 10).unwrap(),
            BoundedLine::Line
        );
        assert_eq!(buf, b"tail");
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 10).unwrap(),
            BoundedLine::Eof
        );
    }

    #[test]
    fn watchdog_timeout_is_not_reported_as_unexpected() {
        // The watchdog fires and exits, dropping its receiver. The old code
        // treated the resulting send error as "stopped unexpectedly".
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let watchdog =
            std::thread::spawn(move || rx.recv_timeout(Duration::from_millis(1)).is_err());
        while !watchdog.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let ended = finish_watchdog(&tx, watchdog).unwrap();
        assert_eq!(ended, WatchdogEnd::TimedOut);
        assert!(!watchdog_should_warn(ended));

        // Finishing before the timeout stands the watchdog down cleanly.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let watchdog =
            std::thread::spawn(move || rx.recv_timeout(Duration::from_secs(30)).is_err());
        let ended = finish_watchdog(&tx, watchdog).unwrap();
        assert_eq!(ended, WatchdogEnd::Finished);
        assert!(!watchdog_should_warn(ended));

        // A watchdog that exited without timing out is the genuine anomaly.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let watchdog = std::thread::spawn(move || {
            drop(rx);
            false
        });
        while !watchdog.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let ended = finish_watchdog(&tx, watchdog).unwrap();
        assert_eq!(ended, WatchdogEnd::Unexpected);
        assert!(watchdog_should_warn(ended));
    }

    #[test]
    fn transcript_stream_skips_oversized_lines_and_bounds_each_chunk() {
        let line_cap = 64;
        let chunk_bytes = 32;
        let mut input = Vec::new();
        input.extend_from_slice(b"first line\n");
        input.extend_from_slice(&vec![b'z'; line_cap * 10]);
        input.extend_from_slice(b"\nsecond line\nunterminated tail");
        let mut reader = std::io::BufReader::with_capacity(16, input.as_slice());
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let oversized = stream_transcript_chunks(&mut reader, line_cap, chunk_bytes, |c| {
            chunks.push(c.to_vec())
        });
        assert_eq!(oversized, 1);
        assert!(chunks.iter().all(|c| c.len() < chunk_bytes + line_cap + 1));
        assert!(chunks.iter().all(|c| c.ends_with(b"\n")));
        assert_eq!(
            chunks.concat(),
            b"first line\nsecond line\nunterminated tail\n".to_vec()
        );
    }

    #[test]
    fn transcript_stream_counts_a_read_error_as_incomplete() {
        // One good line, then the reader fails: the folded line is kept, but
        // the rest of the file was never read, so the transcript is
        // incomplete. The old code broke out silently and reported 0, which
        // let the rollup present a partial total as complete.
        struct FailAfter {
            data: &'static [u8],
        }
        impl std::io::Read for FailAfter {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.data.is_empty() {
                    return Err(std::io::Error::other("disk went away"));
                }
                let n = buf.len().min(self.data.len());
                buf[..n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                Ok(n)
            }
        }
        let mut reader = std::io::BufReader::new(FailAfter {
            data: b"first line\n",
        });
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let incomplete =
            stream_transcript_chunks(&mut reader, 64, 1024, |c| chunks.push(c.to_vec()));
        assert_eq!(
            incomplete, 1,
            "a read error must mark the transcript incomplete"
        );
        assert_eq!(chunks.concat(), b"first line\n".to_vec());
    }

    #[test]
    fn codex_snapshot_is_not_stale_under_the_floored_poll_interval() {
        // `poll_interval_secs = 0` polls every 60 s (the floor), so a snapshot
        // observed 30 s ago is fresh. The staleness check used the raw `0`
        // and marked every local Codex row stale as soon as it was read.
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let now = thegn_core::util::now();
        std::fs::write(
            sessions.join("rollout-1.jsonl"),
            format!(
                r#"{{"timestamp":{},"payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":12.5,"window_minutes":300,"resets_at":{}}}}}}}}}"#,
                now - 30,
                now + 3600
            ),
        )
        .unwrap();
        let mut cfg = UsageConfig {
            poll_interval_secs: 0,
            accounts: vec![thegn_core::usage::UsageAccount {
                name: "codex-fixture".into(),
                provider: "codex".into(),
                dir: root.path().display().to_string(),
                ..Default::default()
            }],
            ..hermetic(&["codex"])
        };
        let rows = gather_enabled_at(&cfg, &[], "http://127.0.0.1:9/");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].state, thegn_core::usage::UsageState::Ok, "{rows:?}");
        assert!(
            !rows[0].stale,
            "a 30 s old snapshot is fresh at a 60 s cadence"
        );
        assert_eq!(stale_after_secs(&cfg), 120);

        // The threshold still has a stale side: older than two 60 s polls.
        std::fs::write(
            sessions.join("rollout-1.jsonl"),
            format!(
                r#"{{"timestamp":{},"payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":12.5,"window_minutes":300,"resets_at":{}}}}}}}}}"#,
                now - 121,
                now + 3600
            ),
        )
        .unwrap();
        let rows = gather_enabled_at(&cfg, &[], "http://127.0.0.1:9/");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].state, thegn_core::usage::UsageState::Ok, "{rows:?}");
        assert!(
            rows[0].stale,
            "a snapshot older than 2 effective polls is stale"
        );

        // An extreme configured interval saturates rather than wrapping or
        // panicking when converted to the staleness threshold.
        cfg.poll_interval_secs = u64::MAX;
        assert_eq!(stale_after_secs(&cfg), i64::MAX);
    }

    #[test]
    fn antigravity_configured_label_is_sanitized() {
        // Every other provider filters a configured label before it reaches
        // the chrome; Antigravity copied it raw, escape sequences included.
        let dir = tempfile::tempdir().unwrap();
        let mut home = UsageHome {
            provider: "antigravity".into(),
            dir: dir.path().to_path_buf(),
            origin: HomeOrigin::Configured,
            label: Some("\u{1b}[31mwork\u{7}".into()),
        };
        let cfg = hermetic(&["antigravity"]);
        let row = antigravity_usage_at_with(&cfg, None, &home, 0, "http://127.0.0.1:9/", |_| None);
        assert_eq!(row.account_label, "[31mwork");
        assert!(!row.account_label.chars().any(char::is_control));

        // A label that filters to nothing keeps the generic name.
        home.label = Some("\u{1b}\u{7}".into());
        let row = antigravity_usage_at_with(&cfg, None, &home, 0, "http://127.0.0.1:9/", |_| None);
        assert_eq!(row.account_label, "Antigravity");
    }

    #[test]
    fn streamed_transcript_fold_matches_a_whole_file_fold() {
        let mut text = String::new();
        for i in 0..50 {
            text.push_str(&format!(
                "{{\"timestamp\":\"2026-12-1{}T00:00:00Z\",\"requestId\":\"r{i}\",\"message\":{{\"id\":\"m{i}\",\"model\":\"claude-x\",\"usage\":{{\"input_tokens\":{i},\"output_tokens\":3}}}}}}\n",
                i % 3
            ));
        }
        let mut whole = thegn_core::usage_tokens::TokenRollup::default();
        thegn_core::usage_tokens::fold_transcript(
            text.as_bytes(),
            "proj",
            &mut std::collections::HashSet::new(),
            &mut whole,
        );
        assert!(whole.total.total() > 0);

        let mut streamed = thegn_core::usage_tokens::TokenRollup::default();
        let mut seen = std::collections::HashSet::new();
        let oversized = stream_transcript_chunks(&mut text.as_bytes(), 4096, 200, |chunk| {
            thegn_core::usage_tokens::fold_transcript(chunk, "proj", &mut seen, &mut streamed)
        });
        assert_eq!(oversized, 0);
        assert_eq!(streamed.total.total(), whole.total.total());
        assert_eq!(streamed.records, whole.records);
    }
}
