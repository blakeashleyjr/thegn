//! `thegn secret <action>` — the credential broker CLI (THE-66).
//!
//! Operator-surface, admin-scoped custody: store/remove/list/migrate/audit
//! secrets and rotate managed SSH keys. There is deliberately **no** value-read
//! verb — the broker resolves for components, not for callers. `set` reads the
//! secret from **stdin** (never argv), and no command ever prints a value.

use std::io::Read;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use thegn_core::config::Config;
use thegn_core::secret_scan;
use thegn_core::secretref::{BareAs, SecretRef};
use thegn_core::{config_write, msg, outln};

use crate::secret;

/// `thegn secret` subcommands.
#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Store a secret in the broker (keyring, else a 0600 file). The value is
    /// read from STDIN — never the command line — and never echoed. Prints the
    /// SecretRef to paste into config.
    Set {
        /// The account/name to store under (e.g. `fly-dev`, `work-linear`).
        name: String,
    },
    /// Remove a stored secret (both keyring and file backends; never errors on a
    /// missing entry).
    Rm {
        /// The account/name that was stored.
        name: String,
    },
    /// List configured secret refs and their backends — names + presence only,
    /// never values.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Move plaintext literal secrets out of config into the store, rewriting
    /// each field to the returned ref (comment-preserving). `--dry-run` reports
    /// what would move without touching anything.
    Migrate {
        #[arg(long)]
        dry_run: bool,
    },
    /// Adopt pre-sidecar managed file entries, then seal plaintext entries in
    /// the managed 0600 file store.
    Seal,
    /// Summarize configured refs with their backend and last resolution outcome
    /// (presence only, never a value).
    Audit {
        #[arg(long)]
        json: bool,
    },
    /// Managed SSH key custody.
    Ssh {
        #[command(subcommand)]
        action: SshAction,
    },
}

