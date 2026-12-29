//! Comment/format-preserving config authoring — the *write* half of the config
//! system (the read/resolve half is `config.rs` + `config_resolve.rs`).
//!
//! `thegn env create`/`edit`, `config set`, and the TUI setup wizard all funnel
//! through here so they edit the user's `config.toml` **in place** — via
//! `toml_edit` — without clobbering comments or reformatting the file. Two rules
//! mirror the trust model in `config_resolve.rs`:
//!
//! - `[env.<name>]` tables are authored in the **global** config only (a repo
//!   `.thegn.toml` may *select* an env with a top-level `env = "…"` but never
//!   *define* one — see [`select_env_in_repo`]).
//! - Tokens are never written here: [`EnvSpec::api_key_env`] holds a *SecretRef*
//!   (`keyring:` / `file:` / `env:`), produced by the host's secret backend.

use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result};
use toml_edit::{DocumentMut, Item, Table, value};

fn shared_hard_link(metadata: &std::fs::Metadata) -> bool {
    link_count(metadata) > 1
}

#[cfg(unix)]
fn link_count(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink()
}

#[cfg(not(unix))]
fn link_count(_metadata: &std::fs::Metadata) -> u64 {
    // std does not expose a stable Windows link count. Reparse/link handling is
    // deferred until a platform-specific metadata seam is available.
    1
}

fn reject_shared_hard_link(metadata: &std::fs::Metadata) -> Result<()> {
    anyhow::ensure!(
        !shared_hard_link(metadata),
        "config file has {} hard links; refusing to replace it — edit it directly or remove the extra link",
        link_count(metadata)
    );
    Ok(())
}

/// A typed environment to author into the global config. Optional fields are
/// only written when `Some`, so `edit` upserts without dropping untouched keys.
#[derive(Debug, Clone, Default)]
pub struct EnvSpec {
    pub name: String,
    /// `"local"` | `"ssh"` | `"provider"`.
    pub placement: String,
    /// e.g. `"in_env"` — where files live (optional).
    pub data: Option<String>,
    // provider placement
    pub provider: Option<String>,
    pub api_key_env: Option<String>,
    pub region: Option<String>,
    pub size: Option<String>,
    /// Vercel team id (`team_…`); not a secret.
    pub team_id: Option<String>,
    /// Vercel project id (`prj_…`); not a secret.
    pub project_id: Option<String>,
    pub template: Option<String>,
    pub max_instances: Option<i64>,
    pub max_lifetime_secs: Option<i64>,
    pub auto_provision: Option<bool>,
    /// Vercel sandbox network egress: `deny` | `registries` | `allow-all`.
    pub egress: Option<String>,
    // ssh placement
    pub ssh_host: Option<String>,
    pub ssh_port: Option<u16>,
    pub ssh_jump_host: Option<String>,
    pub ssh_transport: Option<String>,
    // local placement
    pub sandbox_backend: Option<String>,
}

fn read_doc(path: &Path) -> Result<(DocumentMut, Option<Vec<u8>>)> {
    // Only a genuinely-absent file is an empty document. Any OTHER read error
    // (EACCES, EIO, a symlink loop, a file that exists but can't be read) must
    // NOT be swallowed as "empty": the caller mutates and writes the doc back, so
    // treating an unreadable-but-present config as empty would clobber the user's
    // entire config.toml with just the one key being set.
    let bytes = match crate::fsperm::open_regular_file_nofollow(path) {
        Ok(mut file) => {
            let metadata = file.metadata().context("inspect config file")?;
            anyhow::ensure!(
                crate::fsperm::owned_by_current_user(&metadata),
                "config file is not owned by the current user"
            );
            reject_shared_hard_link(&metadata)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .with_context(|| format!("read {}", path.display()))?;
            Some(bytes)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(config_path_error(path, error)),
    };
    let text = bytes
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .context("config is not UTF-8")?
        .unwrap_or("");
    text.parse::<DocumentMut>()
        .with_context(|| format!("parse {}", path.display()))
        .map(|doc| (doc, bytes))
}

fn write_doc(path: &Path, doc: &DocumentMut, expected: Option<&[u8]>) -> Result<()> {
    write_document_fenced(path, doc, expected)
}

/// Publish an edited config document only if its source generation is unchanged.
/// `expected` is `None` only when the destination was absent at read time. Writers
/// using this funnel are serialized by a sidecar lock. A writer that edits the
/// file directly can still race the final generation check and replacement.
/// If replacement succeeds but syncing the containing directory fails, this
/// returns success with a warning: the new bytes are visible, but may not
/// survive a crash.
pub fn write_document_fenced(
    path: &Path,
    doc: &DocumentMut,
    expected: Option<&[u8]>,
) -> Result<()> {
    write_document_fenced_checked(path, doc, expected, |_, _| Ok(()))
}

#[cfg(test)]
thread_local! {
    static WRITE_SERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn serialize_write_doc(doc: &DocumentMut) -> String {
    #[cfg(test)]
    WRITE_SERIALIZATIONS.with(|calls| calls.set(calls.get() + 1));
    doc.to_string()
}

fn write_document_fenced_checked(
    path: &Path,
    doc: &DocumentMut,
    expected: Option<&[u8]>,
    check: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<()> {
    let prior = expected
        .map(std::str::from_utf8)
        .transpose()
        .context("config is not UTF-8")?
        .unwrap_or("");
    let next = serialize_write_doc(doc);
    crate::config_duration::introduced(
        &crate::config_duration::errors_for_str(prior),
        crate::config_duration::errors_for_str(&next),
    )
    .map_err(anyhow::Error::msg)?;
    crate::custom_cmd::validate_write(prior, &next).map_err(anyhow::Error::msg)?;
    write_doc_fenced(path, prior, &next, expected, check)
}

fn config_lock_path(path: &Path) -> Result<std::path::PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path.file_name().context("config path has no file name")?;
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(name);
    lock_name.push(".lock");
    Ok(parent.join(lock_name))
}

fn lock_config_writer(path: &Path) -> Result<std::fs::File> {
    let lock_path = config_lock_path(path)?;
    let lock_file = match crate::fsperm::create_owner_only_exclusive(&lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let file = crate::fsperm::open_regular_file_nofollow(&lock_path)
                .with_context(|| format!("open config writer lock {}", lock_path.display()))?;
            let metadata = file.metadata().context("inspect config writer lock")?;
            anyhow::ensure!(
                crate::fsperm::owned_by_current_user(&metadata),
                "config writer lock is not owned by the current user"
            );
            file
        }
        Err(error) => return Err(error).context("create private config writer lock"),
    };
    match lock_file.try_lock() {
        Ok(()) => Ok(lock_file),
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("config is being written by another thegn writer; retry")
        }
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).context("lock config writer sidecar")
        }
    }
}

/// Create an exact-byte config seed under the same writer lock as edits.
/// Existing destinations are left untouched; only a missing parent is created
/// private, matching the fenced writer's parent policy.
pub fn seed_if_absent(path: &Path, bytes: &[u8]) -> Result<bool> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match std::fs::symlink_metadata(parent) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::fsperm::ensure_private_dir(parent)
                .with_context(|| format!("create private config directory {}", parent.display()))?;
        }
        Err(error) => return Err(error).with_context(|| format!("inspect {}", parent.display())),
    }

    let _writer_lock = lock_config_writer(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => return Ok(false),
        Ok(_) => anyhow::bail!("config path exists but is not a regular file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
    }
    crate::fsperm::write_owner_only_new(path, bytes)
        .with_context(|| format!("create private config seed {}", path.display()))?;
    if let Err(error) = crate::fsperm::sync_parent_dir(parent) {
        crate::msg::warn(&format!(
            "config seed was written, but its directory could not be synced; the change may not survive a crash: {error} ({})",
            parent.display()
        ));
    }
    Ok(true)
}

fn read_config_generation(path: &Path) -> Result<Option<Vec<u8>>> {
    match crate::fsperm::open_regular_file_nofollow(path) {
        Ok(mut file) => {
            let metadata = file.metadata().context("inspect config destination")?;
            anyhow::ensure!(
                crate::fsperm::owned_by_current_user(&metadata),
                "config destination is not owned by the current user"
            );
            reject_shared_hard_link(&metadata)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .context("read config generation")?;
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(config_path_error(path, error)),
    }
}

/// Verify the writer lock and that the config generation still matches
/// `expected`, without replacing the file. Used by no-op removals so credential
/// cleanup cannot race a writer that is publishing a reference to the entry.
fn check_config_generation(path: &Path, expected: Option<&[u8]>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match std::fs::symlink_metadata(parent) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // No parent means no config and no writer can hold a lock there.
            anyhow::ensure!(
                expected.is_none(),
                "config changed during edit; retry the operation"
            );
            return Ok(());
        }
        Err(error) => return Err(error).with_context(|| format!("inspect {}", parent.display())),
    }
    let _writer_lock = lock_config_writer(path)?;
    let current = read_config_generation(path)?;
    anyhow::ensure!(
        current.as_deref() == expected,
        "config changed during edit; retry the operation"
    );
    Ok(())
}

