//! `thegn config <action>` — inspect/edit the effective (layered) config.

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::Command;
use thegn_core::config::Config;
use thegn_core::{msg, outln, util};

/// The committed example, seeded on first `config edit`.
const EXAMPLE: &str = include_str!("../../../../config/config.toml.example");

/// Config subcommands, mirroring the legacy `ConfigAction`.
#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Print the path to the config file.
    Path,
    /// Print the effective merged config (defaults < file < env < flags).
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Print a single value by dotted key (bare value; for scripts).
    Get {
        key: String,
        #[arg(long)]
        json: bool,
    },
    /// Open the config file in $EDITOR (seeds from the example if missing).
    Edit,
    /// Set one dotted key (`config set sandbox.backend docker`) in the config
    /// file, preserving comments/formatting. The write counterpart to `get`.
    Set { key: String, value: String },
    /// Strictly validate the config file and active overlays; non-zero exit on
    /// any problem. `config doctor` is the same check: it lists every
    /// outstanding warning (retired sections, pipeline/preset edges, refused
    /// repo overlays) with the file that raised it.
    #[command(visible_alias = "doctor")]
    Validate {
        /// Validate the repo-local overlay for this repository instead of the
        /// repository containing the current directory.
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Print the JSON schema for editor autocomplete and validation.
    Schema,
    /// Explain how a key resolves: effective value, which layer set it, and (for
    /// `sandbox.*` with `--repo`) the trust clamp trace (denials + pending).
    Explain {
        key: String,
        /// Also show the repo `.thegn.*` clamp trace for this repo path.
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

pub fn run(
    cfg: &Config,
    action: Action,
    path: PathBuf,
    repo_context: Option<PathBuf>,
) -> Result<()> {
    match action {
        Action::Path => print_path(&path),
        Action::Show { json } => show(cfg, json)?,
        Action::Get { key, json } => get(cfg, &key, json, &path)?,
        Action::Edit => edit(cfg, &path)?,
        Action::Set { key, value } => {
            let mut confirmation = None;
            thegn_core::config_write::set_key_checked(&path, &key, &value, |prior, written| {
                // Validate the proposed generation before publishing it. A mistyped
                // value for a typed field must never make the whole config fall
                // back to defaults, even briefly.
                let parse_err = thegn_core::config_compat::normalize(written)
                    .and_then(|normalized| {
                        toml::from_str::<Config>(&normalized.body).map_err(|e| e.to_string())
                    })
                    .err();
                let diagnostics = thegn_core::config_validate::validate_diagnostics(written);
                let warnings: Vec<String> = diagnostics
                    .iter()
                    .filter(|d| {
                        d.severity == thegn_core::config_validate::ValidationSeverity::Warning
                    })
                    .map(|d| d.message.clone())
                    .collect();

                // The fenced writer has already applied custom_cmd::validate_write
                // structurally. Do not re-admit those errors by their rendered index,
                // which can change when a retained legacy command moves.
                let enum_errs: Vec<String> = diagnostics
                    .iter()
                    .filter(|d| {
                        d.severity == thegn_core::config_validate::ValidationSeverity::Error
                            && !d.message.starts_with("git_commands[")
                    })
                    .map(|d| d.message.clone())
                    .collect();
                let new_enum_errs =
                    errors_not_in_prior(&enum_errs, || thegn_core::config::validate_str(prior));
                if parse_err.is_some() || !new_enum_errs.is_empty() {
                    if parse_err.is_some() {
                        // A parser message quotes the proposed document, including
                        // any credentials in a composite proposal or an existing
                        // malformed credential. Keep the refusal value-free; the
                        // caller prefixes the config path.
                        anyhow::bail!("{key} would make the config unparseable; not written");
                    }
                    for error in &new_enum_errs {
                        msg::error(&format!("{}: {error}", path.display()));
                    }
                    anyhow::bail!(
                        "{key} is invalid ({} problem(s)); not written",
                        new_enum_errs.len(),
                    );
                }
                // Keep all output tied to the generation validated under the
                // writer lock. Reopening the path after the write can observe
                // a later concurrent `config set` instead.
                let written_value =
                    written_value_at(written, &key).unwrap_or_else(|| format!("{value:?}"));
                confirmation = Some((written_value, enum_errs, warnings));
                Ok(())
            })
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
            let (written_value, enum_errs, warnings) = confirmation
                .ok_or_else(|| anyhow::anyhow!("config write did not validate a generation"))?;
            for warning in warnings {
                msg::warn(&format!("{}: {warning}", path.display()));
            }
            // Never echo a secret back (the value was just typed, but it lands
            // in scrollback / CI logs).
            outln!(
                "set {key} = {} in {}",
                shown_value(&key, &written_value),
                path.display()
            );
            // THE-2024: say whether a running thegn picks this up.
            if let Some(note) = reload_note(&key) {
                outln!("{note}");
            }
            // The write is valid, but the file still carries pre-existing bad
            // values in other keys — surface them so they don't linger unnoticed
            // (they were already warn-defaulting on every load; not the fault of
            // this set, so they don't block it).
            if !enum_errs.is_empty() {
                msg::warn(&format!(
                    "note: {} pre-existing problem(s) remain in {} — run `thegn config validate`",
                    enum_errs.len(),
                    path.display()
                ));
            }
        }
        Action::Validate { repo } => validate(
            &path,
            repo.or_else(|| repo_context.as_deref().map(Path::to_path_buf)),
        )?,
        Action::Schema => print_schema(),
        Action::Explain { key, repo, json } => explain(cfg, &key, repo, json, path)?,
    }
    Ok(())
}

/// The errors in `errors` that the prior file did not already have, compared
/// by diagnostic identity (so a shifted line number is not a new error).
///
/// `prior_errors` re-validates the whole prior file, so it runs only when the
/// written generation has an error to compare; a clean write skips it.
fn errors_not_in_prior(
    errors: &[String],
    prior_errors: impl FnOnce() -> Vec<String>,
) -> Vec<&String> {
    if errors.is_empty() {
        return Vec::new();
    }
    let prior = prior_errors();
    let prior: std::collections::HashSet<&str> = prior
        .iter()
        .map(|message| thegn_core::config_validate::diagnostic_identity(message))
        .collect();
    errors
        .iter()
        .filter(|error| !prior.contains(thegn_core::config_validate::diagnostic_identity(error)))
        .collect()
}

/// The value `key` holds in the written config text, rendered as TOML.
///
/// Walks the parsed document by the canonical dotted path (the same path
/// `set` wrote), so a same-named key in another table, or a legacy spelling
/// normalized on write, cannot make the confirmation echo the wrong value.
fn written_value_at(written: &str, key: &str) -> Option<String> {
    let canonical = thegn_core::config_compat::canonical_key(key);
    let mut doc: toml_edit::DocumentMut = written.parse().ok()?;
    redact_toml_table(doc.as_table_mut(), &mut Vec::new());
    let mut item = doc.as_item();
    for segment in canonical.split('.').filter(|s| !s.is_empty()) {
        item = item.get(segment)?;
    }
    let mut value = item.as_value()?.clone();
    value.decor_mut().clear();
    Some(value.to_string())
}

/// Format a path without opening, canonicalizing or loading its configuration.
pub(crate) fn print_path(path: &Path) {
    outln!("{}", path.display());
}

/// Generate the schema from the type, without constructing effective configuration.
pub(crate) fn print_schema() {
    let schema = schemars::generate::SchemaSettings::draft07()
        .into_generator()
        .into_root_schema_for::<Config>();
    outln!("{}", serde_json::to_string_pretty(&schema).unwrap());
}

fn explain(cfg: &Config, key: &str, repo: Option<String>, json: bool, path: PathBuf) -> Result<()> {
    let text = explain_text(cfg, key, repo.as_deref(), json, path)?;
    outln!("{}", text);
    Ok(())
}

/// Resolve and render one setting for a UI surface. The resolver and redaction
/// path are shared with `config explain`, so popup output cannot expose values
/// that the CLI masks.
pub(crate) fn explain_for_ui(cfg: &Config, key: &str, repo: &Path, path: PathBuf) -> String {
    let repo = repo.to_string_lossy();
    match explain_text(cfg, key, Some(repo.as_ref()), false, path) {
        Ok(text) => {
            let mut text = text;
            if let Some(note) = reload_note(key) {
                text.push_str("\nreload: ");
                text.push_str(note);
            }
            text
        }
        Err(error) => format!("Unavailable or invalid key `{key}`: {error:#}"),
    }
}

fn explain_text(
    cfg: &Config,
    key: &str,
    repo: Option<&str>,
    json: bool,
    path: PathBuf,
) -> Result<String> {
    use thegn_core::config::ProcessEnv;
    use thegn_core::config_resolve;
    let mut origin = config_resolve::explain(&ProcessEnv, &[], Some(path), key)
        .map_err(|error| anyhow::anyhow!("config explain: {error}"))?;
    if cfg.value_at(&origin.key).is_none() {
        anyhow::bail!("unknown config key: {key}");
    }
    // Every value this verb prints (effective, each trace layer, the workspace
    // layer) is redacted by the same policy as `config get`.
    redact_origin(&mut origin);
    // The per-repo layers are NOT part of the preference cascade `explain`
    // replays, so without this the trace confidently reported the global value
    // for a key a `[workspace.<slug>]` block had already overridden — the probe
    // lied. Default the repo to the cwd's, so running `config explain` inside a
    // repo tells the truth without needing to remember `--repo`.
    let repo_root = repo
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .and_then(|p| thegn_core::repo::main_worktree(&p));
    let ws = repo_root
        .as_ref()
        .and_then(|root| workspace_layer(cfg, root, key))
        .map(|(slug, v)| (slug, redact_at(&origin.key, v)));
    // THE-515: an ambiguous trusted overlay is refused, never silently
    // skipped — explain must say which block and why.
    let refused = repo_root
        .as_ref()
        .and_then(|root| cfg.workspace_overlay_refusal(root));
    if json {
        let mut obj = serde_json::json!({
            "key": origin.key,
            "value": ws.as_ref().map_or(origin.value.clone(), |(_, v)| v.clone()),
            "origin": ws.as_ref().map_or(origin.origin.as_str().to_string(), |(s, _)| {
                format!("project [project.{s}]")
            }),
            "cascade_value": origin.value,
        });
        if let Some(refusal) = &refused {
            obj["workspace_refused"] = serde_json::json!(refusal.to_string());
        }
        if let Some(repo) = &repo {
            let (events, pending) = repo_clamp(cfg, repo, key);
            obj["clamped"] = serde_json::json!(events);
            obj["pending"] = serde_json::json!(pending);
        }
        let pretty = serde_json::to_string_pretty(&obj)?;
        return Ok(thegn_core::pipeline_report::json_terminal_safe(&pretty).into_owned());
    }
    let mut output = String::new();
    match &ws {
        Some((slug, v)) => {
            output.push_str(&format!("{} = {v}\n", origin.key));
            output.push_str(&format!("  set by: project `[project.{slug}]`\n"));
        }
        None => {
            output.push_str(&format!("{} = {}\n", origin.key, origin.value));
            output.push_str(&format!("  set by: {}\n", origin.origin.as_str()));
        }
    }
    for (layer, val) in &origin.trace {
        output.push_str(&format!("    {}: {val}\n", layer.as_str()));
    }
    if let Some(refusal) = &refused {
        output.push_str(&format!("  REFUSED {refusal}\n"));
    }
    if let (Some((slug, v)), Some(root)) = (&ws, &repo_root) {
        output.push_str(&format!(
            "    project `[project.{slug}]`: {v}   (for {})\n",
            root.display()
        ));
    }
    if let Some(repo) = &repo {
        let (events, pending) = repo_clamp(cfg, repo, key);
        if !events.is_empty() || !pending.is_empty() {
            // The clamp trace quotes the repo overlay, which is untrusted input:
            // keep each entry on its own line and its controls inert.
            use thegn_core::terminal_text::display_text;
            output.push_str(&format!(
                "  repo `.thegn.*` clamp ({}):\n",
                display_text(repo)
            ));
            for line in events {
                output.push_str(&format!("    {}\n", display_text(&line)));
            }
            for p in pending {
                output.push_str(&format!("    pending: {}\n", display_text(&p)));
            }
        } else if key.starts_with("sandbox.") {
            output.push_str("  repo `.thegn.*` clamp: no matching denial or pending request\n");
        }
    }
    Ok(output.trim_end().to_string())
}

/// The `[workspace.<slug>]` layer's value for `key` in this repo, when it
/// differs from the plain cascade — plus the slug, so the trace can name the
/// exact block the user has to edit.
///
/// Only the two queue families (`merge_queue.*` / `pr_queue.*`) are carried by
/// that layer today; other keys return `None` and explain as before.
fn workspace_layer(
    cfg: &Config,
    repo_root: &std::path::Path,
    key: &str,
) -> Option<(String, serde_json::Value)> {
    let thegn_core::workspace_overlay::WorkspaceOverlay::Selected {
        key: slug,
        overlay: ws,
    } = cfg.workspace_overlay(repo_root)
    else {
        return None;
    };

    // Each arm: the sub-key, whether this repo overlays that family at all, and
    // the resolved-vs-global pair to diff.
    let (sub, resolved, global) = if let Some(sub) = key.strip_prefix("merge_queue.") {
        (!ws.merge_queue.is_empty()).then_some(())?;
        (
            sub,
            serde_json::to_value(cfg.repo_merge_queue(repo_root)).ok()?,
            serde_json::to_value(&cfg.merge_queue).ok()?,
        )
    } else {
        // `?` rather than an `else { return None }` arm: a key in neither family
        // simply isn't carried by this layer.
        let sub = key.strip_prefix("pr_queue.")?;
        (!ws.pr_queue.is_empty()).then_some(())?;
        (
            sub,
            serde_json::to_value(cfg.repo_pr_queue(repo_root)).ok()?,
            serde_json::to_value(&cfg.pr_queue).ok()?,
        )
    };

    let v = resolved.get(sub)?;
    (v != global.get(sub)?).then(|| (slug.to_string(), v.clone()))
}

/// Repo-overlay clamp events + pending summaries filtered to a key prefix, using
/// the persisted trust approvals.
fn repo_clamp(cfg: &Config, repo: &str, key: &str) -> (Vec<String>, Vec<String>) {
    use thegn_core::config_resolve::{Approvals, summarize_events};
    use thegn_core::db::Db;
    use thegn_core::store::RepoTrustStore;
    let root = thegn_core::repo::main_worktree(std::path::Path::new(repo))
        .unwrap_or_else(|| PathBuf::from(repo));
    let approvals = Db::open()
        .ok()
        .and_then(|db| db.repo_trust_approved(&root.to_string_lossy()).ok())
        .map(Approvals::from_canonical)
        .unwrap_or_else(Approvals::deny_all);
    let resolved = cfg.repo_sandbox_resolved(&root, &approvals);
    let events = summarize_events(&resolved.events)
        .into_iter()
        .filter(|l| l.contains(key) || key == "sandbox")
        .collect();
    let pending = resolved
        .pending
        .into_iter()
        .filter(|p| p.key.contains(key) || key == "sandbox")
        .map(|p| format!("{}: {}", p.key, p.summary))
        .collect();
    (events, pending)
}

fn show(cfg: &Config, json: bool) -> Result<()> {
    thegn_core::out!("{}", show_text(cfg, json)?);
    Ok(())
}

/// The effective config as printed by `config show`, with every secret masked
/// by the canonical redactor (tracker / forge / model-proxy credentials all
/// survive into the effective config, so this must never serialize `cfg`
/// directly).
fn show_text(cfg: &Config, json: bool) -> Result<String> {
    if json {
        let mut value = serde_json::to_value(cfg)?;
        thegn_core::redact::redact_json(&mut value);
        return Ok(format!("{}\n", serde_json::to_string_pretty(&value)?));
    }
    // TOML text is redacted on the toml_edit tree (not via a JSON round-trip)
    // so the typed `Config`'s field order — which the maps in serde_json /
    // toml::Value would sort alphabetically — is preserved.
    let mut doc: toml_edit::DocumentMut = toml::to_string_pretty(cfg)?.parse()?;
    redact_toml_table(doc.as_table_mut(), &mut Vec::new());
    Ok(doc.to_string())
}

/// The same key-name and structural calendar-account policy as
/// [`thegn_core::redact::redact_json`] (strings and arrays under a sensitive
/// key become the placeholder; tables recurse), using the canonical predicates.
fn redact_toml_table(table: &mut toml_edit::Table, path: &mut Vec<String>) {
    for (key, item) in table.iter_mut() {
        path.push(key.get().to_owned());
        redact_toml_item(item, thegn_core::redact::is_sensitive(key.get()), path);
        path.pop();
    }
}

fn redact_toml_item(item: &mut toml_edit::Item, masked: bool, path: &mut Vec<String>) {
    match item {
        toml_edit::Item::Table(table) => redact_toml_table(table, path),
        toml_edit::Item::ArrayOfTables(tables) => {
            for (index, table) in tables.iter_mut().enumerate() {
                path.push(index.to_string());
                redact_toml_table(table, path);
                path.pop();
            }
        }
        toml_edit::Item::Value(value) => redact_toml_value(value, masked, path),
        toml_edit::Item::None => {}
    }
}

fn redact_toml_value(value: &mut toml_edit::Value, masked: bool, path: &mut Vec<String>) {
    match value {
        toml_edit::Value::String(_) if masked || thegn_core::redact::is_sensitive_path(path) => {
            *value = toml_edit::Value::from(thegn_core::redact::PLACEHOLDER);
        }
        toml_edit::Value::Array(array) => {
            for (index, value) in array.iter_mut().enumerate() {
                path.push(index.to_string());
                redact_toml_value(value, masked, path);
                path.pop();
            }
        }
        toml_edit::Value::InlineTable(table) => {
            for (key, value) in table.iter_mut() {
                path.push(key.get().to_owned());
                redact_toml_value(value, thegn_core::redact::is_sensitive(key.get()), path);
                path.pop();
            }
        }
        _ => {}
    }
}

/// Mask `value` as the value of config key `key`: a sensitive final segment
/// masks the strings under it; objects are recursed.
///
/// A sensitive PARENT segment counts too (`api_keys.0`, `issue_accounts.0.token`
/// style paths): indexing into a secret container must not unmask it.
fn redact_at(key: &str, value: serde_json::Value) -> serde_json::Value {
    let segments: Vec<&str> = key.split('.').collect();
    let last = sensitive_segment(key).unwrap_or_else(|| segments.last().copied().unwrap_or(key));
    let mut wrapped = serde_json::json!({ last: value });
    if sensitive_segment(key).is_some() {
        thegn_core::redact::redact_json(&mut wrapped);
    } else {
        thegn_core::redact::redact_json_at(
            &segments[..segments.len().saturating_sub(1)],
            &mut wrapped,
        );
    }
    wrapped
        .get_mut(last)
        .map(serde_json::Value::take)
        .unwrap_or(serde_json::Value::Null)
}

/// The first segment of a dotted key that names a secret, if any.
fn sensitive_segment(key: &str) -> Option<&str> {
    key.split('.').find(|s| thegn_core::redact::is_sensitive(s))
}

fn path_is_secret(key: &str) -> bool {
    sensitive_segment(key).is_some()
        || thegn_core::redact::is_sensitive_path(&key.split('.').collect::<Vec<_>>())
}

/// What setting `key` means for a running thegn: applies live, after a
/// restart, or at its next use. `None` for a key no reload class covers.
fn reload_note(key: &str) -> Option<&'static str> {
    thegn_core::config::reload_class::class_for(key).map(|(class, _)| class.describe())
}

/// A value for echoing back to the user, masked when `key` is secret-bearing.
fn shown_value(key: &str, value: &str) -> String {
    if path_is_secret(key) {
        thegn_core::redact::PLACEHOLDER.to_string()
    } else {
        value.to_string()
    }
}

fn redact_origin(origin: &mut thegn_core::config_resolve::KeyOrigin) {
    let key = origin.key.clone();
    origin.value = redact_at(&key, origin.value.take());
    for (_, v) in &mut origin.trace {
        *v = redact_at(&key, v.take());
    }
}

fn get(cfg: &Config, key: &str, json: bool, path: &Path) -> Result<()> {
    if let Some(notice) = clamp_notice(key, &crate::channel_state::clamped_features()) {
        // Keep stdout machine-readable: this notice is intentionally stderr-only.
        msg::warn(&notice);
    }
    if json {
        // Emit the value's REAL type (number, bool, array, table) rather than a
        // stringified scalar, so `config get --json` composes with `jq`.
        return match redacted_value_at(cfg, key) {
            Some(v) => {
                outln!("{}", serde_json::to_string(&v)?);
                Ok(())
            }
            None => anyhow::bail!(
                "unknown config key: {key} (effective config: {})",
                path.display()
            ),
        };
    }
    let plain = get_text(cfg, key);
    match plain {
        Some(v) => {
            outln!("{v}");
            Ok(())
        }
        None => anyhow::bail!(
            "unknown config key: {key} (effective config: {})",
            path.display()
        ),
    }
}

/// The text-mode rendering of `config get <key>`. Anything structured (a table
/// or array) and anything under a sensitive key goes through the redactor; the
/// hand-mapped `get_dotted` renderer (display-form enums, `repo_roots` joins,
/// computed defaults such as `log.dir`) is used only for non-sensitive scalars
/// and for keys the JSON tree does not carry.
fn get_text(cfg: &Config, key: &str) -> Option<String> {
    let canonical = thegn_core::config_compat::canonical_key(key);
    match redacted_value_at(cfg, &canonical) {
        Some(v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
            Some(render_config_value(v))
        }
        Some(v) => {
            if path_is_secret(&canonical) {
                Some(render_config_value(v))
            } else {
                cfg.get_dotted(&canonical)
                    .or_else(|| Some(render_config_value(v)))
            }
        }
        None => {
            if path_is_secret(&canonical) {
                None
            } else {
                cfg.get_dotted(&canonical)
            }
        }
    }
}

/// Resolve a config value for user-facing output and mask secret-bearing keys.
/// Redact the selected subtree (for `config get issues`) and also inspect the
/// final dotted key (for `config get issues.issue_accounts.0.token`).
fn redacted_value_at(cfg: &Config, key: &str) -> Option<serde_json::Value> {
    let canonical = thegn_core::config_compat::canonical_key(key);
    Some(redact_at(&canonical, cfg.value_at(key)?))
}

fn render_config_value(value: serde_json::Value) -> String {
    match value {
        serde_json::Value::String(value) => value,
        serde_json::Value::Null => String::new(),
        serde_json::Value::Array(values) => values
            .into_iter()
            .map(render_config_value)
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn clamp_notice(key: &str, clamped: &[thegn_core::channel::Feature]) -> Option<String> {
    use thegn_core::channel::Feature;
    let mut parts = key.split('.');
    let root = parts.next()?;
    let feature = match (root, parts.next()) {
        ("host", _) => Feature::Providers,
        ("placement", _) => Feature::Placement,
        ("voice", _) => Feature::Voice,
        ("lead", _) => Feature::Lead,
        _ => return None,
    };
    clamped.contains(&feature).then(|| {
        format!(
            "configuration for [{}] was disabled by the stable channel; set THEGN_CHANNEL=dev to enable {}",
            root,
            feature.id()
        )
    })
}

fn edit(cfg: &Config, path: &Path) -> Result<()> {
    // The editor launch is a shell string, so a lossy conversion would open a
    // different (U+FFFD-substituted) file than the one seeded. Refuse first.
    let path_str = editor_path(path)?;
    if !path.exists() && seed_example(path)? {
        msg::info(&format!("seeded {} from the example", path.display()));
    }
    // The editor seam: `[editor] command` → `[[tools]] editor` → $VISUAL/$EDITOR
    // → vi.
    let req = thegn_core::editor::OpenRequest {
        path: path_str,
        line: None,
        col: None,
    };
    let launch = thegn_core::editor::editor_for(cfg)
        .open(&req)
        .unwrap_or_else(|_| thegn_core::editor::launch_line("vi", &req));
    // CLI path: `thegn config edit` hands the terminal to the editor, no event loop.
    #[expect(clippy::disallowed_methods)]
    let status = Command::new(util::shell())
        .arg("-lc")
        .arg(&launch.command)
        .status()?;
    if !status.success() {
        anyhow::bail!("editor exited with status {status}");
    }
    Ok(())
}

fn editor_path(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        crate::public_refusal(format!(
            "config path {} is not valid UTF-8; the editor cannot be pointed at it",
            path.display()
        ))
    })
}

fn seed_example(path: &Path) -> Result<bool> {
    thegn_core::config_write::seed_if_absent(path, EXAMPLE.as_bytes())
}

fn validate(path: &Path, repo_context: Option<PathBuf>) -> Result<()> {
    let health = super::config_health::collect(path, repo_context.as_deref());
    super::config_health::render_findings(&health);

    for line in validate_summary(path, &health) {
        outln!("{line}");
    }
    if health.problems() == 0 {
        Ok(())
    } else {
        anyhow::bail!("{} problem(s) in configuration layers", health.problems());
    }
}

/// The per-layer status lines `config validate` prints after the findings.
/// The main-file status is omitted when the file is absent. Startup-only
/// admission findings remain visible without implying that a layer exists.
fn validate_summary(path: &Path, health: &super::config_health::ConfigHealth) -> Vec<String> {
    let mut lines = Vec::new();
    if health.main_present && health.main_problems == 0 {
        lines.push(format!("{} ok", validate_status_path(path)));
    }
    if let Some(profile) = &health.profile_path
        && health.profile_problems == 0
    {
        lines.push(format!("{} ok", validate_status_path(profile)));
    }
    if let Some(repo) = &health.repo_path
        && health.repo_problems == 0
    {
        lines.push(format!("{} ok", validate_status_path(repo)));
    }
    lines
}

fn validate_status_path(path: &Path) -> String {
    let shown = path.display().to_string();
    thegn_core::terminal_text::display_text(&shown).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_echo_reads_the_written_key_not_a_same_named_key_elsewhere() {
        // A reverse line scan on the last segment echoed `[b] name` here.
        let written = "[a]\nname = \"x\" # set\n[b]\nname = \"y\"\n";
        assert_eq!(
            written_value_at(written, "a.name").as_deref(),
            Some("\"x\"")
        );
        assert_eq!(
            written_value_at(written, "b.name").as_deref(),
            Some("\"y\"")
        );
        // A legacy spelling is written under its canonical key.
        assert_eq!(
            written_value_at("projects_dir = \"/p\"\n", "workspaces_dir").as_deref(),
            Some("\"/p\"")
        );
        assert_eq!(
            written_value_at("repo_roots = [\"/a\", \"/b\"]\n", "repo_roots").as_deref(),
            Some("[\"/a\", \"/b\"]")
        );
        assert_eq!(written_value_at("[a]\n", "a.name"), None);
    }

    #[test]
    fn set_validates_the_prior_file_only_when_the_written_one_has_errors() {
        let mut prior_validations = 0;
        assert!(
            errors_not_in_prior(&[], || {
                prior_validations += 1;
                vec!["picker: bad value (line 1)".to_string()]
            })
            .is_empty()
        );
        assert_eq!(
            prior_validations, 0,
            "a clean write must not re-validate the prior file"
        );

        // With errors to compare, the prior file is validated once and a
        // pre-existing error is matched despite its shifted line number.
        let errors = vec![
            "picker: bad value (line 3)".to_string(),
            "sandbox.backend: unknown (line 5)".to_string(),
        ];
        let new_errors = errors_not_in_prior(&errors, || {
            prior_validations += 1;
            vec!["picker: bad value (line 1)".to_string()]
        });
        assert_eq!(prior_validations, 1);
        assert_eq!(new_errors, vec![&errors[1]]);
    }

    #[test]
    fn set_confirmation_uses_the_validated_generation_after_a_later_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "picker = 'auto'\n").unwrap();
        let mut confirmed = None;
        thegn_core::config_write::set_key_checked(&path, "picker", "first", |_, written| {
            confirmed = written_value_at(written, "picker");
            Ok(())
        })
        .unwrap();
        thegn_core::config_write::set_key_checked(&path, "picker", "later", |_, _| Ok(())).unwrap();
        assert_eq!(confirmed.as_deref(), Some("\"first\""));
        assert_eq!(
            written_value_at(&std::fs::read_to_string(path).unwrap(), "picker").as_deref(),
            Some("\"later\"")
        );
    }

    #[test]
    fn validate_does_not_call_a_missing_main_file_ok_when_it_has_problems() {
        let path = PathBuf::from("/nonexistent/config.toml");
        let mut health = super::super::config_health::ConfigHealth {
            main_path: path.clone(),
            profile_path: None,
            repo_path: None,
            main_present: false,
            findings: Vec::new(),
            main_problems: 0,
            profile_problems: 0,
            repo_problems: 0,
            warnings: 0,
        };
        assert!(validate_summary(&path, &health).is_empty());
        // e.g. startup refuses an invalid THEGN_* variable: owned by main.
        health.main_problems = 1;
        assert!(validate_summary(&path, &health).is_empty());
    }

    #[test]
    fn set_reports_the_reload_class_of_the_key() {
        assert_eq!(
            reload_note("weather.location"),
            Some("applies live in a running thegn")
        );
        assert_eq!(
            reload_note("daemon.enabled"),
            Some("takes effect after a restart")
        );
        assert_eq!(
            reload_note("sandbox.backend"),
            Some("used the next time it is needed")
        );
        assert_eq!(reload_note("no_such_section.key"), None);
    }

    #[test]
    fn validate_accepts_advisories_without_rewriting_and_rejects_real_errors() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("private-config");
        let _env = thegn_core::testenv::EnvGuard::set(&[(
            "XDG_CONFIG_HOME",
            config_dir.to_str().unwrap(),
        )]);
        let path = dir.path().join("config.toml");
        let body = "workspaces_dir = '/legacy'\n[workspace.repo]\n";
        std::fs::write(&path, body).unwrap();
        assert!(validate(&path, Some(dir.path().to_owned())).is_ok());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        std::fs::write(&path, "workspaces_dir = '/legacy'\npicker = 42\n").unwrap();
        let error = validate(&path, Some(dir.path().to_owned())).unwrap_err();
        assert!(error.to_string().contains("1 problem(s)"), "{error}");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: runs git init in a temp repo, never on the event loop"
    )]
    fn validate_refuses_two_readable_repo_overlay_formats_and_names_both_paths() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("private-config");
        let _env = thegn_core::testenv::EnvGuard::set(&[(
            "XDG_CONFIG_HOME",
            config_dir.to_str().unwrap(),
        )]);
        let init = thegn_core::util::git_cmd(dir.path())
            .args(["init"])
            .output()
            .unwrap();
        assert!(init.status.success(), "git init failed: {:?}", init.stderr);

        let toml_path = dir.path().join(".thegn.toml");
        let yaml_path = dir.path().join(".thegn.yaml");
        std::fs::write(&toml_path, "[sandbox]\nenabled = true\n").unwrap();
        std::fs::write(&yaml_path, "sandbox:\n  enabled: true\n").unwrap();
        let main_path = dir.path().join("config.toml");
        // An explicitly selected main config must exist, or startup admission adds
        // a second problem; this test is about the repo overlays only.
        std::fs::write(&main_path, "").unwrap();

        let error = validate(&main_path, Some(dir.path().to_owned())).unwrap_err();
        assert!(error.to_string().contains("1 problem(s)"), "{error}");
        let health = super::super::config_health::collect(&main_path, Some(dir.path()));
        assert_eq!(health.repo_problems, 1);
        assert!(health.findings().any(|finding| {
            finding.message.contains(&toml_path.display().to_string())
                && finding.message.contains(&yaml_path.display().to_string())
        }));
    }

    #[test]
    fn config_set_does_not_count_compatibility_warnings_as_new_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "projects_dir = '/canonical'\nworkspaces_dir = '/legacy'\n",
        )
        .unwrap();
        run(
            &Config::default(),
            Action::Set {
                key: "picker".into(),
                value: "auto".into(),
            },
            path.clone(),
            Some(dir.path().to_owned()),
        )
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(thegn_core::config::validate_str(&written).is_empty());
        let normalized = thegn_core::config_compat::normalize(&written).unwrap();
        let config: Config = toml::from_str(&normalized.body).unwrap();
        assert_eq!(config.workspaces_dir, "/canonical");
        let original_modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let error = run(
            &Config::default(),
            Action::Set {
                key: "picker".into(),
                value: "42".into(),
            },
            path.clone(),
            Some(dir.path().to_owned()),
        )
        .unwrap_err();
        let error_text = error.to_string();
        assert_eq!(
            error_text.matches(&path.display().to_string()).count(),
            1,
            "the rejected config set error should include the path once: {error_text}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            original_modified,
            "a rejected config set must not replace the file"
        );
    }

    #[test]
    fn config_set_ignores_location_shifts_for_an_existing_validation_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[sandbox]\nunknown_policy = true\n";
        std::fs::write(&path, original).unwrap();
        run(
            &Config::default(),
            Action::Set {
                key: "branch_prefix".into(),
                value: "repaired/".into(),
            },
            path.clone(),
            Some(dir.path().to_owned()),
        )
        .expect("an unrelated root assignment must not count a moved error as new");
        let written = std::fs::read_to_string(path).unwrap();
        assert!(written.contains("branch_prefix = \"repaired/\""));
        let errors = thegn_core::config_validate::validate_str(&written);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("unknown_policy: unknown key"),
            "{errors:?}"
        );
    }

    #[test]
    fn config_set_can_keep_a_legacy_custom_command_after_reordering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[git_commands]]\nkey='v'\nargv=['printf', 'ready']\n\n[[git_commands]]\nkey='l'\ncommand='echo {{.SelectedFile}}'\n",
        )
        .unwrap();

        run(
            &Config::default(),
            Action::Set {
                key: "git_commands".into(),
                value: "[{ key = 'l', command = 'echo {{.SelectedFile}}' }]".into(),
            },
            path.clone(),
            Some(dir.path().to_owned()),
        )
        .expect("a retained legacy command may move when its valid sibling is removed");

        let written = std::fs::read_to_string(path).unwrap();
        let parsed: toml::Value = toml::from_str(&written).unwrap();
        assert_eq!(parsed["git_commands"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["git_commands"][0]["key"].as_str(), Some("l"));
    }

    #[test]
    fn config_edit_seed_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("new");
        let path = parent.join("config.toml");
        assert!(seed_example(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), EXAMPLE.as_bytes());
        assert!(matches!(
            thegn_core::fsperm::mode_bits(&path).unwrap(),
            None | Some(0o600)
        ));
        assert!(matches!(
            thegn_core::fsperm::mode_bits(&parent).unwrap(),
            None | Some(0o700)
        ));
    }

    #[test]
    fn config_edit_seed_preserves_existing_parent_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("existing");
        std::fs::create_dir(&parent).unwrap();
        let before = thegn_core::fsperm::mode_bits(&parent).unwrap();

        assert!(seed_example(&parent.join("config.toml")).unwrap());

        assert_eq!(thegn_core::fsperm::mode_bits(&parent).unwrap(), before);
    }

    #[test]
    fn config_edit_seed_rejects_a_held_writer_lock_without_creating_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let lock_path = dir.path().join(".config.toml.lock");
        let held = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
            .unwrap();
        held.try_lock().unwrap();

        assert!(seed_example(&path).is_err());
        assert!(!path.exists(), "a rejected seed must leave config absent");
    }

    #[test]
    fn show_outputs_toml_and_json_without_panicking() {
        let cfg = Config::default();
        assert!(show(&cfg, false).is_ok());
        assert!(show(&cfg, true).is_ok());
    }

    #[test]
    fn get_known_and_unknown_keys() {
        let cfg = Config::default();
        let path = PathBuf::from("/tmp/config.toml");
        assert!(get(&cfg, "picker", false, &path).is_ok());
        assert!(get(&cfg, "picker", true, &path).is_ok());
        assert!(get(&cfg, "nonexistent.key", false, &path).is_err());
        assert!(get(&cfg, "nonexistent.key", true, &path).is_err());
    }

    #[test]
    fn get_reaches_nested_keys_the_allowlist_never_listed() {
        // The regression: every `[merge_queue]` key (and the whole nested
        // surface) reported "unknown config key" while `config explain`
        // resolved the same dotted path fine.
        let cfg = Config::default();
        for key in [
            "merge_queue.on_landed",
            "merge_queue.gate_command",
            "merge_queue.auto_land",
            "merge_queue.regenerate_paths",
            "ui.language",
        ] {
            assert!(
                get(&cfg, key, false, &PathBuf::from("/tmp/config.toml")).is_ok(),
                "config get {key} should resolve"
            );
            assert!(
                get(&cfg, key, true, &PathBuf::from("/tmp/config.toml")).is_ok(),
                "config get --json {key}"
            );
        }
    }

    #[test]
    fn config_get_notice_is_section_scoped_and_keeps_json_value_shape() {
        // The caller emits this notice through msg::warn (stderr); the value
        // continues through the existing serializer unchanged on stdout.
        use thegn_core::channel::Feature;
        let clamped = [Feature::Remote, Feature::Providers];
        assert!(clamp_notice("host.gpu.command", &clamped).is_some());
        // SSH/mosh remotes are stable: `[sandbox.remote]` is never clamped.
        assert_eq!(clamp_notice("sandbox.remote.host", &clamped), None);
        assert_eq!(clamp_notice("ui.language", &clamped), None);
        assert_eq!(clamp_notice("issues.provider", &clamped), None);
        assert!(clamp_notice("lead.agent", &[Feature::Lead]).is_some());
        assert_eq!(clamp_notice("lead.agent", &clamped), None);
        let cfg = Config::default();
        let json = serde_json::to_value(cfg.value_at("issues").unwrap()).unwrap();
        assert!(json.is_object());
        assert_eq!(json["provider"], "none");
    }

    #[test]
    fn channel_clamp_note() {
        let mut config = Config {
            lead: Some(Default::default()),
            ..Config::default()
        };
        let stable_clamped = config.clamp_to_channel(thegn_core::channel::Channel::Stable);
        assert_eq!(
            clamp_notice("lead.agent", &stable_clamped),
            Some(
                "configuration for [lead] was disabled by the stable channel; set THEGN_CHANNEL=dev to enable lead"
                    .to_string()
            )
        );
    }

    #[test]
    fn config_get_redacts_issue_account_tokens_in_nested_and_direct_values() {
        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear-work".into(),
                provider: thegn_core::config::IssueProviderKind::Linear,
                token: "THE695_SYNTHETIC_CANARY".into(),
                ..Default::default()
            });
        let issues = redacted_value_at(&cfg, "issues").unwrap();
        assert_eq!(
            issues["issue_accounts"][0]["token"],
            thegn_core::redact::PLACEHOLDER
        );
        assert!(!issues.to_string().contains("THE695_SYNTHETIC_CANARY"));

        let token = redacted_value_at(&cfg, "issues.issue_accounts.0.token").unwrap();
        assert_eq!(token, thegn_core::redact::PLACEHOLDER);
        assert!(!token.to_string().contains("THE695_SYNTHETIC_CANARY"));
    }

    /// The pipeline org chart is read WHOLE by the supervising agent
    /// (`thegn config get pipeline --json` → the structure it executes), so the
    /// table itself — not just its leaves — has to resolve.
    #[test]
    fn get_reaches_the_pipeline_structure_as_one_document() {
        use thegn_core::config::PipelineStage;
        let mut cfg = Config::default();
        cfg.pipeline.stages.push(PipelineStage {
            name: "architect".into(),
            agent: "claude".into(),
            prompt: "design {issue_title}".into(),
            next: Some("code".into()),
            ..Default::default()
        });
        for key in [
            "pipeline",
            "pipeline.exec_env",
            "pipeline.stages",
            "pipeline.stages.0.name",
            "pipeline.stages.0.concurrency",
            "pipeline.stages.0.on_blocked",
            "pipeline.stages.0.exec_env",
        ] {
            assert!(
                get(&cfg, key, true, &PathBuf::from("/tmp/config.toml")).is_ok(),
                "config get --json {key}"
            );
        }
        // The JSON form is the real shape (an object with an array), not a
        // stringified scalar — that is what makes it consumable by an agent.
        let v = cfg.value_at("pipeline").expect("pipeline resolves");
        let stages = v["stages"].as_array().expect("stages is an array");
        assert_eq!(stages.len(), 1);
        assert_eq!(stages[0]["name"], "architect");
        assert_eq!(stages[0]["concurrency"], 1);
        assert_eq!(stages[0]["timeout_secs"], 3600);
        assert_eq!(stages[0]["on_blocked"], "park");
        // An empty pipeline still resolves (an inert section, not an error).
        assert!(
            get(
                &Config::default(),
                "pipeline",
                true,
                &PathBuf::from("/tmp/config.toml")
            )
            .is_ok()
        );
        assert!(
            get(
                &cfg,
                "pipeline.nope",
                true,
                &PathBuf::from("/tmp/config.toml")
            )
            .is_err()
        );
    }

    #[test]
    fn get_reaches_the_pr_queue_surface() {
        let cfg = Config::default();
        for key in [
            "pr_queue.enabled",
            "pr_queue.merge_mode",
            "pr_queue.watch",
            "pr_queue.own_prs_only",
            "pr_queue.prompts.ci_failure",
        ] {
            assert!(
                get(&cfg, key, false, &PathBuf::from("/tmp/config.toml")).is_ok(),
                "config get {key}"
            );
            assert!(
                get(&cfg, key, true, &PathBuf::from("/tmp/config.toml")).is_ok(),
                "config get --json {key}"
            );
        }
    }

    #[test]
    fn workspace_layer_reports_both_queue_families() {
        use thegn_core::config::{MergeQueueOverlay, PrMergeMode, PrQueueOverlay, WorkspaceConfig};
        let dir = std::env::temp_dir().join(format!("thegn-wslayer-{}", std::process::id()));
        let repo = dir.join("Widgets");
        std::fs::create_dir_all(&repo).unwrap();
        let slug = thegn_core::config::workspace_slug(&repo);

        let mut cfg = Config::default();
        cfg.workspace.insert(
            slug.clone(),
            WorkspaceConfig {
                repo_path: Some(repo.to_string_lossy().into_owned()),
                merge_queue: MergeQueueOverlay {
                    gate_command: Some("pnpm test".into()),
                    ..MergeQueueOverlay::default()
                },
                pr_queue: PrQueueOverlay {
                    merge_mode: Some(PrMergeMode::Thegn),
                    ..PrQueueOverlay::default()
                },
                ..WorkspaceConfig::default()
            },
        );

        // Both families resolve through the per-repo layer, naming the block.
        let (got_slug, v) = workspace_layer(&cfg, &repo, "merge_queue.gate_command").unwrap();
        assert_eq!(got_slug, slug);
        assert_eq!(v.as_str(), Some("pnpm test"));
        let (_, v) = workspace_layer(&cfg, &repo, "pr_queue.merge_mode").unwrap();
        assert_eq!(v.as_str(), Some("thegn"));

        // A key the overlay leaves alone is not attributed to the layer...
        assert!(workspace_layer(&cfg, &repo, "pr_queue.own_prs_only").is_none());
        // ...and neither is a family outside the two carried here.
        assert!(workspace_layer(&cfg, &repo, "theme.accent").is_none());

        // THE-515: a second block spelled `Widgets` makes the choice
        // ambiguous — explain attributes nothing to either block and the
        // refusal is reported instead of a first-match winner.
        cfg.workspace
            .insert("Widgets".into(), WorkspaceConfig::default());
        assert!(workspace_layer(&cfg, &repo, "merge_queue.gate_command").is_none());
        let refusal = cfg.workspace_overlay_refusal(&repo).expect("refused");
        assert!(refusal.to_string().contains("`Widgets`"), "{refusal}");
        assert!(!cfg.repo_merge_queue(&repo).enabled);

        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn ui_config_explain_includes_repository_override() {
        use thegn_core::config::{MergeQueueOverlay, WorkspaceConfig};
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("Widgets");
        std::fs::create_dir_all(&repo).expect("repo dir");
        #[expect(
            clippy::disallowed_methods,
            reason = "creates a real Git repository for the repository-override explanation"
        )]
        let init = util::git_cmd(&repo).arg("init").output().expect("git init");
        assert!(init.status.success(), "git init failed: {init:?}");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").expect("empty config");

        let slug = thegn_core::config::workspace_slug(&repo);
        let mut cfg = Config::default();
        cfg.workspace.insert(
            slug.clone(),
            WorkspaceConfig {
                // A trusted overlay must bind its checkout by absolute path.
                repo_path: Some(repo.to_string_lossy().into_owned()),
                merge_queue: MergeQueueOverlay {
                    gate_command: Some("pnpm test".into()),
                    ..MergeQueueOverlay::default()
                },
                ..WorkspaceConfig::default()
            },
        );
        let shown = explain_for_ui(&cfg, "merge_queue.gate_command", &repo, path);
        assert!(
            shown.contains("merge_queue.gate_command = \"pnpm test\""),
            "{shown}"
        );
        assert!(
            shown.contains(&format!("project `[project.{slug}]`")),
            "{shown}"
        );
    }

    // ---- secret-leak regression tests (synthetic canaries only) -----------

    const CANARIES: &[&str] = &[
        "CANARY-LINEAR-KEY",
        "CANARY-JIRA-TOKEN",
        "CANARY-KANEO-KEY",
        "CANARY-ACCT-TOKEN",
        "CANARY-MP-KEY-1",
        "CANARY-MP-KEY-2",
        "CANARY-MP-KEY",
        "CANARY-GH-TOKEN",
        "CANARY-VPN-PASS",
    ];

    fn canary_config() -> Config {
        toml::from_str(
            r#"
[issues.linear]
api_key = "CANARY-LINEAR-KEY"
team_id = "TEAM1"

[issues.jira]
base_url = "https://jira.example.test"
api_token = "CANARY-JIRA-TOKEN"
project_key = "PROJ"

[issues.kaneo]
base_url = "https://kaneo.example.test"
api_key = "CANARY-KANEO-KEY"

[[issues.issue_accounts]]
name = "work"
provider = "linear"
token = "CANARY-ACCT-TOKEN"

[[forges]]
name = "ghe"
token = "CANARY-GH-TOKEN"

[[model_proxy.providers]]
name = "p1"
api_key = "CANARY-MP-KEY"
api_keys = ["CANARY-MP-KEY-1", "CANARY-MP-KEY-2"]

[sandbox.vpn.openvpn]
auth_user_pass = "CANARY-VPN-PASS"

[[model_proxy.routes]]
name = "small"
auto_max_tokens = 4096

[env.e1.provider]
provider = "daytona"
api_key_env = "DAYTONA_API_KEY"
binary_cache_key = "cache.example.test-1:PUBLICKEY"
"#,
        )
        .expect("canary config parses")
    }

    fn assert_clean(label: &str, out: &str) {
        for c in CANARIES {
            assert!(!out.contains(c), "{label} leaked {c}:\n{out}");
        }
    }

    #[test]
    fn config_get_never_prints_a_secret() {
        let cfg = canary_config();
        for key in [
            "issues",
            "issues.linear",
            "issues.jira",
            "issues.kaneo",
            "issues.issue_accounts",
            "issues.issue_accounts.0",
            "issues.linear.api_key",
            "issues.jira.api_token",
            "forges",
            "forges.0",
            "forges.0.token",
            "model_proxy",
            "model_proxy.providers",
            "model_proxy.providers.0.api_keys",
            "model_proxy.providers.0.api_keys.0",
            "model_proxy.providers.0.api_keys.1",
            "sandbox.vpn.openvpn.auth_user_pass",
        ] {
            let text = get_text(&cfg, key).unwrap_or_else(|| panic!("{key} should resolve"));
            assert_clean(&format!("get {key}"), &text);
            let json = redacted_value_at(&cfg, key).expect(key).to_string();
            assert_clean(&format!("get --json {key}"), &json);
        }
        assert_eq!(
            get_text(&cfg, "model_proxy.providers.0.api_keys.1").as_deref(),
            Some(thegn_core::redact::PLACEHOLDER)
        );
        assert_eq!(
            shown_value("issues.linear.api_key", "S"),
            thegn_core::redact::PLACEHOLDER
        );
        assert_eq!(shown_value("picker", "fzf"), "fzf");
        // The secret leaf itself is the placeholder, not empty.
        assert_eq!(
            get_text(&cfg, "issues.linear.api_key").as_deref(),
            Some(thegn_core::redact::PLACEHOLDER)
        );
    }

    #[test]
    fn config_get_keeps_hand_mapped_scalars_and_non_secrets() {
        let cfg = canary_config();
        // get_dotted-rendered scalar still works.
        assert_eq!(
            get_text(&cfg, "picker"),
            Config::default().get_dotted("picker")
        );
        assert!(get_text(&cfg, "no.such.key").is_none());
        assert_eq!(
            get_text(&cfg, "issues.jira.project_key").as_deref(),
            Some("PROJ")
        );
        assert_eq!(
            get_text(&cfg, "env.e1.provider.api_key_env").as_deref(),
            Some("DAYTONA_API_KEY")
        );
        assert_eq!(
            redacted_value_at(&cfg, "model_proxy.routes.0.auto_max_tokens"),
            Some(serde_json::json!(4096))
        );
    }

    #[test]
    fn config_show_never_prints_a_secret_and_keeps_non_secrets() {
        let cfg = canary_config();
        let toml_out = show_text(&cfg, false).expect("toml");
        let json_out = show_text(&cfg, true).expect("json");
        assert_clean("show", &toml_out);
        assert_clean("show --json", &json_out);
        assert!(toml_out.contains("PROJ"), "{toml_out}");
        assert!(toml_out.contains("DAYTONA_API_KEY"));
        assert!(toml_out.contains("cache.example.test-1:PUBLICKEY"));
        assert!(toml_out.contains(thegn_core::redact::PLACEHOLDER));
        let parsed: serde_json::Value = serde_json::from_str(&json_out).expect("valid json");
        assert_eq!(parsed["issues"]["jira"]["project_key"], "PROJ");
        assert_eq!(
            parsed["env"]["e1"]["provider"]["api_key_env"],
            "DAYTONA_API_KEY"
        );
        assert_eq!(
            parsed["env"]["e1"]["provider"]["binary_cache_key"],
            "cache.example.test-1:PUBLICKEY"
        );
        assert_eq!(
            parsed["model_proxy"]["routes"][0]["auto_max_tokens"],
            serde_json::json!(4096),
            "a number must stay a number"
        );
        assert_eq!(
            parsed["model_proxy"]["providers"][0]["api_keys"][0],
            thegn_core::redact::PLACEHOLDER
        );
        // Struct field order is preserved: a table header is followed by its
        // first declared key.
        let apps: Vec<&str> = toml_out
            .lines()
            .skip_while(|l| *l != "[apps]")
            .take(2)
            .collect();
        assert!(
            apps.get(1).is_some_and(|l| l.starts_with("default_tab = ")),
            "{apps:?}"
        );
        // The TOML rendering is itself valid TOML.
        toml_out.parse::<toml::Table>().expect("valid toml");
    }

    #[test]
    fn config_explain_never_prints_a_secret() {
        use thegn_core::config::ProcessEnv;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[model_proxy.providers]]\nname = \"p\"\napi_keys = [\"CANARY-MP-KEY-1\"]\n[issues.linear]\napi_key = \"CANARY-LINEAR-KEY\"\n[issues.jira]\napi_token = \"CANARY-JIRA-TOKEN\"\n",
        )
        .unwrap();
        for key in [
            "issues.linear.api_key",
            "issues.linear",
            "issues",
            "model_proxy.providers.0.api_keys.0",
        ] {
            let mut origin =
                thegn_core::config_resolve::explain(&ProcessEnv, &[], Some(path.clone()), key)
                    .expect("explain");
            // Precondition: the raw origin does carry the canary (so the test
            // would fail if redaction were removed).
            let raw = format!("{} {:?}", origin.value, origin.trace);
            assert!(
                raw.contains("CANARY-LINEAR-KEY") || raw.contains("CANARY-MP-KEY-1"),
                "{key}: precondition"
            );
            redact_origin(&mut origin);
            let shown = format!("{} {:?}", origin.value, origin.trace);
            assert_clean(&format!("explain {key}"), &shown);
        }
    }

    #[test]
    fn ui_config_explain_shows_defaults_and_invalid_keys() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").expect("empty config");
        let cfg = Config::default();

        let default = explain_for_ui(&cfg, "theme.accent", dir.path(), path.clone());
        assert!(default.contains("theme.accent ="), "{default}");
        assert!(default.contains("set by:"), "{default}");
        assert!(default.contains("reload:"), "{default}");

        let invalid = explain_for_ui(&cfg, "no_such_section.key", dir.path(), path);
        assert!(invalid.contains("Unavailable or invalid key"), "{invalid}");
    }

    #[test]
    fn ui_config_explain_redacts_the_effective_value_and_layers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[issues.linear]\napi_key = \"UI-EXPLAIN-CANARY-9f3\"\n",
        )
        .expect("write config");
        let shown = explain_for_ui(
            &Config::default(),
            "issues.linear.api_key",
            dir.path(),
            path,
        );
        assert!(!shown.contains("UI-EXPLAIN-CANARY-9f3"), "{shown}");
        assert!(shown.contains(thegn_core::redact::PLACEHOLDER), "{shown}");
        assert!(shown.contains("global"), "{shown}");
    }

    #[test]
    fn config_show_redacts_plugin_literals_and_keeps_secret_refs_unresolved() {
        let _env =
            thegn_core::testenv::EnvGuard::set(&[("THEGN_B42_SHOW_FIXTURE", "RESOLVED_SENTINEL")]);
        let mut spec: thegn_core::plugin_api::PluginSpec = toml::from_str(include_str!(
            "../../../../examples/plugins/hello/plugin.toml"
        ))
        .unwrap();
        spec.env
            .insert("GITHUB_TOKEN".into(), "ghp_SENTINEL".into());
        spec.env
            .insert("LINEAR".into(), "env:THEGN_B42_SHOW_FIXTURE".into());
        let cfg = Config {
            plugins: vec![spec],
            ..Default::default()
        };

        for (label, shown) in [
            ("toml", show_text(&cfg, false).unwrap()),
            ("json", show_text(&cfg, true).unwrap()),
        ] {
            assert!(!shown.contains("ghp_SENTINEL"), "{label}: {shown}");
            assert!(!shown.contains("RESOLVED_SENTINEL"), "{label}: {shown}");
            assert!(
                shown.contains(thegn_core::redact::PLACEHOLDER),
                "{label}: {shown}"
            );
            assert!(
                shown.contains("env:THEGN_B42_SHOW_FIXTURE"),
                "{label}: {shown}"
            );
        }
    }

    const CALENDAR_SENTINELS: &[&str] = &[
        "cal-url-sentinel-7a1",
        "cal-user-sentinel-3c2",
        "cal-argv-sentinel-9d4",
        "cal-env-sentinel-5e8",
    ];

    const CALENDAR_SENTINEL_TOML: &str = r#"