/// `thegn secret ssh` subcommands.
#[derive(clap::Subcommand, Clone)]
pub enum SshAction {
    /// Rotate a managed SSH key across its scope's live instances.
    Rotate {
        /// Restrict to one recorded account label (`secret audit` lists them).
        #[arg(long)]
        account: Option<String>,
        /// Report the plan without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
}

pub fn run(cfg: &Config, action: Action, config_path: PathBuf) -> Result<()> {
    match action {
        Action::Set { name } => set(&name),
        Action::Rm { name } => {
            let report = secret::forget_with_report(&name);
            let keyring = match &report.keyring {
                secret::ForgetKeyringOutcome::Removed => "removed".to_string(),
                secret::ForgetKeyringOutcome::Failed(error) => format!("failed: {error}"),
                secret::ForgetKeyringOutcome::OutcomeUnknown => "outcome unknown".to_string(),
            };
            let file = match &report.file {
                secret::ForgetFileOutcome::Removed => "removed".to_string(),
                secret::ForgetFileOutcome::Absent => "absent".to_string(),
                secret::ForgetFileOutcome::Failed(error) => format!("failed: {error}"),
            };
            outln!("secret {name}: keyring {keyring}; file {file}");
            match report.keyring {
                secret::ForgetKeyringOutcome::OutcomeUnknown => {
                    bail!(
                        "keyring removal outcome unknown for `{name}`; retry once the keyring responds"
                    )
                }
                secret::ForgetKeyringOutcome::Failed(error) => {
                    bail!("keyring removal failed for `{name}`: {error}")
                }
                secret::ForgetKeyringOutcome::Removed => report.ensure_file_removed(&name),
            }
        }
        Action::List { json } => list(cfg, json),
        Action::Migrate { dry_run } => migrate(cfg, &config_path, dry_run),
        Action::Seal => {
            let adopted = secret::adopt_sidecarless_file_entries()?;
            if adopted > 0 {
                outln!("adopted {adopted} managed file secret(s) without an identity sidecar");
            }
            if adopted > 0 && !crate::secret_seal::enabled() {
                return Ok(());
            }
            let sealed = secret::seal_file_entries()?;
            outln!("sealed {sealed} managed file secret(s)");
            Ok(())
        }
        Action::Audit { json } => audit(cfg, json),
        Action::Ssh { action } => match action {
            SshAction::Rotate { account, dry_run } => ssh_rotate(cfg, account.as_deref(), dry_run),
        },
    }
}

/// Read a secret from stdin (never argv) and store it, printing the ref.
fn set(name: &str) -> Result<()> {
    let mut val = String::new();
    std::io::stdin()
        .read_to_string(&mut val)
        .map_err(|e| anyhow::anyhow!("read secret from stdin: {e}"))?;
    let val = val.trim();
    if val.is_empty() {
        bail!(
            "no secret on stdin — pipe the value in (e.g. `printf %s \"$TOKEN\" | thegn secret set {name}`)"
        );
    }
    let r = secret::store(name, val)?;
    // Print the REF, never the value.
    outln!("{r}");
    msg::info(&format!(
        "stored secret `{name}` — paste `{r}` into the config field"
    ));
    Ok(())
}

/// List configured refs: path, backend, presence. Never a value.
fn list(cfg: &Config, json: bool) -> Result<()> {
    let refs = secret_scan::secret_refs(cfg);
    if json {
        // The `--json` convention: one compact document via `emit_json`.
        return crate::cmd::emit_json(&ref_rows_json(&refs, &secret::present));
    }
    if refs.is_empty() {
        outln!("no secret refs configured");
        return Ok(());
    }
    for line in ref_rows_text(&refs, &secret::present) {
        outln!("{line}");
    }
    Ok(())
}

fn ref_rows_json(
    refs: &[secret_scan::SecretFieldRef],
    present: &dyn Fn(&SecretRef) -> bool,
) -> Vec<serde_json::Value> {
    refs.iter()
        .map(|field| {
            serde_json::json!({
                "path": field.path,
                "backend": field.reference.backend_kind(),
                "consumer": field.consumer,
                "name": field.reference.audit_name(),
                "present": present(&field.reference),
            })
        })
        .collect()
}

fn ref_rows_text(
    refs: &[secret_scan::SecretFieldRef],
    present: &dyn Fn(&SecretRef) -> bool,
) -> Vec<String> {
    refs.iter()
        .map(|field| {
            let present_word = if present(&field.reference) {
                "resolves"
            } else {
                "missing"
            };
            format!(
                "{:<48} {:<8} {:<10} {}",
                field.path,
                field.reference.backend_kind(),
                present_word,
                field.reference.audit_name()
            )
        })
        .collect()
}

/// Value-free audit view: configured refs plus the exact managed SSH key
/// fingerprint authorized on each recorded live instance.
fn audit(cfg: &Config, json: bool) -> Result<()> {
    let refs = secret_scan::secret_refs(cfg);
    let managed =
        thegn_core::managed_ssh::list().context("read complete managed SSH custody inventory")?;
    if json {
        let secret_rows = ref_rows_json(&refs, &secret::present);
        let key_rows: Vec<_> = managed
            .iter()
            .map(|record| {
                serde_json::json!({
                    "provider": &record.provider,
                    "account": &record.account,
                    "instance": &record.instance,
                    "key": record.key_path.file_name().and_then(|name| name.to_str()),
                    "fingerprint": &record.key_fingerprint,
                    "fingerprint_verified": thegn_core::managed_ssh::fingerprint_is_verified(&record.key_fingerprint),
                    "authorized_at": record.authorized_at,
                    "rotation_recovery": record.rotation_recovery.as_ref().map(|recovery| serde_json::json!({
                        "key": recovery.key_path.file_name().and_then(|name| name.to_str()),
                        "fingerprint": &recovery.key_fingerprint,
                        "fingerprint_verified": thegn_core::managed_ssh::fingerprint_is_verified(&recovery.key_fingerprint),
                        "authorized": recovery.authorized,
                        "verified": recovery.verified,
                        "retiring_started": recovery.retiring_started,
                        "retiring_completed": recovery.retiring_completed,
                    })),
                })
            })
            .collect();
        return crate::cmd::emit_json(&serde_json::json!({
            "secret_refs": secret_rows,
            "managed_ssh": key_rows,
        }));
    }
    list(cfg, false)?;
    if managed.is_empty() {
        outln!("managed ssh: no live authorization records");
    } else {
        outln!("managed ssh authorizations:");
        for record in managed {
            let fingerprint =
                thegn_core::managed_ssh::fingerprint_audit_label(&record.key_fingerprint);
            let recovery = record
                .rotation_recovery
                .as_ref()
                .map(|state| {
                    format!(
                        " recovery={}",
                        thegn_core::managed_ssh::fingerprint_audit_label(&state.key_fingerprint)
                    )
                })
                .unwrap_or_default();
            outln!(
                "  {:<12} {:<24} {:<24} {}{}",
                record.provider,
                record.account,
                record.instance,
                fingerprint,
                recovery,
            );
        }
    }
    Ok(())
}

/// Migrate plaintext literals into the store and rewrite the config fields.
fn migrate(cfg: &Config, config_path: &std::path::Path, dry_run: bool) -> Result<()> {
    let mut moved = 0usize;
    let mut embedded_mpd_host_remains = false;
    let mut skipped_plaintext = 0usize;

    moved += migrate_issue_tokens_tracking(
        cfg,
        config_path,
        dry_run,
        &mut skipped_plaintext,
        &mut |name: &str, value: &str| {
            // Issue tokens now resolve `keyring:` too (THE-72: the svc resolver in
            // `thegn_svc::issue::secret`, installed from `main.rs`/`run.rs`), so
            // `store` would also work here. Migration keeps writing a 0600 file:
            // it is the form that resolves on every box including a headless one
            // with no Secret Service, and changing what `migrate` emits is a
            // separate, opt-in decision — not a side effect of the resolver landing.
            secret::store_file(name, value)
        },
    )?;

    // GitLab CI token (bare = literal).
    {
        let r = SecretRef::parse(&cfg.ci.gitlab.token, BareAs::Literal);
        if r.is_literal() && r.is_configured() {
            if dry_run {
                outln!("would migrate ci.gitlab.token (plaintext -> 0600 file)");
                moved += 1;
            } else {
                let value = r.expose_literal().unwrap_or_default();
                // Same as issue tokens: resolved via expand_env_ref today.
                let new_ref = secret::store_file("ci-gitlab", value)?;
                config_write::set_key(config_path, "ci.gitlab.token", &new_ref)?;
                outln!("migrated ci.gitlab.token -> {new_ref}");
                moved += 1;
            }
        }
    }

    moved += migrate_calendar_tokens_tracking(
        cfg,
        config_path,
        dry_run,
        &mut skipped_plaintext,
        &mut |name: &str, value: &str| secret::store_file(name, value),
    )?;

    // MPD config password (bare = historical literal). The stable config key
    // remains unchanged so existing daemon credentials continue to work.
    if let Some(password) = cfg
        .media
        .mpd
        .password
        .as_ref()
        .filter(|password| password.is_literal() && password.secret_ref().is_configured())
        && let Some(value) = password.expose_literal()
    {
        if dry_run {
            outln!("would migrate media.mpd.password (plaintext -> 0600 file)");
            moved += 1;
        } else {
            let new_ref = secret::store_file("media-mpd", value)?;
            config_write::set_key(config_path, "media.mpd.password", &new_ref)?;
            outln!("migrated media.mpd.password -> {new_ref}");
            moved += 1;
        }
    }

    if let Ok(host) = std::env::var("MPD_HOST")
        && let Some(reference) = secret_scan::mpd_host_secret_ref(&host)
        && let Some(value) = reference.expose_literal()
    {
        let socket_uses_host_env = cfg.media.mpd.socket.trim().is_empty()
            || cfg.media.mpd.socket.trim() == "127.0.0.1:6600";
        if socket_uses_host_env && cfg.media.mpd.password.is_none() {
            embedded_mpd_host_remains = true;
            if dry_run {
                outln!(
                    "would migrate MPD_HOST embedded credential to media.mpd.password (plaintext -> 0600 file)"
                );
                moved += 1;
            } else {
                let new_ref = secret::store_file("media-mpd", value)?;
                config_write::set_key(config_path, "media.mpd.password", &new_ref)?;
                outln!("migrated MPD_HOST credential to media.mpd.password -> {new_ref}");
                moved += 1;
            }
        } else {
            embedded_mpd_host_remains = true;
        }
    }

    if embedded_mpd_host_remains {
        outln!(
            "MPD_HOST still contains an embedded plaintext password; remove the password@ prefix and keep only the host"
        );
    }

    if moved == 0 && skipped_plaintext == 0 {
        if !embedded_mpd_host_remains {
            outln!("no plaintext secrets to migrate — config is clean");
        }
    } else if moved == 0 {
        msg::info(&format!(
            concat!(
                "{skipped_plaintext} plaintext secret(s) were skipped; move them by hand ",
                "into the config layer that defines each account"
            ),
            skipped_plaintext = skipped_plaintext
        ));
    } else if dry_run {
        msg::info(&format!(
            "{moved} plaintext secret(s) would move; re-run without --dry-run to apply"
        ));
    } else {
        msg::info(&format!("migrated {moved} secret(s) into the store"));
    }
    Ok(())
}

/// Migrate plaintext issue-account tokens. Like calendar tokens, only an
/// account defined in `config_path` whose token there IS the effective one is
/// touched: an account from another config layer is skipped (the upsert would
/// otherwise append a stub `[[issues.issue_accounts]]` with just name + token,
/// shadowing the real account while the plaintext stays in the other layer).
#[cfg(test)]
fn migrate_issue_tokens(
    cfg: &Config,
    config_path: &std::path::Path,
    dry_run: bool,
    store: &mut dyn FnMut(&str, &str) -> Result<String>,
) -> Result<usize> {
    let mut skipped = 0;
    migrate_issue_tokens_tracking(cfg, config_path, dry_run, &mut skipped, store)
}

fn migrate_issue_tokens_tracking(
    cfg: &Config,
    config_path: &std::path::Path,
    dry_run: bool,
    skipped: &mut usize,
    store: &mut dyn FnMut(&str, &str) -> Result<String>,
) -> Result<usize> {
    let mut moved = 0;
    for acct in &cfg.issues.issue_accounts {
        let r = SecretRef::parse(&acct.token, BareAs::Literal);
        if !(r.is_literal() && r.is_configured()) {
            continue;
        }
        let path = format!("issues.issue_accounts[{}].token", acct.name);
        let (file_token, generation) =
            config_write::issue_account_token_snapshot(config_path, &acct.name)?;
        if !config_write::issue_account_matches_in_file(config_path, acct)? {
            outln!(
                "skipped {path}: this file does not define the effective account; \
                 move its token by hand"
            );
            *skipped += 1;
            continue;
        }
        if file_token.as_deref() != Some(acct.token.as_str()) {
            outln!(
                "skipped {path}: the token in {} is not the effective one; move it by hand",
                config_path.display()
            );
            *skipped += 1;
            continue;
        }
        if dry_run {
            outln!("would migrate {path} (plaintext -> 0600 file)");
            moved += 1;
            continue;
        }
        let new_ref = store(
            &format!("issue-{}", acct.name),
            r.expose_literal().unwrap_or_default(),
        )?;
        config_write::set_issue_account_token_fenced(
            config_path,
            &acct.name,
            &acct.token,
            &generation,
            &new_ref,
        )
        .with_context(|| format!("stored {new_ref} but could not rewrite {path}"))?;
        outln!("migrated {path} -> {new_ref}");
        moved += 1;
    }
    Ok(moved)
}

/// Migrate literal tokens for remote calendar accounts. The account must be
/// present in this file before anything is stored, because another config
/// layer may own the effective account definition.
#[cfg(test)]
fn migrate_calendar_tokens(
    cfg: &Config,
    config_path: &std::path::Path,
    dry_run: bool,
    store: &mut dyn FnMut(&str, &str) -> Result<String>,
) -> Result<usize> {
    let mut skipped = 0;
    migrate_calendar_tokens_tracking(cfg, config_path, dry_run, &mut skipped, store)
}

fn migrate_calendar_tokens_tracking(
    cfg: &Config,
    config_path: &std::path::Path,
    dry_run: bool,
    skipped: &mut usize,
    store: &mut dyn FnMut(&str, &str) -> Result<String>,
) -> Result<usize> {
    let mut moved = 0;
    for acct in &cfg.calendar.accounts {
        if !matches!(
            acct.provider,
            thegn_core::config::CalendarProviderKind::IcsUrl
                | thegn_core::config::CalendarProviderKind::CalDav
        ) {
            continue;
        }
        let reference = SecretRef::parse(&acct.token, BareAs::Literal);
        if !(reference.is_literal() && reference.is_configured()) {
            continue;
        }
        let path = format!("calendar.accounts[{}].token", acct.name);
        if !config_write::calendar_account_in_file(config_path, &acct.name)? {
            outln!(
                "skipped {path}: the account is not defined in {}; move its token by hand",
                config_path.display()
            );
            *skipped += 1;
            continue;
        }
        if config_write::calendar_account_token_in_file(config_path, &acct.name)?.as_deref()
            != Some(acct.token.as_str())
        {
            outln!(
                "skipped {path}: the token in {} is not the effective one; move it by hand",
                config_path.display()
            );
            *skipped += 1;
            continue;
        }
        if dry_run {
            outln!("would migrate {path} (plaintext -> 0600 file)");
            moved += 1;
            continue;
        }
        let new_ref = store(
            &format!("calendar-{}", acct.name),
            reference.expose_literal().unwrap_or_default(),
        )?;
        config_write::set_calendar_account_token(config_path, &acct.name, &new_ref)
            .with_context(|| format!("stored {new_ref} but could not rewrite {path}"))?;
        outln!("migrated {path} -> {new_ref}");
        moved += 1;
    }
    Ok(moved)
}

/// Rotate recorded managed SSH authorizations transactionally. Values and
/// private-key material never enter output or argv.
fn ssh_rotate(cfg: &Config, account: Option<&str>, dry_run: bool) -> Result<()> {
    let scope = cfg.credentials.ssh.managed_key_scope;
    outln!("managed_key_scope = {scope}");
    let summary = crate::managed_ssh_rotation::rotate(cfg, account, dry_run)?;
    if summary.dry_run {
        msg::info(&format!(
            "dry run: {} key scope(s), {} live authorization(s)",
            summary.scopes, summary.instances
        ));
    } else if summary.recovered > 0 {
        msg::info(&ssh_rotation_summary(&summary, account));
    } else {
        msg::info(&format!(
            "rotated {} key scope(s) across {} live authorization(s)",
            summary.scopes, summary.instances
        ));
    }
    Ok(())
}

fn ssh_rotation_summary(
    summary: &crate::managed_ssh_rotation::RotationSummary,
    account: Option<&str>,
) -> String {
    let rotated = summary.scopes - summary.recovered;
    let retry = match account {
        Some(account) => format!(
            "`thegn secret ssh rotate --account {}`",
            thegn_core::util::sh_quote(account)
        ),
        None => "`thegn secret ssh rotate`".to_string(),
    };
    let retry_scope_note = if rotated > 0 {
        format!(
            "retry processes all {} selected key scope(s) again, including the {} already rotated",
            summary.scopes, rotated
        )
    } else {
        format!(
            "retry processes the {} selected key scope(s) again to rotate the recovered scope(s)",
            summary.scopes
        )
    };
    format!(
        "settled {} interrupted rotation(s) without generating a new key; rotated {} of {} selected key scope(s); run {retry}; {retry_scope_note}",
        summary.recovered, rotated, summary.scopes
    )
}

#[cfg(test)]
mod tests {
    use super::{
        migrate_calendar_tokens, migrate_issue_tokens, ref_rows_json, ref_rows_text,
        ssh_rotation_summary,
    };
    use crate::managed_ssh_rotation::RotationSummary;
    use thegn_core::config::Config;
    use thegn_core::secret_scan;