fn write_doc_fenced(
    path: &Path,
    prior: &str,
    next: &str,
    expected: Option<&[u8]>,
    check: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match std::fs::symlink_metadata(parent) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::fsperm::ensure_private_dir(parent)
                .with_context(|| format!("create private config directory {}", parent.display()))?;
        }
        Err(error) => return Err(error).with_context(|| format!("inspect {}", parent.display())),
    }
    let _writer_lock = lock_config_writer(path)?;
    let current = read_config_generation(path)?;
    anyhow::ensure!(
        current.as_deref() == expected,
        "config changed during edit; retry the operation"
    );

    check(prior, next)?;

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = parent.join(format!(
        ".config-write-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut file = crate::fsperm::create_owner_only_exclusive(&tmp)
        .context("create private config temporary")?;
    let mut pending = ConfigTemp(Some(tmp.clone()));
    file.write_all(next.as_bytes())
        .context("write config temporary")?;
    file.sync_all().context("sync config temporary")?;
    drop(file);
    // Recheck directly before replacement; a conflict preserves the old file.
    let (current, existing_metadata) = match crate::fsperm::open_regular_file_nofollow(path) {
        Ok(mut file) => {
            let metadata = file
                .metadata()
                .context("inspect config during generation check")?;
            anyhow::ensure!(
                crate::fsperm::owned_by_current_user(&metadata),
                "config destination is not owned by the current user"
            );
            reject_shared_hard_link(&metadata)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .context("recheck config generation")?;
            (Some(bytes), Some(metadata))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(error) => return Err(config_path_error(path, error)),
    };
    anyhow::ensure!(
        current.as_deref() == expected,
        "config changed during edit; retry the operation"
    );
    if let Some(metadata) = existing_metadata {
        crate::fsperm::preserve_owner_only_permissions(&metadata, &tmp)
            .context("preserve owner-only config permissions")?;
    }
    crate::fsperm::rename_replace(&tmp, path).context("replace config")?;
    pending.0 = None;
    if let Err(error) = crate::fsperm::sync_parent_dir(parent) {
        crate::msg::warn(&format!(
            "config was written, but its directory could not be synced; the change may not survive a crash: {error} ({})",
            parent.display()
        ));
    }
    Ok(())
}

fn config_path_error(path: &Path, error: std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::InvalidInput {
        anyhow::anyhow!(
            "config path {} is a symlink or not a regular file; refusing to replace it - edit the link target directly",
            path.display()
        )
    } else {
        anyhow::Error::from(error).context(format!("access config {}", path.display()))
    }
}

struct ConfigTemp(Option<std::path::PathBuf>);
impl Drop for ConfigTemp {
    fn drop(&mut self) {
        if let Some(path) = &self.0
            && let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(error = %error, "could not remove config temporary");
        }
    }
}

/// Get-or-create a child table named `key` under `parent`. Existing inline
/// tables stay inline and are edited in place; other non-table values are
/// replaced with a standard table.
fn subtable<'a>(
    parent: &'a mut dyn toml_edit::TableLike,
    key: &str,
) -> &'a mut dyn toml_edit::TableLike {
    let entry = parent
        .entry(key)
        .or_insert_with(|| Item::Table(Table::new()));
    if !entry.is_table_like() {
        *entry = Item::Table(Table::new());
    }
    entry
        .as_table_like_mut()
        .expect("just ensured table-like item")
}

/// Create or update `[env.<name>]` (+ its `.provider`/`.ssh`/`.sandbox` subtable)
/// in the global config at `config_path`, preserving all other content + comments.
pub fn upsert_env(config_path: &Path, spec: &EnvSpec) -> Result<()> {
    anyhow::ensure!(!spec.name.trim().is_empty(), "env name is empty");
    let (mut doc, expected) = read_doc(config_path)?;
    let root = doc.as_table_mut();
    subtable(root, "env");
    if let Some(env) = root.get_mut("env").and_then(Item::as_table_mut) {
        env.set_implicit(true);
    }
    let env = subtable(root, "env");
    let et = subtable(env, &spec.name);
    et.insert("placement", value(&spec.placement));
    if let Some(d) = &spec.data {
        et.insert("data", value(d));
    }
    match spec.placement.as_str() {
        "provider" => {
            let p = subtable(et, "provider");
            put_str(p, "provider", spec.provider.as_ref());
            put_str(p, "api_key_env", spec.api_key_env.as_ref());
            put_str(p, "region", spec.region.as_ref());
            put_str(p, "size", spec.size.as_ref());
            put_str(p, "team_id", spec.team_id.as_ref());
            put_str(p, "project_id", spec.project_id.as_ref());
            put_str(p, "template", spec.template.as_ref());
            if let Some(n) = spec.max_instances {
                p.insert("max_instances", value(n));
            }
            if let Some(n) = spec.max_lifetime_secs {
                p.insert("max_lifetime_secs", value(n));
            }
            if let Some(b) = spec.auto_provision {
                p.insert("auto_provision", value(b));
            }
            put_str(p, "egress", spec.egress.as_ref());
        }
        "ssh" => {
            let s = subtable(et, "ssh");
            put_str(s, "host", spec.ssh_host.as_ref());
            if let Some(port) = spec.ssh_port {
                s.insert("port", value(i64::from(port)));
            }
            put_str(s, "jump_host", spec.ssh_jump_host.as_ref());
            put_str(s, "transport", spec.ssh_transport.as_ref());
        }
        "local" => {
            if spec.sandbox_backend.is_some() {
                let sb = subtable(et, "sandbox");
                put_str(sb, "backend", spec.sandbox_backend.as_ref());
            }
        }
        other => anyhow::bail!("unknown placement {other:?} (expected local|ssh|provider)"),
    }
    write_doc(config_path, &doc, expected.as_deref())
}

fn put_str(tbl: &mut dyn toml_edit::TableLike, key: &str, v: Option<&String>) {
    if let Some(s) = v.filter(|s| !s.trim().is_empty()) {
        tbl.insert(key, value(s.as_str()));
    }
}

/// Return whether `[env.<name>]` exists in this config file. An absent file
/// has no envs; an unreadable or invalid one is an error.
pub fn env_in_file(config_path: &Path, name: &str) -> Result<bool> {
    let (doc, _) = read_doc(config_path)?;
    Ok(doc
        .get("env")
        .and_then(Item::as_table_like)
        .is_some_and(|env| env.contains_key(name.trim())))
}

/// Remove `[env.<name>]` from the global config. Ok if it wasn't there.
pub fn remove_env(config_path: &Path, name: &str) -> Result<()> {
    let (mut doc, expected) = read_doc(config_path)?;
    if !remove_key_at(doc.as_table_mut(), &["env", name]) {
        return check_config_generation(config_path, expected.as_deref());
    }
    write_doc(config_path, &doc, expected.as_deref())
}

/// Remove `[env.<name>]` from the global config and return the
/// `provider.api_key_env` reference recorded in the removed table, if any.
/// Errors when no global `[env.<name>]` table exists, so an env that lives only
/// in a profile overlay (or was concurrently removed) is not mistaken for a
/// removed global table whose credential can be forgotten.
pub fn remove_env_with_token_ref(config_path: &Path, name: &str) -> Result<Option<String>> {
    let (mut doc, expected) = read_doc(config_path)?;
    let token_ref = doc
        .get("env")
        .and_then(Item::as_table_like)
        .and_then(|env| env.get(name))
        .and_then(Item::as_table_like)
        .and_then(|table| table.get("provider"))
        .and_then(Item::as_table_like)
        .and_then(|provider| provider.get("api_key_env"))
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|reference| !reference.is_empty())
        .map(str::to_owned);
    if !remove_key_at(doc.as_table_mut(), &["env", name]) {
        anyhow::bail!("no [env.{name}] table in the global config");
    }
    write_doc(config_path, &doc, expected.as_deref())?;
    Ok(token_ref)
}

/// Infer the TOML scalar type of a raw CLI string so `config set foo.enabled
/// true` writes a real bool (not the string `"true"`). Booleans and plain
/// integers/floats are typed; everything else stays a quoted string. This
/// matters because most config fields are typed (`bool`/`u64`/…): writing a
/// quoted string into one makes `toml::from_str::<Config>` hard-error, and
/// `load_layered` then discards the *entire* file and reverts to defaults — so a
/// single mistyped `config set` used to silently wipe the user's whole config.
fn typed_value(val: &str) -> Item {
    match val.trim() {
        "true" => return value(true),
        "false" => return value(false),
        t => {
            // An array or inline table: parse it as TOML so array-typed keys
            // (`regenerate_paths`, `repo_roots`, …) are settable at all. Without
            // this every value was written as a string, so the write was
            // correctly rejected by the post-write validation and there was NO
            // CLI path to set a sequence — it required hand-editing the file.
            // Only attempted for bracket/brace-shaped input, so a plain string
            // that happens to contain a bracket is unaffected.
            let bracketed = (t.starts_with('[') && t.ends_with(']'))
                || (t.starts_with('{') && t.ends_with('}'));
            if bracketed && let Ok(v) = t.parse::<toml_edit::Value>() {
                return Item::Value(v);
            }
            if let Ok(n) = t.parse::<i64>() {
                return value(n);
            }
            // Require a decimal point / exponent before treating as float, so a
            // long integer id isn't reinterpreted (and lossily rounded) as f64.
            if (t.contains('.') || t.contains('e') || t.contains('E'))
                && let Ok(f) = t.parse::<f64>()
                && f.is_finite()
            {
                return value(f);
            }
        }
    }
    value(val)
}

/// Whether a candidate value for `dotted` deserializes as part of a minimal
/// Config document, independently of unrelated errors in the user's file.
fn key_value_parses_as_config(dotted: &str, candidate: Item) -> bool {
    let parts: Vec<&str> = dotted.split('.').filter(|s| !s.is_empty()).collect();
    let Some((&leaf, parents)) = parts.split_last() else {
        return false;
    };
    let mut doc = DocumentMut::new();
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for segment in parents {
        table = subtable(table, segment);
    }
    table.insert(leaf, candidate);
    let text = doc.to_string();
    crate::config_compat::normalize(&text)
        .is_ok_and(|n| toml::from_str::<crate::config::Config>(&n.body).is_ok())
}

