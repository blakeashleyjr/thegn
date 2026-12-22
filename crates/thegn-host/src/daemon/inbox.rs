//! The push command inbox — the daemon-hosted inbound command surface.
//!
//! **Hard-off by default.** When `[notifications.push.inbox] enabled = true`
//! (and only then), the daemon subscribes to the configured command topic,
//! feeds each raw message through the pure `thegn_core::push_inbox::evaluate`
//! (HMAC → freshness → replay → `allow ∩ scopes ∩ unconditional-admin-deny`),
//! and runs an accepted envelope through the **same** control-API dispatch
//! (`thegn_svc::control::http::dispatch_local`) — one capability catalog, never
//! a second policy table, never a shell.
//!
//! The subscriber survives UI detach because it lives here (the daemon), not in
//! the compositor: a phone command must not require an attached UI. When
//! `[daemon] enabled = false` there is no daemon, so there is no inbox — doctor
//! says so.
//!
//! Security posture (see the change's design + `thegn_core::push_inbox`):
//! - The secret is a SecretRef, resolved once at start; a shape/resolution
//!   failure refuses to start the inbox and names the fix.
//! - Every message is MAC-verified before the replay cache is touched.
//! - A per-minute execution cap bounds command throughput even for valid
//!   messages; replies are truncated so a listing can't exfiltrate unbounded
//!   state.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::{Notify, mpsc};

use thegn_core::config::{Config, PushKind};
use thegn_core::config_push::PushSinkConfig;
use thegn_core::push_inbox::{self, Counters, Outcome, RateLimiter, ReplayGuard};
use thegn_core::store::ControlStore;
use thegn_svc::control::PushedNote;
use thegn_svc::control::http::{ControlState, dispatch_local};
use thegn_svc::control::routes::build_call;
use thegn_svc::push::{PushMessage, PushProvider, subscriber::NtfySubscriber};

use super::service::{DaemonService, SharedDb};

/// Commands actually executed per minute (excess valid commands are dropped
/// with a counter — DoS bound on a stolen topic+secret).
const MAX_EXEC_PER_MINUTE: u32 = 30;
/// Backlog of raw messages buffered between the subscriber and the executor.
const RAW_BUFFER: usize = 256;

/// Build the explicit reply sink from the inbox's ntfy server/token and reply
/// topic. Named outbound sinks are ignored so a reply never goes to a
/// different chat audience.
fn reply_sink(push: &thegn_core::config::PushConfig, reply_topic: &str) -> PushSinkConfig {
    PushSinkConfig {
        name: "inbox-reply".into(),
        kind: PushKind::Ntfy,
        server: push.server.clone(),
        topic: reply_topic.trim().to_string(),
        token: push.token.clone(),
        ..PushSinkConfig::default()
    }
}