    #[test]
    fn recovery_summary_retries_the_selected_account_and_names_its_scope() {
        let summary = RotationSummary {
            scopes: 2,
            instances: 3,
            recovered: 2,
            dry_run: false,
        };

        let message = ssh_rotation_summary(&summary, Some("account-a"));

        assert!(
            message.contains("settled 2 interrupted rotation(s)"),
            "{message}"
        );
        assert!(
            message.contains("rotated 0 of 2 selected key scope(s)"),
            "{message}"
        );
        assert!(
            message.contains("`thegn secret ssh rotate --account account-a`"),
            "{message}"
        );
        assert!(
            message.contains("to rotate the recovered scope(s)"),
            "{message}"
        );
    }

    #[test]
    fn mixed_recovery_summary_warns_retry_repeats_already_rotated_scopes() {
        let summary = RotationSummary {
            scopes: 3,
            instances: 5,
            recovered: 1,
            dry_run: false,
        };

        let message = ssh_rotation_summary(&summary, None);

        assert!(
            message.contains("rotated 2 of 3 selected key scope(s)"),
            "{message}"
        );
        assert!(
            message.contains(
                "`thegn secret ssh rotate`; retry processes all 3 selected key scope(s) again"
            ),
            "{message}"
        );
        assert!(
            message.contains("including the 2 already rotated"),
            "{message}"
        );
    }