/// Set one dotted key (`a.b.c = value`), creating intermediate tables. The
/// value's type is inferred (see `typed_value`): `true`/`false` and bare
/// integers/floats are written with their native TOML type, everything else as a
/// string. An inferred scalar that the config schema rejects where the literal
/// string fits (a string-typed key) is written as the string. The general
/// `config set` counterpart to `config get`.
pub fn set_key(config_path: &Path, dotted: &str, val: &str) -> Result<()> {
    set_key_checked(config_path, dotted, val, |_, _| Ok(()))
}

/// Set one dotted key to a string, even when its contents look like a TOML
/// boolean, integer, or float.
pub fn set_key_string(config_path: &Path, dotted: &str, val: &str) -> Result<()> {
    set_key_item_checked(config_path, dotted, val, value(val), |_, _| Ok(()))
}

/// Remove one dotted key or whole table (`lead`, `daemon.enabled`). Ok and
/// untouched when absent, so it is safe to repeat. The counterpart of
/// [`set_key`] for reversible in-app setup.
pub fn remove_key(config_path: &Path, dotted: &str) -> Result<()> {
    let dotted = crate::config_compat::canonical_key(dotted);
    let parts: Vec<&str> = dotted.split('.').filter(|s| !s.is_empty()).collect();
    anyhow::ensure!(!parts.is_empty(), "empty key");
    let (mut doc, expected) = read_doc(config_path)?;
    // Table-like traversal reaches inline keys and prunes empty dotted/inline
    // parents, avoiding invalid `{, }` output after removing the last key.
    if !remove_key_at(doc.as_table_mut(), &parts) {
        return Ok(());
    }
    write_doc(config_path, &doc, expected.as_deref())
}

fn remove_key_at(tbl: &mut dyn toml_edit::TableLike, parts: &[&str]) -> bool {
    let Some((key, rest)) = parts.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return tbl.remove(key).is_some();
    }
    let Some(child) = tbl.get_mut(key).and_then(Item::as_table_like_mut) else {
        return false;
    };
    if !remove_key_at(child, rest) {
        return false;
    }
    let prune = match tbl.get(key) {
        Some(Item::Table(child)) => child.is_dotted() && child.is_empty(),
        Some(Item::Value(value)) => value
            .as_inline_table()
            .is_some_and(|child| child.is_empty()),
        _ => false,
    };
    if prune {
        tbl.remove(key);
    }
    true
}

/// Replace dictation configuration in a single fenced atomic write, preserving
/// unrelated tables/comments. Setup only calls this after acquisition succeeds.
pub fn set_voice(config_path: &Path, voice: &crate::config::VoiceConfig) -> Result<()> {
    let (mut doc, expected) = read_doc(config_path)?;
    let voice_doc: toml_edit::DocumentMut = toml::to_string(voice)?.parse()?;
    let mut table = voice_doc.as_table().clone();
    if let Some(prior) = doc.get("voice").and_then(Item::as_table) {
        *table.decor_mut() = prior.decor().clone();
        table.set_position(prior.position());
        for (mut key, item) in table.iter_mut() {
            if let Some(old) = prior.key(&key) {
                *key.leaf_decor_mut() = old.leaf_decor().clone();
                *key.dotted_decor_mut() = old.dotted_decor().clone();
            }
            if let Some(old) = prior.get(&key).and_then(Item::as_value)
                && let Some(new) = item.as_value_mut()
            {
                *new.decor_mut() = old.decor().clone();
            }
        }
    }
    doc["voice"] = Item::Table(table);
    write_document_fenced_checked(config_path, &doc, expected.as_deref(), |_, _| Ok(()))
}

