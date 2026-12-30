//! Local, value-free projection of configured credentials and their audit log.

use anyhow::{Result, bail};
use serde::Serialize;
use thegn_core::{config::Config, db::Db, secret_scan, util};

/// Start the best-effort writer for value-free credential audit rows.
///
/// The writer opens the database for its first row, not at startup: opening
/// creates and prunes it, which a preview, a dry run or a command refused by
/// its configuration must not do.
#[allow(dead_code)]
pub(crate) fn install_credential_audit_sink() {
    debug_assert!(
        crate::secret_seal::installed(),
        "credential audit writer must start after the seal key source is installed"
    );
    let (sender, receiver) = std::sync::mpsc::sync_channel(512);
    if !thegn_core::secret_audit::install_persistence_sink(sender) {
        return;
    }
    let result = thegn_core::thread_name::try_spawn_named("thegn-cred-aud", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let Ok(first) = receiver.recv() else {
            return;
        };
        let db = match Db::open() {
            Ok(db) => db,
            Err(error) => {
                tracing::debug!(%error, "credential audit DB unavailable");
                return;
            }
        };
        for row in std::iter::once(first).chain(receiver) {
            if let Err(error) = db.record_credential_audit(&row) {
                tracing::warn!(%error, "could not persist credential audit row");
            }
        }
    });
    if let Err(error) = result {
        tracing::warn!(%error, "could not start credential audit writer");
    }
}

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List configured credential references with location and consumer.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one credential by config path or consumer name.
    Show {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Show value-free credential audit events from the last day by default.
    Audit {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        since: Option<String>,
    },
}

impl Default for Action {
    fn default() -> Self {
        Self::List { json: false }
    }
}

#[derive(Debug, Serialize)]
struct CredentialRow {
    name: String,
    kind: String,
    #[serde(rename = "where")]
    where_: String,
    used_by: String,
    health: &'static str,
}

fn rows(cfg: &Config) -> Vec<CredentialRow> {
    let mut rows: Vec<_> = secret_scan::secret_refs(cfg)
        .into_iter()
        .map(|field| CredentialRow {
            name: field.path,
            kind: field.reference.backend_kind().to_string(),
            where_: field.reference.audit_name(),
            used_by: field.consumer,
            health: "unknown",
        })
        .collect();
    for account in &cfg.accounts {
        rows.push(CredentialRow {
            name: format!("accounts[{}]", account.name),
            kind: format!("{} login", account.provider),
            where_: account
                .dir
                .as_deref()
                .unwrap_or("managed account home")
                .to_string(),
            used_by: format!("coding agent account {}", account.name),
            health: "unknown",
        });
    }
    for (env_name, env) in &cfg.env {
        for (agent, path) in &env.provider.login_homes {
            rows.push(CredentialRow {
                name: format!("env.{env_name}.provider.login_homes.{agent}"),
                kind: format!("{agent} login home"),
                where_: path.clone(),
                used_by: format!("env {env_name} coding agent {agent}"),
                health: "unknown",
            });
        }
        for grant in &env.provider.native_pane_credential_grants {
            rows.push(CredentialRow {
                name: format!("env.{env_name}.provider.native_pane_credential_grants"),
                kind: "native-pane grant".into(),
                where_: format!("provider:{} account:{}", grant.provider, grant.account),
                used_by: format!("env {env_name} categories {:?}", grant.categories),
                health: "configured",
            });
        }
    }
    rows
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::List { json } => {
            let rows = rows(cfg);
            if json {
                crate::cmd::emit_json(&rows)
            } else if rows.is_empty() {
                thegn_core::outln!("no configured credentials");
                Ok(())
            } else {
                thegn_core::outln!("NAME  KIND  WHERE  USED BY  HEALTH");
                for row in rows {
                    thegn_core::outln!(
                        "{}  {}  {}  {}  {}",
                        terminal_safe(&row.name),
                        terminal_safe(&row.kind),
                        terminal_safe(&row.where_),
                        terminal_safe(&row.used_by),
                        row.health
                    );
                }
                Ok(())
            }
        }
        Action::Show { name, json } => {
            let found: Vec<_> = rows(cfg)
                .into_iter()
                .filter(|row| row.name == name || row.used_by == name)
                .collect();
            if found.is_empty() {
                return Err(crate::cmd::NotFound(format!("credential {name}")).into());
            }
            if json {
                crate::cmd::emit_json(&found)
            } else {
                for row in found {
                    thegn_core::outln!(
                        "{}: {} at {}; used by {}; {}",
                        terminal_safe(&row.name),
                        terminal_safe(&row.kind),
                        terminal_safe(&row.where_),
                        terminal_safe(&row.used_by),
                        row.health
                    );
                }
                Ok(())
            }
        }
        Action::Audit { json, since } => {
            let span = parse_since(since.as_deref())?;
            let db = Db::open()?;
            let events = db.credential_audit(util::now().saturating_sub(span), 1000)?;
            if json {
                crate::cmd::emit_json(&events)
            } else if events.is_empty() {
                thegn_core::outln!("no credential audit events in the selected period");
                Ok(())
            } else {
                for event in events {
                    thegn_core::outln!(
                        "{}  {}  {}  {}  {}",
                        event.at,
                        terminal_safe(&event.actor),
                        terminal_safe(&event.action),
                        terminal_safe(event.credential_id.as_deref().unwrap_or("-")),
                        terminal_safe(&event.outcome)
                    );
                }
                Ok(())
            }
        }
    }
}