/// Start the command inbox if (and only if) it is enabled and validly
/// configured. A no-op — with a logged reason — otherwise. Spawns two daemon
/// tasks (the SSE-style subscriber and the executor) that stop on `shutdown`.
pub fn spawn(
    cfg: &Config,
    svc: Arc<DaemonService>,
    db: SharedDb,
    shutdown: tokio_util::sync::CancellationToken,
    server_label: String,
) {
    let push = &cfg.notifications.push;
    let inbox = &push.inbox;
    // Hard-off default: absent or disabled ⇒ no subscription exists at all.
    if !inbox.enabled {
        return;
    }
    // Enabling demands a SecretRef secret, a non-empty allow list, and known
    // non-admin capabilities. A failure refuses to start and names the fix.
    if let Some(reason) = inbox.startup_block_reason() {
        tracing::error!(target: "thegn::push", "push command inbox NOT started: {reason}");
        return;
    }
    let Some(secret) = inbox.resolved_secret() else {
        tracing::error!(
            target: "thegn::push",
            "push command inbox NOT started: inbox_secret did not resolve"
        );
        return;
    };
    let allow = inbox.allow_set();
    let ceiling = inbox.ceiling();
    let allow_count = allow.len();

    // The inbox rides the same server (and token) as outbound push; its topic is
    // separate.
    let subscriber = NtfySubscriber::new(&push.server, &inbox.topic, push.resolved_token());

    // Optional reply publisher, always targeting the explicit inbox reply
    // topic on the outbound ntfy server/token, never a named outbound sink.
    let reply_provider: Option<Box<dyn PushProvider>> = if inbox.reply_topic.trim().is_empty() {
        None
    } else {
        let sink = reply_sink(push, &inbox.reply_topic);
        thegn_svc::push::provider_for_sink(&sink)
    };

    let state = ControlState {
        api: svc.clone(),
        store: db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: shutdown.clone(),
        // The inbox IS the authenticator: HMAC + freshness + replay + the
        // `allow ∩ scopes ∩ admin-deny` admission all ran in `evaluate` before a
        // message reaches dispatch. `local_admin` therefore only satisfies the
        // in-process handler's transport-auth — it grants no policy the
        // admission didn't already permit.
        local_admin: true,
        daemon_euid: thegn_svc::ipc::effective_uid(),
        require_approval: false,
        server_label,
        // Not an HTTP server: the inbox dispatches in-process, so there is no
        // browser origin to allow (same as the other non-HTTP ControlStates).
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        input_idempotency: Default::default(),
        lead_listener: false,
        // Implicit admin, never a Lead token: nothing to slide.
        lead_token_ttl_secs: 0,
        device_token_idle_secs: 0,
        device_token_max_secs: 0,
    };

    let (raw_tx, raw_rx) = mpsc::channel::<String>(RAW_BUFFER);
    let sub_shutdown = Arc::new(Notify::new());
    let subscriber_shutdown = sub_shutdown.clone();
    let inbox_shutdown = shutdown.clone();
    tokio::spawn(async move {
        inbox_shutdown.cancelled().await;
        // The subscriber API is owned by the service crate and still accepts
        // Notify; notify_one retains a permit if its next wait is not polled yet.
        subscriber_shutdown.notify_one();
    });
    tokio::spawn(async move {
        subscriber.run(raw_tx, sub_shutdown).await;
    });
    tokio::spawn(execute_loop(
        raw_rx,
        secret,
        allow,
        ceiling,
        state,
        reply_provider,
        shutdown,
    ));

    tracing::info!(
        target: "thegn::push",
        topic = %inbox.topic,
        allowed = allow_count,
        "push command inbox listening"
    );
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
async fn execute_loop(
    mut rx: mpsc::Receiver<String>,
    secret: String,
    allow: std::collections::BTreeSet<String>,
    ceiling: thegn_core::control::ScopeSet,
    state: ControlState,
    reply: Option<Box<dyn PushProvider>>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let mut replay = ReplayGuard::default_guard();
    let mut counters = Counters::default();
    let mut limiter = RateLimiter::per_minute(MAX_EXEC_PER_MINUTE);

    loop {
        let raw = tokio::select! {
            _ = shutdown.cancelled() => break,
            msg = rx.recv() => match msg {
                Some(m) => m,
                None => break, // subscriber gone
            },
        };
        let now = now_secs();
        let outcome =
            push_inbox::evaluate(&raw, secret.as_bytes(), &allow, ceiling, now, &mut replay);
        counters.record(&outcome);

        let acc = match outcome {
            Outcome::Accepted(a) => a,
            Outcome::Rejected(reason) => {
                tracing::warn!(
                    target: "thegn::push",
                    reason = reason.as_str(),
                    "inbox message rejected"
                );
                continue;
            }
        };

        // Per-minute execution cap: bound throughput even for valid commands.
        if !limiter.allow(now) {
            counters.rate_limited += 1;
            tracing::warn!(target: "thegn::push", cap = %acc.cap, "inbox execution rate cap hit — dropped");
            continue;
        }

        // Dispatch through the SAME control router the API serves, as an
        // ADMITTED caller (never the local owner): see `execute_admitted`.
        let (status, result) = match execute_admitted(&state, &acc).await {
            Ok(done) => done,
            Err(e) => {
                tracing::warn!(target: "thegn::push", cap = %acc.cap, error = %e, "inbox dispatch build failed");
                continue;
            }
        };
        tracing::info!(
            target: "thegn::push",
            cap = %acc.cap,
            status = status.as_u16(),
            "inbox command executed"
        );

        // Audit: surface the execution in the notification inbox (best-effort),
        // so a phone-initiated command is visible on the desktop too.
        record_audit(&state, &acc.cap, status.is_success()).await;

        // Truncated reply, if a reply topic is configured.
        if let Some(rp) = &reply {
            let reply_body = if status.is_success() {
                push_inbox::build_reply(&acc.id, Ok(&result), push_inbox::REPLY_CAP_BYTES)
            } else {
                let err = result
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("command failed")
                    .to_string();
                push_inbox::build_reply(&acc.id, Err(&err), push_inbox::REPLY_CAP_BYTES)
            };
            publish_reply(rp.as_ref(), reply_body).await;
        }
    }

    tracing::info!(
        target: "thegn::push",
        accepted = counters.accepted,
        rejected = counters.rejected_total(),
        rate_limited = counters.rate_limited,
        "push command inbox stopped"
    );
}

/// Run one admitted envelope through the control router. This is the ONLY
/// place the inbox dispatches, and it dispatches with `dispatch_local`: the
/// envelope came from a REMOTE sender, so the handlers must see
/// `AuthCtx::admitted` (the one capability, at its scope, no user-level
/// topics, never the whole report). `dispatch_owner` is the local owner's own
/// handle and must never be used here; `inbox_dispatch_is_admitted_only` pins
/// that, and so does the `control-locality` ratchet. The catalog id →
/// (method, path, body) mapping is the shared `build_call` spine.
pub(super) async fn execute_admitted(
    state: &ControlState,
    acc: &push_inbox::Accepted,
) -> Result<(axum::http::StatusCode, Value), String> {
    let params = acc.params.as_object().cloned().unwrap_or_default();
    let (method, path, body) = build_call(&acc.cap, params)?;
    Ok(dispatch_local(state.clone(), &acc.cap, method, &path, body).await)
}

/// Record a phone-initiated command in the notification inbox for auditability.
/// Best-effort: a failure here must never disrupt the inbox.
async fn record_audit(state: &ControlState, cap: &str, ok: bool) {
    let note = PushedNote {
        title: format!(
            "phone command: {cap} ({})",
            if ok { "ok" } else { "failed" }
        ),
        body: String::new(),
        urgency: None,
        source: Some("push_inbox".into()),
        kind: None,
        worktree: None,
        automation_origin: None,
    };
    // best-effort: the audit row is a nicety, not the command's success path.
    let _ = state.api.notify_push(note).await;
}

/// Publish a (already-truncated) reply body to the reply topic. Best-effort.
async fn publish_reply(provider: &dyn PushProvider, body: String) {
    let msg = PushMessage {
        title: "thegn reply".into(),
        body,
        priority: thegn_core::notification::Priority::Notice,
        tags: vec!["reply".into()],
    };
    // best-effort: a failed reply publish never affects command execution.
    let _ = provider.publish(&msg).await;
}

#[cfg(test)]
mod tests {
    /// The production text of this file, without this test module.
    fn production() -> &'static str {
        include_str!("inbox.rs")
            .split_once("\n#[cfg(test)]")
            .expect("a test module follows the production code")
            .0
    }

    /// The inbox runs a remote sender's envelope: it dispatches as an admitted
    /// caller through `execute_admitted` and never as the local owner. A
    /// refactor that reads `dispatch_owner` as "the daemon's own call" would
    /// turn every HMAC-valid envelope back into the owner.
    #[test]
    fn inbox_dispatch_is_admitted_only() {
        let code: String = production()
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("dispatch_owner"),
            "the push inbox must never dispatch as the local owner"
        );
        assert_eq!(
            code.matches("dispatch_local(").count(),
            1,
            "exactly one dispatch site, inside execute_admitted"
        );
        let helper = code
            .split_once("async fn execute_admitted")
            .expect("execute_admitted exists")
            .1;
        assert!(helper.contains("dispatch_local("));
        assert!(
            code.contains("execute_admitted(&state, &acc)"),
            "the executor loop must dispatch through execute_admitted"
        );
    }

    #[test]
    fn reply_sink_uses_explicit_inbox_target_not_named_sinks() {
        use super::reply_sink;
        use thegn_core::config::PushConfig;
        use thegn_core::config_push::PushSinkConfig;
        use thegn_svc::push::{PushProvider, provider_for_sink};

        let named = PushConfig {
            kind: thegn_core::config::PushKind::Ntfy,
            server: "https://ntfy.example".into(),
            topic: "outbound".into(),
            sinks: vec![PushSinkConfig {
                name: "slack".into(),
                kind: thegn_core::config::PushKind::Slack,
                url: "env:UNSET_SLACK_REPLY_TEST".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let sink = reply_sink(&named, "inbox-replies");
        assert_eq!(sink.kind, thegn_core::config::PushKind::Ntfy);
        assert_eq!(sink.server, "https://ntfy.example");
        assert_eq!(sink.topic, "inbox-replies");
        assert_eq!(sink.token, named.token);
        let provider = provider_for_sink(&sink).expect("public reply topic builds ntfy provider");
        assert_eq!(provider.kind(), thegn_core::config::PushKind::Ntfy);

        let legacy = PushConfig {
            kind: thegn_core::config::PushKind::Ntfy,
            server: "https://ntfy.example".into(),
            topic: "outbound".into(),
            ..Default::default()
        };
        let legacy_sink = reply_sink(&legacy, "inbox-replies");
        assert_eq!(legacy_sink.kind, thegn_core::config::PushKind::Ntfy);
        assert_eq!(legacy_sink.server, "https://ntfy.example");
        assert_eq!(legacy_sink.topic, "inbox-replies");
        assert_eq!(legacy_sink.token, legacy.token);
    }
}