/// Set one dotted key and run `check` against the exact prior and proposed
/// config contents while the writer lock is held, before anything is published.
pub fn set_key_checked(
    config_path: &Path,
    dotted: &str,
    val: &str,
    check: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<()> {
    set_key_item_checked(config_path, dotted, val, typed_value(val), check)
}

fn set_key_item_checked(
    config_path: &Path,
    dotted: &str,
    val: &str,
    new_value: Item,
    check: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<()> {
    let dotted = crate::config_compat::canonical_key(dotted);
    let parts: Vec<&str> = dotted.split('.').filter(|s| !s.is_empty()).collect();
    anyhow::ensure!(!parts.is_empty(), "empty key");
    if dotted == "worktrees_dir" {
        crate::config_validate::validate_path_setting(&dotted, val).map_err(anyhow::Error::msg)?;
    }
    if dotted == "repo_roots"
        && let Some(items) = new_value.as_array()
    {
        for item in items.iter().filter_map(toml_edit::Value::as_str) {
            crate::config_validate::validate_path_setting(&dotted, item)
                .map_err(anyhow::Error::msg)?;
        }
    }
    if parts.len() == 4 && parts[0] == "host" && parts[2..] == ["ssh", "host"] {
        let key = format!("host.{}.ssh.host", parts[1]);
        crate::config_validate::validate_ssh_host_setting(&key, val).map_err(anyhow::Error::msg)?;
    }
    let (mut doc, expected) = read_doc(config_path)?;
    let mut tbl: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for seg in &parts[..parts.len() - 1] {
        tbl = subtable(tbl, seg);
    }
    let leaf = parts[parts.len() - 1];
    // Infer the scalar normally, then check it against this field in isolation.
    // This keeps numeric fields such as `window_margin` numeric when given `04`,
    // preserves digit strings such as ZIP codes, and is not affected by an
    // unrelated invalid value elsewhere in the user's config.
    let scalar_non_string = new_value
        .as_value()
        .is_some_and(|v| v.is_integer() || v.is_float() || v.is_bool());
    let chosen_value = if scalar_non_string
        && !key_value_parses_as_config(&dotted, new_value.clone())
        && key_value_parses_as_config(&dotted, value(val))
    {
        value(val)
    } else {
        new_value
    };
    tbl.insert(leaf, chosen_value);
    write_document_fenced_checked(config_path, &doc, expected.as_deref(), check)
}

/// Set one dotted key to a string **array** (`repo_roots = ["a", "b"]`),
/// creating intermediate tables. The array-valued sibling of [`set_key`].
pub fn set_string_array(config_path: &Path, dotted: &str, items: &[String]) -> Result<()> {
    let dotted = crate::config_compat::canonical_key(dotted);
    let parts: Vec<&str> = dotted.split('.').filter(|s| !s.is_empty()).collect();
    anyhow::ensure!(!parts.is_empty(), "empty key");
    if dotted == "repo_roots" {
        for item in items {
            crate::config_validate::validate_path_setting(&dotted, item)
                .map_err(anyhow::Error::msg)?;
        }
    }
    let (mut doc, expected) = read_doc(config_path)?;
    let mut tbl: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for seg in &parts[..parts.len() - 1] {
        tbl = subtable(tbl, seg);
    }
    let mut arr = toml_edit::Array::new();
    for it in items {
        arr.push(it.as_str());
    }
    tbl.insert(parts[parts.len() - 1], value(arr));
    write_doc(config_path, &doc, expected.as_deref())
}

/// Create or update a `[host.<name>]` ssh host (+ its `.ssh` subtable) in the
/// global config, preserving comments. `ssh` is the `[user@]host[:port]` form
/// the env/terminal wizards use; an explicit port is stored separately, and
/// untouched sibling keys are kept on re-upsert.
pub fn upsert_host(config_path: &Path, name: &str, ssh: &str) -> Result<()> {
    anyhow::ensure!(!name.trim().is_empty(), "host name is empty");
    anyhow::ensure!(!ssh.trim().is_empty(), "ssh target is empty");
    let key = format!("host.{}.ssh.host", name.trim());
    let (host, port) = parse_ssh_target(ssh).map_err(|()| {
        anyhow::anyhow!("{key} must be a host or user@host, optionally followed by :port")
    })?;
    crate::config_validate::validate_ssh_host_setting(&key, host).map_err(anyhow::Error::msg)?;
    let (mut doc, expected) = read_doc(config_path)?;
    let root = doc.as_table_mut();
    subtable(root, "host");
    if let Some(hosts) = root.get_mut("host").and_then(Item::as_table_mut) {
        hosts.set_implicit(true);
    }
    let hosts = subtable(root, "host");
    let ht = subtable(hosts, name.trim());
    ht.insert("reach", value("ssh"));
    let st = subtable(ht, "ssh");
    st.insert("host", value(host));
    if let Some(port) = port {
        st.insert("port", value(i64::from(port)));
    }
    write_doc(config_path, &doc, expected.as_deref())
}

/// Split the legacy writer's optional `:port` suffix before validating the
/// stored host field. SSH host names themselves remain `[user@]host` only.
fn parse_ssh_target(value: &str) -> std::result::Result<(&str, Option<u16>), ()> {
    let value = value.trim();
    let Some((host, candidate)) = value.rsplit_once(':') else {
        return Ok((value, None));
    };
    if candidate.is_empty() || !candidate.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok((value, None));
    }
    let port = candidate.parse::<u16>().map_err(|_| ())?;
    if port == 0 || host.is_empty() {
        return Err(());
    }
    Ok((host, Some(port)))
}

/// Insert `key = "<v>"` only when `v` is non-blank (trimmed).
fn put_str_ref(tbl: &mut Table, key: &str, v: &str) {
    if !v.trim().is_empty() {
        tbl.insert(key, value(v.trim()));
    }
}

/// Upsert one entry into an array-of-tables at the dotted `array` path (e.g.
/// `"forges"` → `[[forges]]`, or `"issues.issue_accounts"` →
/// `[[issues.issue_accounts]]`), keyed by its `name` field — updates the
/// matching entry in place or appends a new one, preserving comments and
/// sibling entries. `fill` sets the entry's fields (`name` is written for you).
fn upsert_named_array_entry(
    config_path: &Path,
    array: &str,
    name: &str,
    fill: impl FnOnce(&mut Table),
) -> Result<()> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "{array} entry name is empty");
    let parts: Vec<&str> = array.split('.').filter(|s| !s.is_empty()).collect();
    anyhow::ensure!(!parts.is_empty(), "empty array path");
    let (mut doc, expected) = read_doc(config_path)?;
    let mut parent: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for seg in &parts[..parts.len() - 1] {
        if let Some(table) = parent.get_mut(seg).and_then(Item::as_table_mut) {
            table.set_implicit(true);
        }
        parent = subtable(parent, seg);
    }
    let entry = parent
        .entry(parts[parts.len() - 1])
        .or_insert_with(|| Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
    if !entry.is_array_of_tables() {
        anyhow::ensure!(
            entry.as_array().is_none(),
            "{array} is an inline array and cannot be edited by this writer; convert it to [[{array}]] first"
        );
        *entry = Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let aot = entry.as_array_of_tables_mut().expect("just ensured aot");
    let idx = aot
        .iter()
        .position(|t| t.get("name").and_then(|v| v.as_str()) == Some(name));
    let tbl = match idx {
        Some(i) => aot.get_mut(i).expect("index in range"),
        None => {
            aot.push(Table::new());
            aot.iter_mut().last().expect("just pushed")
        }
    };
    tbl.insert("name", value(name));
    fill(tbl);
    write_doc(config_path, &doc, expected.as_deref())
}

/// Remove the entry named `name` from the array-of-tables at the dotted `array`
/// path. Ok if absent.
pub fn remove_array_entry(config_path: &Path, array: &str, name: &str) -> Result<()> {
    let parts: Vec<&str> = array.split('.').filter(|s| !s.is_empty()).collect();
    anyhow::ensure!(!parts.is_empty(), "empty array path");
    let (mut doc, expected) = read_doc(config_path)?;
    let mut node: &mut Table = doc.as_table_mut();
    for seg in &parts[..parts.len() - 1] {
        match node.get_mut(seg).and_then(Item::as_table_mut) {
            Some(t) => node = t,
            None => return Ok(()), // path absent → nothing to remove
        }
    }
    let Some(aot) = node
        .get_mut(parts[parts.len() - 1])
        .and_then(Item::as_array_of_tables_mut)
    else {
        return Ok(());
    };
    let Some(i) = aot
        .iter()
        .position(|t| t.get("name").and_then(|v| v.as_str()) == Some(name.trim()))
    else {
        return Ok(());
    };
    aot.remove(i);
    write_doc(config_path, &doc, expected.as_deref())
}

/// Create or update a `[[issue_accounts]]` entry (keyed by `name`), preserving
/// comments + sibling entries. `token_ref` must be a SecretRef / `env:` ref
/// (never a raw token — see the module trust model); empty fields are omitted.
#[allow(clippy::too_many_arguments)] // one call site; a struct would cost more than it saves
pub fn upsert_issue_account(
    config_path: &Path,
    name: &str,
    provider: &str,
    token_ref: &str,
    team_id: &str,
    workspace_slug: &str,
    base_url: &str,
    email: &str,
    project_key: &str,
) -> Result<()> {
    upsert_named_array_entry(config_path, "issues.issue_accounts", name, |t| {
        // A provider change must not inherit the old provider's fields.
        if t.get("provider").and_then(|v| v.as_str()) != Some(provider) {
            for k in [
                "token",
                "team_id",
                "workspace_slug",
                "base_url",
                "email",
                "project_key",
            ] {
                t.remove(k);
            }
        }
        t.insert("provider", value(provider));
        put_str_ref(t, "token", token_ref);
        put_str_ref(t, "team_id", team_id);
        put_str_ref(t, "workspace_slug", workspace_slug);
        put_str_ref(t, "base_url", base_url);
        put_str_ref(t, "email", email);
        put_str_ref(t, "project_key", project_key);
    })
}

/// Upsert the `token` of a `[[issue_accounts]]` entry (keyed by `name`),
/// preserving every other field + comments. Migration uses the fenced writer
/// below so it cannot create an account or overwrite a concurrent edit.
pub fn set_issue_account_token(config_path: &Path, name: &str, token_ref: &str) -> Result<()> {
    upsert_named_array_entry(config_path, "issues.issue_accounts", name, |t| {
        put_str_ref(t, "token", token_ref);
    })
}

/// Read an issue account's token and the exact config generation it came from.
/// The generation is passed back to the fenced migration writer after the
/// secret has been stored, so a concurrent edit cannot be overwritten.
pub fn issue_account_token_snapshot(
    config_path: &Path,
    name: &str,
) -> Result<(Option<String>, Vec<u8>)> {
    let (doc, expected) = read_doc(config_path)?;
    Ok((
        named_entry_token(&doc, "issues", "issue_accounts", name),
        expected.unwrap_or_default(),
    ))
}

/// Rewrite an existing issue account token only if the config still has the
/// exact generation checked before storing the replacement secret.
pub fn set_issue_account_token_fenced(
    config_path: &Path,
    name: &str,
    expected_token: &str,
    expected_config: &[u8],
    token_ref: &str,
) -> Result<()> {
    let (mut doc, current) = read_doc(config_path)?;
    anyhow::ensure!(
        current.as_deref().unwrap_or_default() == expected_config,
        "config changed while migrating issue account token; retry the migration"
    );
    let account = doc
        .get_mut("issues")
        .and_then(Item::as_table_mut)
        .and_then(|issues| issues.get_mut("issue_accounts"))
        .and_then(Item::as_array_of_tables_mut)
        .and_then(|accounts| {
            accounts
                .iter_mut()
                .find(|account| account.get("name").and_then(|v| v.as_str()) == Some(name.trim()))
        });
    let Some(account) = account else {
        anyhow::bail!("issue account {name:?} is no longer defined in the config")
    };
    anyhow::ensure!(
        account.get("token").and_then(Item::as_str) == Some(expected_token),
        "issue account token changed while migrating; retry the migration"
    );
    put_str_ref(account, "token", token_ref);
    write_doc(config_path, &doc, current.as_deref())
}

/// The `name`d entry of the `[[<section>.<key>]]` array of tables in `doc`.
/// Inline arrays and absent entries yield `None`.
fn named_entry<'a>(
    doc: &'a DocumentMut,
    section: &str,
    key: &str,
    name: &str,
) -> Option<&'a Table> {
    doc.get(section)
        .and_then(Item::as_table)
        .and_then(|t| t.get(key))
        .and_then(Item::as_array_of_tables)
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(name.trim()))
        })
}

fn named_entry_token(doc: &DocumentMut, section: &str, key: &str, name: &str) -> Option<String> {
    named_entry(doc, section, key, name)
        .and_then(|entry| entry.get("token"))
        .and_then(Item::as_str)
        .map(str::to_owned)
}

/// Return whether `name` is an existing `[[calendar.accounts]]` entry in this
/// config file. Inline arrays and absent entries are not considered writable.
pub fn calendar_account_in_file(config_path: &Path, name: &str) -> Result<bool> {
    let (doc, _) = read_doc(config_path)?;
    Ok(named_entry(&doc, "calendar", "accounts", name).is_some())
}

/// Return the token string for `name`'s `[[calendar.accounts]]` entry in this
/// config file. Inline arrays, absent entries, and non-string tokens return
/// `None`.
pub fn calendar_account_token_in_file(config_path: &Path, name: &str) -> Result<Option<String>> {
    let (doc, _) = read_doc(config_path)?;
    Ok(named_entry_token(&doc, "calendar", "accounts", name))
}

/// Return whether `name` is an existing `[[issues.issue_accounts]]` entry in
/// this config file (so a token rewrite updates it rather than appending a
/// stub). Inline arrays and absent entries are not considered writable.
pub fn issue_account_in_file(config_path: &Path, name: &str) -> Result<bool> {
    let (doc, _) = read_doc(config_path)?;
    Ok(named_entry(&doc, "issues", "issue_accounts", name).is_some())
}

/// Return the token string for `name`'s `[[issues.issue_accounts]]` entry in
/// this config file. Inline arrays, absent entries, and non-string tokens
/// return `None`.
pub fn issue_account_token_in_file(config_path: &Path, name: &str) -> Result<Option<String>> {
    let (doc, _) = read_doc(config_path)?;
    Ok(named_entry_token(&doc, "issues", "issue_accounts", name))
}

