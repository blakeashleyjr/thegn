//! The value-free secret audit trail (THE-66).
//!
//! Every broker resolution emits one structured event on target
//! `thegn::secret::audit` carrying **who** asked (a static consumer tag), for
//! **which** ref (its value-free [`audit_name`](crate::secretref::SecretRef::audit_name)),
//! from **which** backend, and the **outcome** — never the secret value. A leak
//! investigation replays these; `thegn secret audit` and `thegn doctor` read
//! the same presence pass.
//!
//! Free when off: with no tracing subscriber installed the event is not
//! constructed past the cheap fields (house instrumentation rule), and
//! resolution already runs off the render loop, so this adds no wake source.

use crate::secretref::SecretRef;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, mpsc::SyncSender};

static PERSISTENCE_SINK: OnceLock<SyncSender<crate::db_credentials::CredentialAuditRow>> =
    OnceLock::new();

/// Set once this process has warned about a dropped audit row.
static DROP_WARNED: AtomicBool = AtomicBool::new(false);

/// True only for the first dropped row, so a dead or full sink warns once
/// instead of once per resolution.
fn should_warn_drop(warned: &AtomicBool) -> bool {
    !warned.swap(true, Ordering::Relaxed)
}

/// Install the optional bounded audit queue. Producers use `try_send`, so
/// credential resolution never waits for SQLite or queue capacity.
pub fn install_persistence_sink(
    sender: SyncSender<crate::db_credentials::CredentialAuditRow>,
) -> bool {
    PERSISTENCE_SINK.set(sender).is_ok()
}

/// What happened when a ref was resolved. Names an outcome class, never a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretOutcome {
    /// The value was found and returned.
    Resolved,
    /// The ref names nothing set (unset var, absent keyring entry, missing file).
    Missing,
    /// A backend was present but refused (locked keychain).
    Denied,
    /// No usable backend of the ref's kind here (headless, no Secret Service).
    Unavailable,
    /// A keyring operation exceeded its deadline and may still be running.
    OutcomeUnknown,
}

impl SecretOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            SecretOutcome::Resolved => "resolved",
            SecretOutcome::Missing => "missing",
            SecretOutcome::Denied => "denied",
            SecretOutcome::Unavailable => "unavailable",
            SecretOutcome::OutcomeUnknown => "outcome_unknown",
        }
    }
    /// Whether the ref produced a usable value.
    pub fn ok(self) -> bool {
        self == SecretOutcome::Resolved
    }
}

/// One audit record. Every field is value-free by construction: `ref_name` is
/// [`SecretRef::audit_name`] (a literal is redacted there), `backend` is a kind
/// string, `consumer` is a component tag.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SecretAudit {
    /// The value-free ref name (`keyring:work-linear`, `env:FLY_API_TOKEN`,
    /// `literal:***redacted***`).
    pub ref_name: String,
    /// The backend kind that answered (`keyring`/`file`/`env`/`literal`).
    pub backend: &'static str,
    /// The component that asked (`provider:fly`, `issues:linear`, `snapshot`,
    /// `mcp:<upstream>`, `agent_task`, …).
    pub consumer: String,
    /// What happened.
    pub outcome: SecretOutcome,
}

impl SecretAudit {
    /// Build a record for a resolution of `r` by `consumer` with `outcome`.
    pub fn new(r: &SecretRef, consumer: impl Into<String>, outcome: SecretOutcome) -> Self {
        SecretAudit {
            ref_name: r.audit_name(),
            backend: match r.backend_kind() {
                // Interned to `&'static str` for the tracing field.
                "keyring" => "keyring",
                "file" => "file",
                "env" => "env",
                _ => "literal",
            },
            consumer: consumer.into(),
            outcome,
        }
    }

    /// Emit the structured tracing event. A no-op cost when no subscriber is
    /// installed. Values never appear — the fields are all value-free.
    pub fn record(&self) {
        tracing::event!(
            target: "thegn::secret::audit",
            tracing::Level::DEBUG,
            ref_name = %self.ref_name,
            backend = self.backend,
            consumer = %self.consumer,
            outcome = self.outcome.as_str(),
            "secret resolve",
        );
        if let Some(sender) = PERSISTENCE_SINK.get() {
            self.persist(sender, &DROP_WARNED);
        }
    }