    fn calendar_config_with_literal_and_env_tokens() -> Config {
        toml::from_str(
            "[[calendar.accounts]]\nname = \"work\"\nprovider = \"ics_url\"\nurl = \"https://example.test/work.ics\"\ntoken = \"cal-cli-sentinel-71aa\"\n\n[[calendar.accounts]]\nname = \"dav\"\nprovider = \"ics_url\"\ntoken = \"env:TG_B86_CAL_CLI\"\n",
        )
        .unwrap()
    }

    #[test]
    fn secret_list_rows_never_carry_a_calendar_literal_token() {
        let cfg = calendar_config_with_literal_and_env_tokens();
        let refs: Vec<_> = secret_scan::secret_refs(&cfg)
            .into_iter()
            .filter(|field| field.path.starts_with("calendar.accounts["))
            .collect();
        let json = ref_rows_json(&refs, &|_| true);
        let text = ref_rows_text(&refs, &|_| true).join("\n");

        assert!(
            json.iter()
                .all(|row| !row.to_string().contains("cal-cli-sentinel-71aa"))
        );
        assert!(!text.contains("cal-cli-sentinel-71aa"), "{text}");
        for path in [
            "calendar.accounts[work].token",
            "calendar.accounts[dav].token",
        ] {
            assert!(json.iter().any(|row| row["path"] == path), "{json:?}");
            assert!(text.contains(path), "{text}");
        }
        let work = json
            .iter()
            .find(|row| row["path"] == "calendar.accounts[work].token")
            .unwrap();
        let dav = json
            .iter()
            .find(|row| row["path"] == "calendar.accounts[dav].token")
            .unwrap();
        assert_eq!(work["consumer"], "calendar:work");
        assert_eq!(work["name"], "literal:***redacted***");
        assert_eq!(dav["name"], "env:TG_B86_CAL_CLI");
        assert!(text.contains("literal:***redacted***"), "{text}");
    }