fn terminal_safe(text: &str) -> String {
    text.chars().flat_map(char::escape_debug).collect()
}

fn parse_since(value: Option<&str>) -> Result<i64> {
    let Some(value) = value else {
        return Ok(24 * 60 * 60);
    };
    let (digits, unit) = ["m", "h", "d"]
        .into_iter()
        .find_map(|unit| value.strip_suffix(unit).map(|digits| (digits, unit)))
        .ok_or_else(|| anyhow::anyhow!("--since must use m, h, or d (for example 1d)"))?;
    let amount: i64 = digits
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid --since value: {value}"))?;
    if amount <= 0 {
        bail!("--since must be greater than zero");
    }
    let multiplier = match unit {
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => bail!("--since must use m, h, or d (for example 1d)"),
    };
    Ok(amount.saturating_mul(multiplier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_literal_rows_use_redacted_location_names() {
        let cfg: Config = toml::from_str(
            "[[issues.issue_accounts]]\nname='sample'\nprovider='linear'\ntoken='fixture-secret-value'\n",
        )
        .unwrap();
        let serialized = format!("{}", serde_json::to_value(rows(&cfg)).unwrap());
        assert!(!serialized.contains("fixture-secret-value"));
        assert!(serialized.contains("literal:"));
    }

    #[test]
    fn inventory_health_is_unknown_without_resolving_values() {
        let cfg: Config = toml::from_str(
            "[env.remote.provider]\nprovider='sprites'\napi_key_env='env:UNAVAILABLE_CREDENTIAL_TEST'\nlogin_homes={claude='/accounts/claude'}\n",
        )
        .unwrap();
        let rows = rows(&cfg);
        assert!(rows.iter().any(|row| {
            row.name == "env.remote.provider.api_key_env" && row.health == "unknown"
        }));
        assert!(rows.iter().any(|row| {
            row.name == "env.remote.provider.login_homes.claude" && row.where_ == "/accounts/claude"
        }));
    }

    #[test]
    fn terminal_safe_metadata_escapes_controls() {
        assert_eq!(terminal_safe("bad\u{1b}[2J\nname"), "bad\\u{1b}[2J\\nname");
    }

    #[test]
    fn since_parser_accepts_documented_units_and_rejects_invalid_values() {
        assert_eq!(parse_since(Some("2h")).unwrap(), 7200);
        assert!(parse_since(Some("1w")).is_err());
        assert!(parse_since(Some("-1d")).is_err());
    }
}
