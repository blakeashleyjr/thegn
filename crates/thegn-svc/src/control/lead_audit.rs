//! Records each audited Lead control call for `thegn lead log`.
//!
//! One call can pass several audit points: the transport's `ok`, then the
//! daemon's own refusal. [`middleware`] therefore keeps only the last audit
//! record of a request and submits one [`NewLeadEvent`] once the reply is
//! known, so a call that was admitted and then refused or failed is never
//! logged as done. Reads that succeed are not audited and leave no row.
//!
//! Submission is best effort and never fails a request: the daemon installs a
//! non-blocking [`Sink`].

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use axum::{
    body::{Body, Bytes, HttpBody as _, to_bytes},
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::Response,
};
use serde_json::Value;
use thegn_core::control::Verb;
use thegn_core::control_audit::{AuditOutcome, AuditRecord};
use thegn_core::lead_events;
use thegn_core::store::NewLeadEvent;

use super::{ControlErrorCode, http, http::ControlState};

/// Largest request body kept for its (redacted) arguments.
// mechanism: bounds the memory one logged call may buffer
const MAX_ARGS_BODY: u64 = 256 * 1024;
/// Largest error reply read back for its message.
// mechanism: error replies are short JSON objects; anything larger is not one
const MAX_ERROR_BODY: u64 = 64 * 1024;

/// Where recorded calls go. Called on the request path: it must not block.
pub type Sink = Arc<dyn Fn(NewLeadEvent) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// Install the process's sink. `false` when one is already installed.
pub fn install(sink: Sink) -> bool {
    SINK.set(sink).is_ok()
}

#[derive(Default)]
struct Call {
    body: Option<Bytes>,
    event: Option<NewLeadEvent>,
}

/// Submits the call's event when the request ends, a dropped request included
/// (the caller went away, but the work may have run).
struct CallGuard(Arc<Mutex<Call>>);

impl Drop for CallGuard {
    fn drop(&mut self) {
        let (event, body) = {
            let mut call = lock(&self.0);
            (call.event.take(), call.body.take())
        };
        if let Some(mut event) = event {
            event.args = body.as_deref().and_then(stored_args);
            submit(event);
        }
    }
}

tokio::task_local! {
    static CALL: Arc<Mutex<Call>>;
}

fn lock(call: &Mutex<Call>) -> MutexGuard<'_, Call> {
    call.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The redacted arguments of a JSON request body.
fn stored_args(body: &[u8]) -> Option<String> {
    let args = serde_json::from_slice::<Value>(body).ok()?;
    lead_events::redact_args(&args)
}

fn new_event(
    pairing_id: &str,
    label: &str,
    verb: Verb,
    target: &str,
    outcome: AuditOutcome,
) -> NewLeadEvent {
    let record = AuditRecord::for_verb(pairing_id, label, verb, target, outcome);
    NewLeadEvent {
        at_ms: http::now_ms(),
        pairing_id: pairing_id.to_string(),
        label: label.to_string(),
        capability: record.capability.to_string(),
        resource: record.target.to_string(),
        outcome: outcome.as_str().to_string(),
        refusal: None,
        args: None,
    }
}

fn submit(event: NewLeadEvent) {
    #[cfg(test)]
    captured::push(&event);
    if let Some(sink) = SINK.get() {
        sink(event);
    }
}

/// Note one audit record of a Lead-confined caller. Within a request the last
/// note wins; outside one it is submitted as is. The idempotency layer answers
/// before a request's scope exists and uses `refused_early` instead.
pub(super) fn note(pairing_id: &str, label: &str, verb: Verb, target: &str, outcome: AuditOutcome) {
    let mut event = Some(new_event(pairing_id, label, verb, target, outcome));
    let scoped = CALL
        .try_with(|call| lock(call).event = event.take())
        .is_ok();
    if !scoped && let Some(event) = event {
        submit(event);
    }
}

/// Record a Lead call the idempotency layer refused before its handler ran,
/// with the text of `response`, and hand the response back. That layer knows
/// only the request path, not what the call names, so no resource is stored.
/// `body` is the request body when its arguments may be kept.
pub(super) async fn refused_early(
    pairing_id: &str,
    label: &str,
    verb: Verb,
    outcome: AuditOutcome,
    body: Option<&[u8]>,
    response: Response,
) -> Response {
    let (response, message) = error_message(response).await;
    let mut event = new_event(pairing_id, label, verb, "", outcome);
    event.refusal = message.as_deref().map(lead_events::clean_refusal);
    event.args = body
        .filter(|body| body.len() as u64 <= MAX_ARGS_BODY)
        .and_then(stored_args);
    submit(event);
    response
}

/// Runs innermost, inside the idempotency layer, which moves the handler (and
/// so this scope) onto its own task.
pub(super) async fn middleware(
    State(state): State<ControlState>,
    request: Request,
    next: Next,
) -> Response {
    // Arguments are kept only on the Lead's own listener, where every caller is
    // confined; other listeners never buffer a body here.
    let (request, body) = if state.lead_listener {
        match keep_body(request).await {
            Ok(kept) => kept,
            Err(response) => return response,
        }
    } else {
        (request, None)
    };
    let call = CallGuard(Arc::new(Mutex::new(Call { body, event: None })));
    let response = CALL.scope(Arc::clone(&call.0), next.run(request)).await;
    let noted = lock(&call.0).event.is_some();
    let status = response.status();
    if !noted || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let (response, message) = error_message(response).await;
    if let Some(event) = lock(&call.0).event.as_mut() {
        if event.outcome == AuditOutcome::Ok.as_str() {
            event.outcome = AuditOutcome::Error.as_str().to_string();
        }
        event.refusal = message.as_deref().map(lead_events::clean_refusal);
    }
    response
}

/// Read a small body and put it back. A body of unknown or larger size passes
/// through unread, and the call is recorded without arguments.
#[allow(clippy::result_large_err)]
async fn keep_body(request: Request) -> Result<(Request, Option<Bytes>), Response> {
    let small = request
        .body()
        .size_hint()
        .upper()
        .is_some_and(|size| (1..=MAX_ARGS_BODY).contains(&size));
    if !small {
        return Ok((request, None));
    }
    let (parts, body) = request.into_parts();
    match to_bytes(body, MAX_ARGS_BODY as usize).await {
        Ok(bytes) => Ok((
            Request::from_parts(parts, Body::from(bytes.clone())),
            Some(bytes),
        )),
        Err(_) => Err(http::error_json(
            StatusCode::BAD_REQUEST,
            ControlErrorCode::BadRequest,
            "could not read the request body",
        )),
    }
}

/// The `error` text of a JSON error reply, with the reply intact.
async fn error_message(response: Response) -> (Response, Option<String>) {
    let small = response
        .body()
        .size_hint()
        .exact()
        .is_some_and(|size| size <= MAX_ERROR_BODY);
    if !small {
        return (response, None);
    }
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, MAX_ERROR_BODY as usize)
        .await
        .unwrap_or_default();
    let message = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|reply| {
            reply
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    (Response::from_parts(parts, Body::from(bytes)), message)
}

/// This thread's submitted events, so tests need not share the process sink.
#[cfg(test)]
pub(super) mod captured {
    use super::NewLeadEvent;
    use std::cell::RefCell;

    thread_local! {
        static EVENTS: RefCell<Vec<NewLeadEvent>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn push(event: &NewLeadEvent) {
        EVENTS.with_borrow_mut(|events| events.push(event.clone()));
    }

    pub(in crate::control) fn take() -> Vec<NewLeadEvent> {
        EVENTS.take()
    }
}