    #[test]
    fn secret_list_rows_report_presence_from_the_probe() {
        let cfg = calendar_config_with_literal_and_env_tokens();
        let refs: Vec<_> = secret_scan::secret_refs(&cfg)
            .into_iter()
            .filter(|field| field.path.starts_with("calendar.accounts["))
            .collect();
        let json = ref_rows_json(&refs, &|reference| reference.backend_kind() == "env");
        let text = ref_rows_text(&refs, &|reference| reference.backend_kind() == "env");
        let work = json
            .iter()
            .find(|row| row["path"] == "calendar.accounts[work].token")
            .unwrap();
        let dav = json
            .iter()
            .find(|row| row["path"] == "calendar.accounts[dav].token")
            .unwrap();

        assert!(!work["present"].as_bool().unwrap(), "{work}");
        assert!(dav["present"].as_bool().unwrap(), "{dav}");
        assert!(
            text.iter().any(|line| {
                line.contains("calendar.accounts[work].token") && line.contains("missing")
            }),
            "{text:?}"
        );
        assert!(
            text.iter().any(|line| {
                line.contains("calendar.accounts[dav].token") && line.contains("resolves")
            }),
            "{text:?}"
        );
    }

    #[test]
    fn calendar_migrate_moves_a_literal_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let source = "[[calendar.accounts]]\nname = \"work\"\nprovider = \"ics_url\"\nurl = \"https://example.test/work.ics\"\ntoken = \"pasted\"\n";
        std::fs::write(&path, source).unwrap();
        let cfg: Config = toml::from_str(source).unwrap();
        let mut calls = Vec::new();
        let moved = migrate_calendar_tokens(&cfg, &path, false, &mut |name, value| {
            calls.push((name.to_string(), value.to_string()));
            Ok(format!("file:/fake/{name}"))
        })
        .unwrap();
        assert_eq!(moved, 1);
        assert_eq!(calls, [("calendar-work".to_string(), "pasted".to_string())]);
        let body = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&body).unwrap();
        assert_eq!(
            parsed["calendar"]["accounts"][0]["token"].as_str(),
            Some("file:/fake/calendar-work")
        );