/// Whether the account definition in this file supplies the effective
/// account's identity and scope. This prevents a profile overlay with the same
/// name and token but a different team or workspace from authorizing a rewrite.
pub fn issue_account_matches_in_file(
    config_path: &Path,
    expected: &crate::config::IssueAccount,
) -> Result<bool> {
    let (doc, _) = read_doc(config_path)?;
    let Some(entry) = named_entry(&doc, "issues", "issue_accounts", &expected.name) else {
        return Ok(false);
    };
    let str_matches = |field: &str, value: &str| {
        entry.get(field).and_then(Item::as_str).unwrap_or_default() == value
    };
    let provider = entry
        .get("provider")
        .and_then(Item::as_str)
        .unwrap_or("none");
    let enabled = entry.get("enabled").and_then(Item::as_bool).unwrap_or(true);
    let flags: Vec<String> = entry
        .get("extra_flags")
        .and_then(Item::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(provider == expected.provider.as_str()
        && enabled == expected.enabled
        && str_matches("token", &expected.token)
        && str_matches("team_id", &expected.team_id)
        && str_matches("workspace_slug", &expected.workspace_slug)
        && str_matches("base_url", &expected.base_url)
        && str_matches("email", &expected.email)
        && str_matches("project_key", &expected.project_key)
        && str_matches("workspace_id", &expected.workspace_id)
        && str_matches("project_id", &expected.project_id)
        && str_matches("forge", &expected.forge)
        && flags == expected.extra_flags)
}

/// Rewrite only the token of an existing `[[calendar.accounts]]` entry.
/// Unlike the issue-account upsert, this never creates a partial account when
/// the account is defined in another config layer.
pub fn set_calendar_account_token(config_path: &Path, name: &str, token_ref: &str) -> Result<()> {
    let (mut doc, expected) = read_doc(config_path)?;
    let account = doc
        .get_mut("calendar")
        .and_then(Item::as_table_mut)
        .and_then(|calendar| calendar.get_mut("accounts"))
        .and_then(Item::as_array_of_tables_mut)
        .and_then(|accounts| {
            accounts
                .iter_mut()
                .find(|account| account.get("name").and_then(|v| v.as_str()) == Some(name.trim()))
        });
    let Some(account) = account else {
        anyhow::bail!(
            "calendar account {name:?} is not defined in {}; edit the config layer that defines it",
            config_path.display()
        );
    };
    put_str_ref(account, "token", token_ref);
    write_doc(config_path, &doc, expected.as_deref())
}

/// Create or update a `[[forges]]` entry (keyed by `name`). `token_ref` must be
/// a SecretRef / `env:` ref; empty `host`/`token` are omitted.
pub fn upsert_forge(
    config_path: &Path,
    name: &str,
    kind: &str,
    host: &str,
    token_ref: &str,
) -> Result<()> {
    upsert_named_array_entry(config_path, "forges", name, |t| {
        // A kind change must not inherit the old kind's host or token.
        if t.get("kind").and_then(|v| v.as_str()) != Some(kind) {
            t.remove("host");
            t.remove("token");
        }
        t.insert("kind", value(kind));
        put_str_ref(t, "host", host);
        put_str_ref(t, "token", token_ref);
    })
}

/// A plain registry command (`command` is exactly the harness id, as the
/// welcome tour and the built-ins write it) whose harness can resume a
/// session: it resumes on resurrection by default (THE-4141).
fn resumable_builtin(name: &str, command: &str) -> bool {
    command.trim() == name
        && crate::harness::harness(name)
            .is_some_and(|h| h.caps().contains(crate::harness::HarnessCaps::RESUME))
}

/// Make `name` the default coding agent: the first `[[agents]]` entry (see
/// `Config::default_agent_name`). Never drops or rewrites another entry:
///
/// - `[[agents]]` holds `name`: that table (with its comments and every field)
///   moves to the front;
/// - `[[agents]]` exists without it: `{ name, command }` is inserted first;
/// - no `[[agents]]` yet: the array is written as `{ name, command }` followed
///   by `keep` (the effective built-in list, so the fallback shell and the
///   previous default survive — an `[[agents]]` array replaces the built-ins).
///
/// toml_edit renders tables by their document position (a stable sort), so a
/// moved table is re-pinned by handing the original positions out in the new
/// order; otherwise the file would keep the old order on disk.
pub fn promote_agent(
    config_path: &Path,
    name: &str,
    command: &str,
    keep: &[(String, String)],
) -> Result<()> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "agent name is empty");
    anyhow::ensure!(!command.trim().is_empty(), "agent command is empty");
    let (mut doc, expected) = read_doc(config_path)?;
    let entry_of = |n: &str, c: &str| {
        let mut t = Table::new();
        t.insert("name", value(n));
        t.insert("command", value(c));
        if resumable_builtin(n, c) {
            t.insert("resume", value(true));
        }
        t
    };
    let root = doc.as_table_mut();
    match root
        .get_mut("agents")
        .and_then(Item::as_array_of_tables_mut)
    {
        Some(aot) => {
            let idx = aot
                .iter()
                .position(|t| t.get("name").and_then(|v| v.as_str()) == Some(name));
            if idx == Some(0) {
                return Ok(()); // already the default — nothing to write
            }
            let positions: Vec<Option<isize>> = aot.iter().map(Table::position).collect();
            let mut tables: Vec<Table> = aot.iter().cloned().collect();
            let chosen = match idx {
                Some(i) => tables.remove(i),
                None => entry_of(name, command),
            };
            tables.insert(0, chosen);
            aot.clear();
            for (i, mut t) in tables.into_iter().enumerate() {
                // Reorder: slot i keeps position i. Insert: the new head shares
                // the old head's position (stable sort keeps it first) and every
                // old table shifts down one slot.
                let pos = match idx {
                    Some(_) => positions.get(i).copied().flatten(),
                    None => positions.get(i.saturating_sub(1)).copied().flatten(),
                };
                t.set_position(pos);
                aot.push(t);
            }
        }
        None => {
            anyhow::ensure!(
                root.get("agents").is_none(),
                "`agents` in {} is not an array of tables; edit it by hand",
                config_path.display()
            );
            let mut aot = toml_edit::ArrayOfTables::new();
            aot.push(entry_of(name, command));
            for (n, c) in keep {
                if n.trim() != name && !n.trim().is_empty() && !c.trim().is_empty() {
                    aot.push(entry_of(n.trim(), c.trim()));
                }
            }
            root.insert("agents", Item::ArrayOfTables(aot));
        }
    }
    write_doc(config_path, &doc, expected.as_deref())
}