[[calendar.accounts]]
name = "work"
provider = "ics_url"
url = "https://cal.example.test/feed.ics?sig=cal-url-sentinel-7a1"
username = "cal-user-sentinel-3c2"
cwd = "/srv/khal"
command = ["khal-thegn", "--auth", "cal-argv-sentinel-9d4"]
env = { KHAL_AUTH = "cal-env-sentinel-5e8" }
"#;

    fn calendar_sentinel_config() -> Config {
        toml::from_str(CALENDAR_SENTINEL_TOML).expect("calendar sentinel config parses")
    }

    fn assert_calendar_output_clean(label: &str, output: &str) {
        for sentinel in CALENDAR_SENTINELS {
            assert!(
                !output.contains(sentinel),
                "{label} leaked {sentinel}: {output}"
            );
        }
    }

    #[test]
    fn config_calendar_show_masks_account_credentials() {
        let cfg = calendar_sentinel_config();
        let toml_output = show_text(&cfg, false).expect("TOML output");
        let json_output = show_text(&cfg, true).expect("JSON output");
        for (label, output) in [("TOML", &toml_output), ("JSON", &json_output)] {
            assert_calendar_output_clean(label, output);
            assert!(output.contains("khal-thegn"), "{label}: {output}");
            assert!(output.contains("KHAL_AUTH"), "{label}: {output}");
            let account_name = if label == "TOML" {
                "name = \"work\""
            } else {
                "\"name\": \"work\""
            };
            assert!(output.contains(account_name), "{label}: {output}");
            assert!(output.contains("/srv/khal"), "{label}: {output}");
        }
        toml_output.parse::<toml::Table>().expect("valid TOML");
    }

    #[test]
    fn config_calendar_get_masks_account_credentials() {
        let cfg = calendar_sentinel_config();
        for key in [
            "calendar",
            "calendar.accounts",
            "calendar.accounts.0",
            "calendar.accounts.0.url",
            "calendar.accounts.0.username",
            "calendar.accounts.0.command",
            "calendar.accounts.0.command.2",
            "calendar.accounts.0.env",
            "calendar.accounts.0.env.KHAL_AUTH",
        ] {
            let serialized = redacted_value_at(&cfg, key).expect(key).to_string();
            assert_calendar_output_clean(&format!("get --json {key}"), &serialized);
            if let Some(output) = get_text(&cfg, key) {
                assert_calendar_output_clean(&format!("get {key}"), &output);
            }
        }
        assert_eq!(
            get_text(&cfg, "calendar.accounts.0.command.0").as_deref(),
            Some("khal-thegn")
        );
        assert_eq!(
            get_text(&cfg, "calendar.accounts.0.name").as_deref(),
            Some("work")
        );
    }

    #[test]
    fn config_calendar_explain_masks_account_credentials() {
        use thegn_core::config::ProcessEnv;

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, CALENDAR_SENTINEL_TOML).expect("write config");
        for key in [
            "calendar.accounts.0.url",
            "calendar.accounts.0",
            "calendar.accounts",
            "calendar",
        ] {
            let mut origin =
                thegn_core::config_resolve::explain(&ProcessEnv, &[], Some(path.clone()), key)
                    .expect("explain");
            let raw = format!("{} {:?}", origin.value, origin.trace);
            assert!(
                raw.contains(CALENDAR_SENTINELS[0]) || raw.contains(CALENDAR_SENTINELS[2]),
                "{key}: expected raw sentinel precondition"
            );
            redact_origin(&mut origin);
            assert_calendar_output_clean(key, &format!("{} {:?}", origin.value, origin.trace));
        }
    }

    #[test]
    fn config_explain_neutralizes_terminal_controls_from_a_repo_overlay() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").expect("empty config");
        let _state = crate::testenv::IsolatedState::new();
        // The repo overlay is untrusted: a mount string may carry a line break
        // and escape/format controls aimed at the terminal showing the trace.
        std::fs::write(
            dir.path().join(".thegn.toml"),
            "[sandbox]\nmounts = [\"/srv/data:/data\\n  set by: forged\\u001b[2J\\u202e\\u009b\"]\n",
        )
        .expect("write overlay");
        let repo = dir.path().to_str().expect("utf-8 temp dir");
        let shown = explain_text(
            &Config::default(),
            "sandbox.mounts",
            Some(repo),
            false,
            path.clone(),
        )
        .expect("explain");
        assert!(shown.contains("/srv/data:/data"), "{shown}");
        assert!(
            !shown
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{shown:?}"
        );
        assert!(
            !shown
                .lines()
                .any(|line| line.trim().starts_with("set by: forged")),
            "{shown:?}"
        );

        let json = explain_text(&Config::default(), "sandbox.mounts", Some(repo), true, path)
            .expect("json explain");
        assert!(
            !json
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "raw terminal-sensitive scalar in JSON: {json:?}"
        );
        let decoded: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        let pending = decoded["pending"]
            .as_array()
            .expect("pending array")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            pending.contains("/srv/data:/data\n  set by: forged\u{1b}[2J\u{202e}\u{9b}"),
            "decoded pending request lost the original value: {pending:?}"
        );
    }

    #[test]
    fn config_set_refusal_never_echoes_a_secret_from_the_parse_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").expect("empty config");
        let error = run(
            &Config::default(),
            Action::Set {
                key: "host.api_key".into(),
                value: "SET-REFUSAL-CANARY-41c".into(),
            },
            path.clone(),
            None,
        )
        .expect_err("`[host]` holds named host tables, not strings");
        let shown = format!("{error:#}");
        assert!(shown.contains("not written"), "{shown}");
        assert!(!shown.contains("SET-REFUSAL-CANARY-41c"), "{shown}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn config_set_refusal_never_echoes_a_credential_in_a_composite_value() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").expect("empty config");
        let error = run(
            &Config::default(),
            Action::Set {
                key: "calendar.accounts".into(),
                value: r#"[{name="work",provider="ics_url",url="https://example.test/feed?sig=CANARY",enabled="wrong"}]"#.into(),
            },
            path.clone(),
            None,
        )
        .expect_err("the string enabled field is not a boolean");
        let shown = format!("{error:#}");
        assert!(shown.contains("calendar.accounts"), "{shown}");
        assert!(shown.contains(&path.display().to_string()), "{shown}");
        assert!(shown.contains("not written"), "{shown}");
        assert!(!shown.contains("CANARY"), "{shown}");
        assert!(!shown.contains("example.test"), "{shown}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn config_set_does_not_disclose_an_existing_malformed_credential() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        let original = "[issues.linear]\napi_key = [\"CANARY-EXISTING-TOKEN\"]\n";
        std::fs::write(&path, original).expect("write malformed config");
        let error = run(
            &Config::default(),
            Action::Set {
                key: "picker".into(),
                value: "fzf".into(),
            },
            path.clone(),
            None,
        )
        .expect_err("an existing wrong-typed credential breaks typed deserialization");
        let shown = format!("{error:#}");
        assert!(shown.contains("picker"), "{shown}");
        assert!(shown.contains(&path.display().to_string()), "{shown}");
        assert!(shown.contains("not written"), "{shown}");
        assert!(!shown.contains("CANARY-EXISTING-TOKEN"), "{shown}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn validate_summary_sanitizes_hostile_paths() {
        let path = PathBuf::from("/tmp/config\nforged\u{1b}[2J.toml");
        let health = super::super::config_health::ConfigHealth {
            main_path: path.clone(),
            profile_path: None,
            repo_path: None,
            main_present: true,
            findings: Vec::new(),
            main_problems: 0,
            profile_problems: 0,
            repo_problems: 0,
            warnings: 0,
        };
        let lines = validate_summary(&path, &health);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].lines().count(), 1, "{:?}", lines[0]);
        assert!(
            !lines[0]
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{:?}",
            lines[0]
        );
        assert!(!lines[0].lines().any(|line| line.starts_with("forged")));
    }
}