    /// Queue the durable row without blocking; a failed send warns once per
    /// `warned` latch.
    fn persist(
        &self,
        sender: &SyncSender<crate::db_credentials::CredentialAuditRow>,
        warned: &AtomicBool,
    ) {
        let row = crate::db_credentials::CredentialAuditRow {
            at: crate::util::now(),
            actor: self.consumer.clone(),
            action: "resolve".into(),
            credential_id: Some(self.ref_name.clone()),
            worktree: None,
            sandbox: None,
            outcome: self.outcome.as_str().into(),
        };
        if sender.try_send(row).is_err() && should_warn_drop(warned) {
            tracing::warn!(
                target: "thegn::secret::audit",
                "credential audit sink unavailable or full; dropping audit rows (logged once)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secretref::BareAs;

    const SENTINEL: &str = "FAKE_TOKEN_SENTINEL_0xC0FFEE";

    #[test]
    fn outcome_strings_and_ok() {
        assert!(SecretOutcome::Resolved.ok());
        assert!(!SecretOutcome::Missing.ok());
        assert_eq!(SecretOutcome::Unavailable.as_str(), "unavailable");
        assert_eq!(SecretOutcome::OutcomeUnknown.as_str(), "outcome_unknown");
    }

    #[test]
    fn drop_warning_fires_once() {
        let warned = AtomicBool::new(false);
        assert!(should_warn_drop(&warned));
        assert!(!should_warn_drop(&warned));
        assert!(!should_warn_drop(&warned));
    }

    #[test]
    fn rejected_audit_rows_emit_exactly_one_warning() {
        #[derive(Clone)]
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let r = SecretRef::parse("keyring:work-linear", BareAs::EnvName);
        let audit = SecretAudit::new(&r, "issues:linear", SecretOutcome::Resolved);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        drop(receiver);
        let warned = AtomicBool::new(false);

        let capture = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .without_time()
            .with_ansi(false)
            .with_writer(move || Capture(writer.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..3 {
                audit.persist(&sender, &warned);
            }
        });

        let log = String::from_utf8(capture.lock().unwrap().clone()).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("dropping audit rows"), "{log}");
    }

    #[test]
    fn audit_names_a_keyring_ref_faithfully() {
        let r = SecretRef::parse("keyring:work-linear", BareAs::EnvName);
        let a = SecretAudit::new(&r, "issues:linear", SecretOutcome::Resolved);
        assert_eq!(a.ref_name, "keyring:work-linear");
        assert_eq!(a.backend, "keyring");
        assert_eq!(a.consumer, "issues:linear");
    }

    /// The enforced-not-promised redaction guarantee: a literal secret's value
    /// appears in NO rendering of the audit event — not Debug, not the JSON
    /// serialization (the optional sink), not the constructed fields.
    #[test]
    fn a_literal_secret_never_appears_in_any_audit_rendering() {
        let r = SecretRef::parse(SENTINEL, BareAs::Literal);
        let a = SecretAudit::new(&r, "issues:linear", SecretOutcome::Resolved);

        let dbg = format!("{a:?}");
        assert!(!dbg.contains(SENTINEL), "leaked via Debug: {dbg}");

        let json = serde_json::to_string(&a).unwrap();
        assert!(!json.contains(SENTINEL), "leaked via serde: {json}");

        assert!(
            !a.ref_name.contains(SENTINEL),
            "leaked via ref_name: {}",
            a.ref_name
        );
        assert_eq!(a.backend, "literal");
    }

    #[test]
    fn audit_rows_redact_every_secret_test_corpus_value() {
        for credential in crate::secret_test_corpus::CREDENTIALS {
            let reference = SecretRef::parse(credential.value, BareAs::Literal);
            let audit = SecretAudit::new(&reference, "fixture", SecretOutcome::Resolved);
            let encoded = serde_json::to_string(&audit).unwrap();
            assert!(
                !encoded.contains(credential.value),
                "audit row leaked {}",
                credential.name
            );
            assert!(!format!("{audit:?}").contains(credential.value));
        }
    }
}