/// In a **repo** `.thegn.toml`, select an env with a top-level `env = "<name>"`
/// (repos select, never define — this refuses to write any `[env.*]` table).
pub fn select_env_in_repo(repo_toml: &Path, name: &str) -> Result<()> {
    let (mut doc, expected) = read_doc(repo_toml)?;
    doc.as_table_mut().insert("env", value(name));
    write_doc(repo_toml, &doc, expected.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_writer_rejects_unsafe_path_and_host_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let payload = "printf '%s%s\n' RP TUIREADY";

        let error = set_key(&path, "worktrees_dir", &format!("/tmp/wt\n{payload}")).unwrap_err();
        assert!(error.to_string().contains("worktrees_dir"));
        let error =
            set_string_array(&path, "repo_roots", &[format!("/tmp/repos\n{payload}")]).unwrap_err();
        assert!(error.to_string().contains("repo_roots"));
        // TOML basic strings cannot hold a raw newline, so spell the payload's newlines as
        // escapes: the array parses, and its decoded item carries the control characters.
        let escaped_payload = payload.replace('\n', "\\n");
        let error = set_key(
            &path,
            "repo_roots",
            &format!("[\"/tmp/repos\\n{escaped_payload}\"]"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("repo_roots"));
        let error =
            upsert_host(&path, "sample", &format!("example.invalid\n{payload}")).unwrap_err();
        assert!(error.to_string().contains("host.sample.ssh.host"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "");
    }

    #[test]
    fn set_key_string_keeps_boolean_integer_and_float_names_as_strings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for name in ["true", "2", "1.5"] {
            set_key_string(&path, "lead.agent", name).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            let parsed: toml::Value = toml::from_str(&text).unwrap();
            assert_eq!(parsed["lead"]["agent"].as_str(), Some(name), "{text}");
        }
    }

    #[test]
    fn remove_key_drops_a_key_or_table_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# note\n[lead]\nagent = \"claude\"\n[daemon]\nenabled = true\nother = 1\n",
        )
        .unwrap();
        remove_key(&path, "lead").unwrap();
        remove_key(&path, "daemon.enabled").unwrap();
        remove_key(&path, "daemon.enabled").unwrap();
        remove_key(&path, "nope.deeper").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("other = 1"), "{text}");
        assert!(
            !text.contains("lead") && !text.contains("enabled"),
            "{text}"
        );
        assert!(text.contains("other = 1"), "{text}");
        assert!(remove_key(&path, "").is_err());
    }

    #[test]
    fn voice_setup_preserves_comments_and_removes_cleared_optional_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# user note\n[voice]\n# record explicitly\nenabled = false # opt-in\nmodel_path = '/old/model'\n[drawer]\nheight = '35%'\n").unwrap();
        set_voice(
            &path,
            &crate::config::VoiceConfig {
                enabled: true,
                kind: crate::config::VoiceKind::Http,
                ..Default::default()
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.starts_with("# user note\n[voice]"), "{text}");
        assert!(text.contains("enabled = true # opt-in"), "{text}");
        assert!(text.contains("# record explicitly\nenabled"), "{text}");
        assert!(!text.contains("model_path"));
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        assert!(cfg.voice.enabled);
        assert_eq!(cfg.voice.kind, crate::config::VoiceKind::Http);
        assert!(text.contains("height = '35%'"));
    }

    #[test]
    fn no_follow_config_errors_explain_symlink_refusal() {
        let error = config_path_error(
            Path::new("config.toml"),
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "is a symlink"),
        );
        assert!(error.to_string().contains("edit the link target directly"));
    }

    #[cfg(unix)]
    #[test]
    fn read_doc_does_not_treat_an_unreadable_file_as_empty() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("unreadable.toml");
        std::fs::write(&p, "[sandbox]\nbackend = \"bwrap\"\n").unwrap();
        // Make the existing file unreadable: a read error that is NOT NotFound.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        // set_key must ERROR rather than clobber the (present) config with an empty
        // doc holding only the new key.
        let r = set_key(&p, "sandbox.enabled", "true");
        // Restore perms so the content check + cleanup work regardless of outcome.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            r.is_err(),
            "unreadable config must not be silently clobbered"
        );
        // The original content is untouched (atomic write never ran).
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(
            after.contains("bwrap"),
            "original config was clobbered: {after:?}"
        );
    }

    #[test]
    fn write_doc_is_atomic_and_leaves_no_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("atomic.toml");
        set_key(&p, "sandbox.backend", "podman").unwrap();
        assert!(p.exists());
        assert!(!p.with_extension("toml.tmp").exists(), "tmp file leaked");
    }

    #[test]
    fn fenced_write_rejects_changed_generation_and_preserves_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("generation-conflict.toml");
        let original = b"[theme]\npreset = \"prism\"\n";
        std::fs::write(&p, original).unwrap();
        let edited = "[theme]\npreset = \"storm\"\n"
            .parse::<DocumentMut>()
            .unwrap();
        std::fs::write(&p, b"[theme]\npreset = \"user-edit\"\n").unwrap();

        let result = write_document_fenced(&p, &edited, Some(original));
        assert!(result.is_err(), "a stale config generation must conflict");
        assert_eq!(
            std::fs::read(&p).unwrap(),
            b"[theme]\npreset = \"user-edit\"\n"
        );
    }

    #[test]
    fn writer_lock_conflict_returns_without_changing_config() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let original = b"picker = \"list\"\n";
        std::fs::write(&p, original).unwrap();
        let lock_path = config_lock_path(&p).unwrap();
        let held = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();

        let result = set_key(&p, "picker", "auto");
        assert!(result.is_err(), "a held writer lock must reject the write");
        assert_eq!(std::fs::read(&p).unwrap(), original);
        drop(held);

        set_key(&p, "picker", "auto").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "picker = \"auto\"\n");
    }

    #[test]
    fn removing_absent_env_does_not_rewrite_config() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let original = b"[env.dev]\nplacement = \"local\"\n";
        std::fs::write(&p, original).unwrap();
        let lock_path = config_lock_path(&p).unwrap();
        let held = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();

        assert!(
            remove_env(&p, "absent").is_err(),
            "an absent-env removal must still respect the writer lock"
        );
        assert_eq!(std::fs::read(&p).unwrap(), original);
        drop(held);

        WRITE_SERIALIZATIONS.with(|calls| calls.set(0));
        remove_env(&p, "absent").unwrap();
        assert_eq!(
            WRITE_SERIALIZATIONS.with(|calls| calls.get()),
            0,
            "an uncontended absent removal must skip the rewrite funnel"
        );
        assert_eq!(std::fs::read(&p).unwrap(), original);
    }

    #[test]
    fn removing_absent_array_entry_does_not_rewrite_config() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let original = b"[[forges]]\nname = \"work\"\nkind = \"github\"\n";
        std::fs::write(&p, original).unwrap();
        let lock_path = config_lock_path(&p).unwrap();
        let held = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();

        remove_array_entry(&p, "forges", "absent").unwrap();
        remove_array_entry(&p, "missing.table", "absent").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), original);
    }

    #[test]
    fn write_funnel_serializes_proposed_document_once() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        WRITE_SERIALIZATIONS.with(|calls| calls.set(0));
        set_key(&p, "picker", "first").unwrap();
        assert_eq!(WRITE_SERIALIZATIONS.with(|calls| calls.get()), 1);
    }

    #[test]
    fn seed_rejects_a_held_writer_lock_without_creating_config() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let lock_path = config_lock_path(&p).unwrap();
        let held = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();

        assert!(seed_if_absent(&p, b"picker = \"list\"\n").is_err());
        assert!(!p.exists(), "a rejected seed must leave config absent");
    }

    #[test]
    fn seed_creates_missing_parent_privately_and_leaves_existing_bytes_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("new");
        let path = parent.join("config.toml");
        let bytes = b"# exact seed bytes\npicker = \"list\"\n";

        assert!(seed_if_absent(&path, bytes).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(matches!(
            crate::fsperm::mode_bits(&path).unwrap(),
            None | Some(0o600)
        ));
        assert!(matches!(
            crate::fsperm::mode_bits(&parent).unwrap(),
            None | Some(0o700)
        ));

        std::fs::write(&path, b"existing bytes\n").unwrap();
        assert!(!seed_if_absent(&path, bytes).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"existing bytes\n");
    }

    #[cfg(unix)]
    #[test]
    fn seed_rejects_a_dangling_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let target = dir.path().join("missing-target.toml");
        symlink(&target, &path).unwrap();

        let error = seed_if_absent(&path, b"picker = \"list\"\n").unwrap_err();

        assert!(
            error
                .to_string()
                .contains("config path exists but is not a regular file")
        );
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn set_key_refuses_hard_linked_config_without_changing_either_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let alias = dir.path().join("alias.toml");
        let original = b"picker = \"list\"\n";
        std::fs::write(&path, original).unwrap();
        std::fs::hard_link(&path, &alias).unwrap();

        let result = set_key(&path, "picker", "auto");

        let error = result.expect_err("a shared inode must not be replaced");
        assert!(error.to_string().contains("2 hard links"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&alias).unwrap(), original);
    }

    #[test]
    fn first_write_creates_private_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("new");
        let path = parent.join("config.toml");

        set_key(&path, "picker", "auto").unwrap();

        assert!(matches!(
            crate::fsperm::mode_bits(&parent).unwrap(),
            None | Some(0o700)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn first_write_leaves_existing_parent_permissions_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("existing");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        set_key(&parent.join("config.toml"), "picker", "auto").unwrap();

        assert_eq!(crate::fsperm::mode_bits(&parent).unwrap(), Some(0o755));
    }

    #[test]
    fn write_rejects_an_uninspectable_parent_path() {
        let doc = "".parse::<DocumentMut>().unwrap();
        let path = Path::new("invalid\0/config.toml");

        assert!(write_document_fenced(path, &doc, None).is_err());
    }

    #[test]
    fn rejected_checked_write_leaves_bytes_and_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let original = b"picker = \"list\"\n";
        std::fs::write(&p, original).unwrap();

        let result = set_key_checked(&p, "picker", "auto", |prior, next| {
            assert_eq!(prior, std::str::from_utf8(original).unwrap());
            assert!(next.contains("picker = \"auto\""));
            anyhow::bail!("rejected by validation")
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&p).unwrap(), original);
        assert!(std::fs::read_dir(dir.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".config-write-")
        }));
    }

    #[test]
    fn upsert_provider_env_round_trips_and_preserves_comments() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("provider.toml");
        std::fs::write(&p, "# my thegn config\n[sandbox]\nbackend = \"bwrap\"\n").unwrap();
        let spec = EnvSpec {
            name: "fly-dev".into(),
            placement: "provider".into(),
            data: Some("in_env".into()),
            provider: Some("fly".into()),
            api_key_env: Some("keyring:fly-dev".into()),
            region: Some("iad".into()),
            size: Some("shared-cpu-2x".into()),
            template: Some("image:ghcr.io/x:v1".into()),
            max_instances: Some(5),
            auto_provision: Some(true),
            ..Default::default()
        };
        upsert_env(&p, &spec).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.contains("# my thegn config"), "comment preserved");
        assert!(
            out.contains("backend = \"bwrap\""),
            "existing table preserved"
        );
        // Re-parse and verify the env landed.
        let doc = out.parse::<DocumentMut>().unwrap();
        let prov = &doc["env"]["fly-dev"]["provider"];
        assert_eq!(
            doc["env"]["fly-dev"]["placement"].as_str(),
            Some("provider")
        );
        assert_eq!(prov["provider"].as_str(), Some("fly"));
        assert_eq!(prov["api_key_env"].as_str(), Some("keyring:fly-dev"));
        assert_eq!(prov["region"].as_str(), Some("iad"));
        assert_eq!(prov["max_instances"].as_integer(), Some(5));
        assert_eq!(prov["auto_provision"].as_bool(), Some(true));
        assert!(prov.get("egress").is_none());

        // edit: change size only, other fields stay.
        let edit = EnvSpec {
            name: "fly-dev".into(),
            placement: "provider".into(),
            size: Some("performance-1x".into()),
            ..Default::default()
        };
        upsert_env(&p, &edit).unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["env"]["fly-dev"]["provider"]["size"].as_str(),
            Some("performance-1x")
        );
        assert_eq!(
            doc["env"]["fly-dev"]["provider"]["region"].as_str(),
            Some("iad"),
            "untouched key kept"
        );

        remove_env(&p, "fly-dev").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert!(
            doc.get("env").and_then(|e| e.get("fly-dev")).is_none(),
            "env removed"
        );
    }

    #[test]
    fn repo_select_writes_only_a_string() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("repo.toml");
        select_env_in_repo(&p, "fly-dev").unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(out.trim(), "env = \"fly-dev\"");
    }

    #[test]
    fn set_string_array_round_trips_and_preserves_comments() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("array.toml");
        std::fs::write(&p, "# keep me\nworktrees_dir = \"~/wt\"\n").unwrap();
        set_string_array(&p, "repo_roots", &["~/code".into(), "~/oss".into()]).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.contains("# keep me"), "comment preserved");
        let doc = out.parse::<DocumentMut>().unwrap();
        let arr = doc["repo_roots"].as_array().unwrap();
        let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(items, ["~/code", "~/oss"]);
        // Overwrite replaces the whole array.
        set_string_array(&p, "repo_roots", &["~/work".into()]).unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["repo_roots"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn upsert_host_writes_reach_and_ssh_and_keeps_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("host.toml");
        std::fs::write(
            &p,
            "# cfg\n[host.other]\nreach = \"ssh\"\n[host.other.ssh]\nhost = \"me@old\"\n",
        )
        .unwrap();
        upsert_host(&p, "build-box", "me@build.example.com:2222").unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.contains("# cfg"), "comment preserved");
        let doc = out.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["host"]["build-box"]["reach"].as_str(), Some("ssh"));
        assert_eq!(
            doc["host"]["build-box"]["ssh"]["host"].as_str(),
            Some("me@build.example.com")
        );
        assert_eq!(
            doc["host"]["build-box"]["ssh"]["port"].as_integer(),
            Some(2222)
        );
        assert_eq!(
            doc["host"]["other"]["ssh"]["host"].as_str(),
            Some("me@old"),
            "sibling host untouched"
        );
        // Re-upsert updates in place (no duplicate table).
        upsert_host(&p, "build-box", "me@new").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["host"]["build-box"]["ssh"]["host"].as_str(),
            Some("me@new")
        );
    }

    #[test]
    fn upsert_host_rejects_empty_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("host-empty.toml");
        assert!(upsert_host(&p, " ", "me@box").is_err());
        assert!(upsert_host(&p, "box", "  ").is_err());
    }

    #[test]
    fn upsert_issue_account_appends_updates_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("issue-accts.toml");
        std::fs::write(&p, "# keep\n[issues]\nprovider = \"none\"\n").unwrap();
        upsert_issue_account(&p, "work", "linear", "keyring:work", "TEAM", "", "", "", "").unwrap();
        upsert_issue_account(&p, "home", "linear", "env:LIN", "", "", "", "", "").unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.contains("# keep"), "comment preserved");
        let doc = out.parse::<DocumentMut>().unwrap();
        let aot = doc["issues"]["issue_accounts"]
            .as_array_of_tables()
            .unwrap();
        assert_eq!(aot.len(), 2, "two distinct accounts of one provider");
        assert_eq!(aot.get(0).unwrap()["name"].as_str(), Some("work"));
        assert_eq!(aot.get(0).unwrap()["token"].as_str(), Some("keyring:work"));
        assert_eq!(aot.get(0).unwrap()["team_id"].as_str(), Some("TEAM"));
        // The pre-existing `[issues] provider` scalar is preserved.
        assert_eq!(doc["issues"]["provider"].as_str(), Some("none"));
        // Empty scope fields are omitted.
        assert!(aot.get(1).unwrap().get("team_id").is_none());

        // Upsert by name updates in place (no duplicate).
        upsert_issue_account(&p, "work", "linear", "keyring:work2", "T2", "", "", "", "").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let aot = doc["issues"]["issue_accounts"]
            .as_array_of_tables()
            .unwrap();
        assert_eq!(aot.len(), 2, "upsert did not duplicate");
        assert_eq!(aot.get(0).unwrap()["token"].as_str(), Some("keyring:work2"));

        // Remove by name.
        remove_array_entry(&p, "issues.issue_accounts", "home").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["issues"]["issue_accounts"]
                .as_array_of_tables()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn upsert_issue_account_rejects_inline_array_without_changing_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("inline-issue-accts.toml");
        let original = "issues = { issue_accounts = [{ name = \"work\", provider = \"linear\", team_id = \"TEAM\" }] }\n";
        std::fs::write(&p, original).unwrap();

        let result =
            upsert_issue_account(&p, "work", "linear", "keyring:new", "NEW", "", "", "", "");

        let error = result.expect_err("inline arrays must not be replaced by this writer");
        assert!(error.to_string().contains("inline array"), "{error}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
    }

    #[test]
    fn calendar_account_token_rewrites_only_the_named_entry() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("calendar-accts.toml");
        std::fs::write(
            &p,
            "# keep\n[[calendar.accounts]]\nname = \"work\"\nprovider = \"ics_url\"\nurl = \"https://example.test/work.ics\"\ntoken = \"lit\"\n\n[[calendar.accounts]]\nname = \"home\"\ntoken = \"lit2\"\n",
        )
        .unwrap();

        set_calendar_account_token(&p, "work", "file:/x").unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.contains("# keep"));
        let doc = out.parse::<DocumentMut>().unwrap();
        let accounts = doc["calendar"]["accounts"].as_array_of_tables().unwrap();
        assert_eq!(accounts.get(0).unwrap()["token"].as_str(), Some("file:/x"));
        assert_eq!(
            accounts.get(0).unwrap()["url"].as_str(),
            Some("https://example.test/work.ics")
        );
        assert_eq!(accounts.get(1).unwrap()["token"].as_str(), Some("lit2"));
        toml::from_str::<crate::config::Config>(&out).unwrap();
    }

    #[test]
    fn calendar_account_token_refuses_an_absent_entry() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("calendar-absent.toml");
        std::fs::write(
            &p,
            "[calendar]\n[[calendar.accounts]]\nname = \"home\"\ntoken = \"lit2\"\n",
        )
        .unwrap();
        let before = std::fs::read(&p).unwrap();

        assert!(!calendar_account_in_file(&p, "work").unwrap());
        assert!(set_calendar_account_token(&p, "work", "file:/x").is_err());
        assert_eq!(std::fs::read(&p).unwrap(), before);
    }

    #[test]
    fn upsert_forge_writes_kind_and_host() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("forges.toml");
        upsert_forge(&p, "ghe", "ghe", "git.corp.example", "env:GHE").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let f = doc["forges"].as_array_of_tables().unwrap().get(0).unwrap();
        assert_eq!(f["name"].as_str(), Some("ghe"));
        assert_eq!(f["kind"].as_str(), Some("ghe"));
        assert_eq!(f["host"].as_str(), Some("git.corp.example"));
    }

    #[test]
    fn upsert_forge_kind_change_drops_stale_host_and_token() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("forges.toml");
        upsert_forge(&p, "corp", "ghe", "git.corp.example", "env:GHE").unwrap();
        upsert_forge(&p, "corp", "github", "", "").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let f = doc["forges"].as_array_of_tables().unwrap().get(0).unwrap();
        assert_eq!(f["kind"].as_str(), Some("github"));
        assert!(f.get("host").is_none());
        assert!(f.get("token").is_none());
    }

    #[test]
    fn upsert_issue_account_provider_change_drops_stale_fields() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("accts.toml");
        upsert_issue_account(
            &p,
            "w",
            "jira",
            "env:J",
            "",
            "",
            "https://j.example",
            "a@b.c",
            "P",
        )
        .unwrap();
        upsert_issue_account(&p, "w", "linear", "", "TEAM", "", "", "", "").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let a = doc["issues"]["issue_accounts"]
            .as_array_of_tables()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(a["provider"].as_str(), Some("linear"));
        assert_eq!(a["team_id"].as_str(), Some("TEAM"));
        for k in ["token", "base_url", "email", "project_key"] {
            assert!(a.get(k).is_none(), "{k} kept");
        }
    }

    #[test]
    fn upsert_issue_account_rejects_empty_name() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("issue-empty.toml");
        assert!(upsert_issue_account(&p, " ", "linear", "", "", "", "", "", "").is_err());
    }

    #[test]
    fn set_key_creates_nested_tables() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set.toml");
        set_key(&p, "sandbox.backend", "docker").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["sandbox"]["backend"].as_str(), Some("docker"));
    }

    #[test]
    fn set_key_writes_canonical_names_for_legacy_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set-canonical.toml");
        set_key(&p, "workspaces_dir", "/projects").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["projects_dir"].as_str(), Some("/projects"));
        assert!(doc.get("workspaces_dir").is_none());
    }

    #[test]
    fn set_key_writes_arrays_and_inline_tables() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set_array.toml");
        // The regression: every value was written as a TOML string, so an
        // array-typed key could not be set from the CLI at all — the write was
        // (correctly) rejected by validation and the only fix was hand-editing.
        set_key(
            &p,
            "merge_queue.regenerate_paths",
            r#"["Cargo.lock", "pnpm-lock.yaml"]"#,
        )
        .unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let arr = doc["merge_queue"]["regenerate_paths"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr.get(0).unwrap().as_str(), Some("Cargo.lock"));
        // And the whole file still deserializes — the point of the exercise.
        let body = std::fs::read_to_string(&p).unwrap();
        let cfg: crate::config::Config = toml::from_str(&body).unwrap();
        assert_eq!(cfg.merge_queue.regenerate_paths.len(), 2);
    }

    #[test]
    fn set_key_under_an_inline_table_keeps_its_sibling_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set_inline_parent.toml");
        std::fs::write(&p, "sandbox = { backend = \"podman\" }\n").unwrap();
        set_key(&p, "sandbox.enabled", "true").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["sandbox"]["enabled"].as_bool(), Some(true));
        assert_eq!(
            doc["sandbox"]["backend"].as_str(),
            Some("podman"),
            "setting a key under an inline table must not discard its siblings"
        );
    }

    #[test]
    fn remove_key_reaches_into_inline_tables() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("remove_inline.toml");
        std::fs::write(
            &p,
            "sandbox = { backend = \"podman\", enabled = true }\n[daemon]\nlimits = { a = 1, b = 2 }\n",
        )
        .unwrap();
        remove_key(&p, "sandbox.enabled").unwrap();
        remove_key(&p, "daemon.limits.a").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert!(doc["sandbox"].get("enabled").is_none(), "{doc}");
        assert_eq!(doc["sandbox"]["backend"].as_str(), Some("podman"));
        assert!(doc["daemon"]["limits"].get("a").is_none(), "{doc}");
        assert_eq!(doc["daemon"]["limits"]["b"].as_integer(), Some(2));
    }

    #[test]
    fn set_key_edits_nested_inline_tables_without_losing_comments_or_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set_inline_comment.toml");
        std::fs::write(
            &p,
            "env = { dev = { placement = \"provider\", provider = \"fly\" }, selected = \"other\" } # keep local for offline work\n",
        )
        .unwrap();

        set_key(&p, "env.dev.placement", "local").unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("# keep local for offline work"), "{text}");
        let doc = text.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["env"]["dev"]["placement"].as_str(), Some("local"));
        assert_eq!(doc["env"]["dev"]["provider"].as_str(), Some("fly"));
        assert_eq!(doc["env"]["selected"].as_str(), Some("other"));
    }

    #[test]
    fn upsert_env_edits_inline_tables_without_losing_comments_or_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("upsert_inline_env.toml");
        std::fs::write(
            &p,
            "env = { dev = { placement = \"provider\", provider = { provider = \"fly\" } }, selected = \"other\" } # keep local for offline work\n",
        )
        .unwrap();

        upsert_env(
            &p,
            &EnvSpec {
                name: "dev".into(),
                placement: "local".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("# keep local for offline work"), "{text}");
        let doc = text.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["env"]["dev"]["placement"].as_str(), Some("local"));
        assert_eq!(
            doc["env"]["dev"]["provider"]["provider"].as_str(),
            Some("fly")
        );
        assert_eq!(doc["env"]["selected"].as_str(), Some("other"));
    }

    #[test]
    fn remove_key_prunes_last_dotted_inline_key_with_trailing_comma() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("remove_last_dotted.toml");
        std::fs::write(&p, "sandbox = { vpn.provider = \"tailscale\", }\n").unwrap();

        remove_key(&p, "sandbox.vpn.provider").unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        assert!(doc.get("sandbox").is_none(), "{text}");
    }

    #[test]
    fn remove_env_with_token_ref_returns_the_removed_generations_reference() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("remove_rotated_env.toml");
        let config = |reference: &str| {
            format!(
                "[env.fly]\nplacement = \"provider\"\n[env.fly.provider]\nprovider = \"fly\"\napi_key_env = \"{reference}\"\n"
            )
        };
        std::fs::write(&p, config("keyring:thegn-env-create-1-1-1")).unwrap();
        // Simulate a concurrent token rotation before the removal reads the
        // config. Cleanup must bind to the reference in the generation that
        // is actually removed, not one a caller cached earlier.
        std::fs::write(&p, config("keyring:thegn-env-create-2-2-2")).unwrap();

        let token_ref = remove_env_with_token_ref(&p, "fly").unwrap();

        assert_eq!(token_ref.as_deref(), Some("keyring:thegn-env-create-2-2-2"));
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("env.fly"), "{text}");
    }

    #[test]
    fn remove_env_with_token_ref_rejects_a_missing_global_table() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("profile_only_env.toml");
        let original = "[env.other]\nplacement = \"local\"\n";
        std::fs::write(&p, original).unwrap();

        let error = remove_env_with_token_ref(&p, "fly").unwrap_err();

        assert!(error.to_string().contains("no [env.fly] table"), "{error}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
    }

    #[test]
    fn remove_env_reaches_inline_env_table_and_keeps_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("remove_inline_env.toml");
        std::fs::write(
            &p,
            "env = { dev = { placement = \"provider\", provider = { provider = \"fly\" } }, selected = \"other\" }\n",
        )
        .unwrap();

        remove_env(&p, "dev").unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        assert!(doc["env"].get("dev").is_none(), "{text}");
        assert_eq!(doc["env"]["selected"].as_str(), Some("other"));
    }

    #[test]
    fn remove_env_prunes_last_inline_entry_with_trailing_comma() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("remove_last_inline_env.toml");
        std::fs::write(&p, "env = { dev = { placement = \"local\" }, }\n").unwrap();

        remove_env(&p, "dev").unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        assert!(doc.get("env").is_none(), "{text}");
    }

    #[test]
    fn set_key_keeps_bracketed_prose_as_a_string() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set_prose.toml");
        // Only well-formed TOML gets the array treatment; a value that merely
        // starts with a bracket must stay the string the user typed.
        set_key(&p, "base_branch", "[not valid toml").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["base_branch"].as_str(), Some("[not valid toml"));
    }

    #[test]
    fn set_key_infers_scalar_types_and_config_stays_parseable() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set_typed.toml");
        set_key(&p, "sandbox.enabled", "false").unwrap();
        set_key(&p, "pr.ttl_secs", "120").unwrap();
        set_key(&p, "sandbox.backend", "podman").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        // Native types, not quoted strings.
        assert_eq!(doc["sandbox"]["enabled"].as_bool(), Some(false));
        assert_eq!(doc["pr"]["ttl_secs"].as_integer(), Some(120));
        assert_eq!(doc["sandbox"]["backend"].as_str(), Some("podman"));
        // The whole file must still deserialize as a Config — the failure the bug
        // caused (typed field := quoted string ⇒ load_layered discards everything).
        toml::from_str::<crate::config::Config>(&text)
            .expect("config with a bool/int set must still parse");
    }

    #[test]
    fn set_key_keeps_digit_strings_for_string_typed_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set_digits.toml");
        // Leading zeroes are preserved for string keys such as ZIP codes.
        set_key(&p, "weather.location", "02134").unwrap();
        // No leading zero: still string-typed, so must not become an integer.
        set_key(&p, "base_branch", "12345").unwrap();
        // Numeric keys still receive native integers when the CLI value has a
        // leading zero; integer inference is resolved against the target field.
        set_key(&p, "window_margin", "04").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["weather"]["location"].as_str(), Some("02134"));
        assert_eq!(doc["base_branch"].as_str(), Some("12345"));
        assert_eq!(doc["window_margin"].as_integer(), Some(4));
        let cfg: crate::config::Config =
            toml::from_str(&text).expect("string-typed digits must keep the file parseable");
        assert_eq!(cfg.weather.location, "02134");
        // Integer-typed keys are still written as integers.
        set_key(&p, "pr.ttl_secs", "120").unwrap();
        let doc = std::fs::read_to_string(&p)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["pr"]["ttl_secs"].as_integer(), Some(120));
    }

    #[test]
    fn set_key_resolves_target_type_despite_unrelated_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("set_with_unrelated_error.toml");
        std::fs::write(&p, "[stats]\nbattery_warn = 256\n").unwrap();

        // The existing u8 error must not make the writer infer a numeric value
        // for this String field and add a second deserialization error.
        set_key(&p, "weather.location", "94110").unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["weather"]["location"].as_str(), Some("94110"));
    }

    fn agent_names(text: &str) -> Vec<String> {
        let cfg: toml::Value = toml::from_str(text).unwrap();
        cfg.get("agents")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .map(|t| t["name"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn promote_agent_writes_the_builtins_behind_the_pick_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# mine\n[theme]\npreset = \"nord\"\n").unwrap();
        let keep = vec![
            ("claude".to_string(), "claude".to_string()),
            ("shell".to_string(), "__shell__".to_string()),
        ];
        promote_agent(&path, "codex", "codex", &keep).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# mine\n[theme]"), "{text}");
        assert_eq!(agent_names(&text), ["codex", "claude", "shell"]);
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.default_agent_name(), Some("codex"));
        let resume_of = |n: &str| cfg.agents.iter().find(|a| a.name == n).map(|a| a.resume);
        assert_eq!(resume_of("codex"), Some(true));
        assert_eq!(resume_of("claude"), Some(true));
        assert_eq!(resume_of("shell"), Some(false));
    }

    #[test]
    fn promote_agent_writes_resume_only_for_resumable_plain_commands() {
        let dir = tempfile::tempdir().unwrap();
        for (name, command) in [
            ("pi", "pi"),
            ("aider", "aider"),
            ("claude", "claude --fast"),
        ] {
            let path = dir.path().join(format!("{name}.toml"));
            std::fs::write(&path, "").unwrap();
            promote_agent(&path, name, command, &[]).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("resume"), "{name}: {text}");
        }
    }

    #[test]
    fn promote_agent_moves_an_existing_entry_first_keeping_its_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[agents]]\nname = \"claude\"\ncommand = \"claude\"\n\n\
             # my pi\n[[agents]]\nname = \"pi\"\ncommand = \"pi --fast\"\n\n\
             [[agents]]\nname = \"shell\"\ncommand = \"__shell__\"\n",
        )
        .unwrap();
        promote_agent(&path, "pi", "pi", &[]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(agent_names(&text), ["pi", "claude", "shell"], "{text}");
        assert!(text.contains("command = \"pi --fast\""), "{text}");
        assert!(text.contains("# my pi"), "{text}");
        assert!(!text.contains("resume"), "{text}");
        // Idempotent: promoting the head again is a no-op.
        promote_agent(&path, "pi", "pi", &[]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn promote_agent_inserts_a_missing_entry_at_the_front() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[agents]]\nname = \"claude\"\ncommand = \"claude\"\n\n[theme]\npreset = \"nord\"\n",
        )
        .unwrap();
        promote_agent(&path, "aider", "aider", &[]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(agent_names(&text), ["aider", "claude"], "{text}");
        assert!(text.contains("preset = \"nord\""));
    }
}