        let updated: Config = toml::from_str(&body).unwrap();
        let second = migrate_calendar_tokens(&updated, &path, false, &mut |name, value| {
            calls.push((name.to_string(), value.to_string()));
            Ok(format!("file:/fake/{name}"))
        })
        .unwrap();
        assert_eq!(second, 0);
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn calendar_migrate_dry_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let source =
            "[[calendar.accounts]]\nname = \"work\"\nprovider = \"ics_url\"\ntoken = \"pasted\"\n";
        std::fs::write(&path, source).unwrap();
        let cfg: Config = toml::from_str(source).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut calls = Vec::new();
        let moved = migrate_calendar_tokens(&cfg, &path, true, &mut |name, value| {
            calls.push((name.to_string(), value.to_string()));
            Ok(format!("file:/fake/{name}"))
        })
        .unwrap();
        assert_eq!(moved, 1);
        assert!(calls.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn calendar_migrate_skips_an_account_outside_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let source = "[calendar]\n";
        std::fs::write(&path, source).unwrap();
        let cfg: Config = toml::from_str(
            "[[calendar.accounts]]\nname = \"work\"\nprovider = \"ics_url\"\ntoken = \"pasted\"\n",
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut calls = Vec::new();
        let moved = migrate_calendar_tokens(&cfg, &path, false, &mut |name, value| {
            calls.push((name.to_string(), value.to_string()));
            Ok(format!("file:/fake/{name}"))
        })
        .unwrap();
        assert_eq!(moved, 0);
        assert!(calls.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn calendar_migrate_skips_a_token_defined_in_another_layer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let source = "[[calendar.accounts]]\nname = \"work\"\nprovider = \"ics_url\"\ntoken = \"keyring:x\"\n";
        std::fs::write(&path, source).unwrap();
        let cfg: Config = toml::from_str(
            "[[calendar.accounts]]\nname = \"work\"\nprovider = \"ics_url\"\ntoken = \"pasted\"\n",
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut calls = Vec::new();
        let moved = migrate_calendar_tokens(&cfg, &path, false, &mut |name, value| {
            calls.push((name.to_string(), value.to_string()));
            Ok(format!("file:/fake/{name}"))
        })
        .unwrap();
        assert_eq!(moved, 0);
        assert!(calls.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    // --- issue-account tokens (THE-3308) ---

    const ISSUE_ACCT: &str = "[[issues.issue_accounts]]\nname = \"work\"\nprovider = \"linear\"\nteam_id = \"T1\"\ntoken = \"pasted\"\n";

    fn run_issue_migrate(cfg: &Config, path: &std::path::Path) -> (usize, Vec<(String, String)>) {
        let mut calls = Vec::new();
        let moved = migrate_issue_tokens(cfg, path, false, &mut |name, value| {
            calls.push((name.to_string(), value.to_string()));
            Ok(format!("file:/fake/{name}"))
        })
        .unwrap();
        (moved, calls)
    }

    #[test]
    fn issue_migrate_rewrites_the_account_in_this_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, ISSUE_ACCT).unwrap();
        let cfg: Config = toml::from_str(ISSUE_ACCT).unwrap();
        let (moved, calls) = run_issue_migrate(&cfg, &path);
        assert_eq!(moved, 1);
        assert_eq!(calls, [("issue-work".to_string(), "pasted".to_string())]);
        let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let accts = parsed["issues"]["issue_accounts"].as_array().unwrap();
        assert_eq!(accts.len(), 1, "updated in place, not appended");
        assert_eq!(accts[0]["token"].as_str(), Some("file:/fake/issue-work"));
        assert_eq!(accts[0]["team_id"].as_str(), Some("T1"));
    }

    #[test]
    fn issue_migrate_skips_an_account_outside_the_file() {
        // The account lives in another layer: before the fix migrate stored the
        // secret and appended a name+token stub to this file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[issues]\n").unwrap();
        let cfg: Config = toml::from_str(ISSUE_ACCT).unwrap();
        let before = std::fs::read(&path).unwrap();
        let (moved, calls) = run_issue_migrate(&cfg, &path);
        assert_eq!(moved, 0);
        assert!(calls.is_empty(), "no secret stored for a skipped account");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn issue_migration_counts_skipped_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[issues]\n").unwrap();
        let cfg: Config = toml::from_str(ISSUE_ACCT).unwrap();
        let mut skipped = 0;
        let moved = super::migrate_issue_tokens_tracking(
            &cfg,
            &path,
            false,
            &mut skipped,
            &mut |_name, _value| Ok("file:/unused".into()),
        )
        .unwrap();
        assert_eq!(moved, 0);
        assert_eq!(skipped, 1);
    }

    #[test]
    fn issue_migrate_skips_a_token_defined_in_another_layer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let source = "[[issues.issue_accounts]]\nname = \"work\"\nprovider = \"linear\"\ntoken = \"keyring:x\"\n";
        std::fs::write(&path, source).unwrap();
        let cfg: Config = toml::from_str(ISSUE_ACCT).unwrap();
        let before = std::fs::read(&path).unwrap();
        let (moved, calls) = run_issue_migrate(&cfg, &path);
        assert_eq!(moved, 0);
        assert!(calls.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn issue_migrate_skips_same_name_and_token_with_different_team_layer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let base = ISSUE_ACCT.replace("team_id = \"T1\"", "team_id = \"T2\"");
        std::fs::write(&path, &base).unwrap();
        let effective: Config = toml::from_str(ISSUE_ACCT).unwrap();
        let before = std::fs::read(&path).unwrap();
        let (moved, calls) = run_issue_migrate(&effective, &path);
        assert_eq!(moved, 0);
        assert!(calls.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn issue_migrate_fence_preserves_edit_made_during_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, ISSUE_ACCT).unwrap();
        let cfg: Config = toml::from_str(ISSUE_ACCT).unwrap();
        let edited = ISSUE_ACCT.replace("token = \"pasted\"", "token = \"new-token\"");
        let result = migrate_issue_tokens(&cfg, &path, false, &mut |_name, _value| {
            std::fs::write(&path, &edited)?;
            Ok("file:/fake/issue-work".into())
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
    }
}
