//! The control API's gRPC surface (feature `control-grpc`) — a thin tonic
//! adapter over the same [`ControlApi`] + [`auth`] seams as the HTTP surface.
//!
//! Auth mirrors HTTP: every RPC resolves the caller through one chokepoint
//! (`GrpcControl::authed`) that reads the `authorization` metadata (bearer
//! token) — or grants implicit admin on a `local_admin` listener — and checks
//! `required_scope` BEFORE calling in, so a rejected request performs no
//! action. Event frames are a mechanical `EventFrame` ↔ proto conversion,
//! round-trip tested below.

use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::extract::ConnectInfo;
use futures_util::Stream;
use tonic::{Request, Response, Status};

use thegn_core::control::{Scope, Verb, required_attach_scope, required_scope};
use thegn_core::control_audit::{AuditOutcome, AuditRecord, is_audited};
use thegn_core::control_wire::{EventFrame, FeedFilter, LeaseEventKind, PairingState};
use thegn_core::store::ControlStore;

use super::auth::{self, AuthCtx};
use super::{
    AttachKind, ControlApi, ControlError, EditorOpenRequest, ForkSpec, OpenSpec,
    PreviewFetchRequest, SplitDir, WaitCondition,
};
use crate::ipc::IpcConnectInfo;

/// Generated bindings for `thegn.control.v1` (see `proto/…/control.proto`).
#[allow(clippy::all, clippy::pedantic)]
pub mod proto {
    tonic::include_proto!("thegn.control.v1");
}

use proto::control_server::Control;
pub use proto::control_server::ControlServer;

/// The tonic service: the same state the HTTP router carries.
pub struct GrpcControl {
    pub api: Arc<dyn ControlApi>,
    pub store: Arc<Mutex<dyn ControlStore + Send>>,
    /// Stops long-lived event streams when the owning daemon shuts down.
    pub shutdown: tokio_util::sync::CancellationToken,
    /// This listener's peers get implicit admin (unix socket, same uid).
    pub local_admin: bool,
    /// Daemon EUID captured with the listener; compared to accepted-stream
    /// credentials before implicit admin is granted.
    pub daemon_euid: Option<u32>,
    /// This listener confines every authenticated caller to the Lead surface.
    pub lead_listener: bool,
    /// `[lead] token_ttl_secs`: active Lead tokens slide their expiry.
    pub lead_token_ttl_secs: u64,
    pub server_label: String,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

struct LayoutAdmissionGuard {
    api: Arc<dyn ControlApi>,
    ctx: AuthCtx,
    client_id: String,
    session: String,
    admission_id: u64,
    released: bool,
}

impl LayoutAdmissionGuard {
    async fn release(&mut self) {
        if !self.released {
            if let Err(error) = self
                .api
                .release_layout(&self.ctx, &self.client_id, &self.session, self.admission_id)
                .await
            {
                tracing::debug!(%error, "gRPC attach layout admission release failed");
            }
            self.released = true;
        }
    }
}

impl Drop for LayoutAdmissionGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let api = Arc::clone(&self.api);
        let ctx = self.ctx.clone();
        let client_id = self.client_id.clone();
        let session = self.session.clone();
        let admission_id = self.admission_id;
        let _cleanup = tokio::spawn(async move {
            if let Err(error) = api
                .release_layout(&ctx, &client_id, &session, admission_id)
                .await
            {
                tracing::debug!(%error, "gRPC attach layout admission cleanup failed");
            }
        });
    }
}

async fn pairing_is_live(store: Arc<Mutex<dyn ControlStore + Send>>, ctx: &AuthCtx) -> bool {
    if ctx.pairing_id == "local" {
        return true;
    }
    let pairing_id = ctx.pairing_id.clone();
    tokio::time::timeout(
        std::time::Duration::from_millis(250),
        tokio::task::spawn_blocking(move || {
            store
                .try_lock()
                .ok()
                .and_then(|store| store.pairing_for_auth(&pairing_id, now_ms()).ok())
                .is_some_and(|row| row.is_some())
        }),
    )
    .await
    .is_ok_and(|result| result.is_ok_and(|live| live))
}

fn is_pairing_revocation(frame: &EventFrame, ctx: &AuthCtx) -> bool {
    ctx.pairing_id != "local"
        && matches!(
            frame,
            EventFrame::Pairing {
                pairing_id,
                state: PairingState::Revoked,
                ..
            } if pairing_id == &ctx.pairing_id
        )
}

fn response_encoding_error(error: serde_json::Error) -> Status {
    let error = anyhow::Error::new(error).context("could not encode the control response");
    let request_id = super::http::log_internal_error(&error);
    Status::internal(format!(
        "could not encode the response; retry the request [request id: {request_id}]"
    ))
}

impl From<ControlError> for Status {
    fn from(e: ControlError) -> Status {
        match &e {
            ControlError::NotFound(_) => Status::not_found(e.to_string()),
            ControlError::InvalidArgument(_) => Status::invalid_argument(e.to_string()),
            ControlError::NoScope { .. } => Status::permission_denied(e.to_string()),
            ControlError::Conflict(_) => Status::aborted(e.to_string()),
            ControlError::FailedPrecondition(_) => Status::failed_precondition(e.to_string()),
            ControlError::ResourceExhausted(_) => Status::resource_exhausted(e.to_string()),
            ControlError::Unavailable(_) => Status::unavailable(e.to_string()),
            ControlError::Unimplemented(_) => Status::unimplemented(e.to_string()),
            ControlError::ActionRouteRefused { .. } => Status::unimplemented(e.to_string()),
            ControlError::Internal(error) => {
                let request_id = super::http::log_internal_error(error);
                Status::internal(format!("{} [request id: {request_id}]", e))
            }
        }
    }
}

impl GrpcControl {
    /// Authenticate + enforce the verb's scope — the single gRPC chokepoint.
    /// Every mutating verb (write/git/admin) and every auth/scope rejection
    /// emits one audit record on `thegn::control::audit`, exactly like the HTTP
    /// adapter. `target` names the acted-on resource (session id, dispatch id,
    /// ...) for the record; handlers that have not threaded one pass `""`.
    // The Err IS the RPC's whole response; produced once per request.
    #[allow(clippy::result_large_err)]
    async fn checked_auth<T>(
        &self,
        req: &Request<T>,
        verb: Verb,
        target: &str,
    ) -> Result<AuthCtx, Status> {
        self.checked_auth_needing(req, verb, target, required_scope(verb))
            .await
    }

    /// `Self::checked_auth` with the required scope given explicitly, only
    /// for verbs whose scope depends on the request — today only attach
    /// (`required_attach_scope`).
    #[allow(clippy::result_large_err)]
    async fn checked_auth_needing<T>(
        &self,
        req: &Request<T>,
        verb: Verb,
        target: &str,
        need: Scope,
    ) -> Result<AuthCtx, Status> {
        let peer = req
            .extensions()
            .get::<ConnectInfo<IpcConnectInfo>>()
            .map(|ConnectInfo(info)| &info.peer);
        let token = req
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(auth::strip_bearer_scheme)
            .map(str::to_string);
        let ctx = if token.is_none()
            && auth::implicit_local_admin(self.local_admin, self.daemon_euid, peer)
        {
            AuthCtx::local_admin()
        } else {
            let Some(token) = token else {
                grpc_audit("", "", verb, target, AuditOutcome::Unauthorized);
                return Err(Status::unauthenticated("missing bearer token"));
            };
            let store = Arc::clone(&self.store);
            let lead_listener = self.lead_listener;
            let lead_token_ttl_secs = self.lead_token_ttl_secs;
            let verified = tokio::task::spawn_blocking(
                move || -> Result<Result<AuthCtx, auth::AuthFailure>, ()> {
                    let store = store.lock().map_err(|_| ())?;
                    let now = now_ms();
                    Ok(
                        auth::verify_detailed_with_lifetime(&*store, &token, now).map(
                            |(ctx, lifetime)| {
                                let ctx = ctx.on_listener(lead_listener);
                                if ctx.lead_confined && lead_token_ttl_secs > 0 {
                                    auth::slide_lead_expiry_from(
                                        &*store,
                                        &ctx,
                                        lifetime,
                                        now,
                                        lead_token_ttl_secs,
                                    );
                                }
                                ctx
                            },
                        ),
                    )
                },
            )
            .await;
            match verified {
                Ok(Ok(Ok(ctx))) => ctx,
                Ok(Ok(Err(failure))) => {
                    grpc_audit("", "", verb, target, AuditOutcome::Unauthorized);
                    return Err(Status::unauthenticated(match failure {
                        // gRPC has no body code; the stable identifier leads
                        // the message so a client can match it.
                        auth::AuthFailure::PendingApproval => {
                            "pending_approval: this token is awaiting operator approval"
                        }
                        auth::AuthFailure::Invalid => "invalid or revoked token",
                    }));
                }
                Ok(Err(())) => {
                    let error =
                        anyhow::anyhow!("control store mutex was poisoned during authentication");
                    let request_id = super::http::log_internal_error(&error);
                    return Err(Status::internal(format!(
                        "control store is unavailable [request id: {request_id}]"
                    )));
                }
                Err(join) => {
                    let error = anyhow::Error::new(join).context("authentication task failed");
                    let request_id = super::http::log_internal_error(&error);
                    return Err(Status::internal(format!(
                        "control store is unavailable [request id: {request_id}]"
                    )));
                }
            }
        };
        if ctx.device.is_some() {
            grpc_audit(
                &ctx.pairing_id,
                &ctx.label,
                verb,
                target,
                AuditOutcome::DevicePolicy,
            );
            // Device tokens are HTTP-only. Answer exactly as for a bad token so
            // gRPC is not an oracle for which bearers are valid device tokens;
            // the audit record above still says why.
            return Err(Status::unauthenticated("invalid or revoked token"));
        }
        if let Err(e) = ctx.require(need) {
            grpc_audit(
                &ctx.pairing_id,
                &ctx.label,
                verb,
                target,
                AuditOutcome::NoScope,
            );
            return Err(Status::from(e));
        }
        // The Lead confinement: gRPC carries no request shape here, so the
        // shape-checked verbs (`sessions.open`, `dispatches.put`) and the
        // daemon-gated ones (`issues.update`/`issues.comment`, b155 6d: gRPC
        // has no `issues_*_confined` route) are refused for a Lead caller
        // (fail closed); the Lead uses its HTTP listener.
        if ctx.lead_confined
            && let Err(refusal) = thegn_core::lead_confine::check(
                verb,
                &thegn_core::lead_confine::RequestShape::Opaque,
            )
        {
            grpc_audit(
                &ctx.pairing_id,
                &ctx.label,
                verb,
                target,
                AuditOutcome::LeadConfined,
            );
            return Err(Status::permission_denied(refusal.to_string()));
        }
        Ok(ctx)
    }

    #[allow(clippy::result_large_err)]
    async fn authed<T>(&self, req: &Request<T>, verb: Verb) -> Result<AuthCtx, Status> {
        self.authed_target(req, verb, "").await
    }

    /// `authed` naming the acted-on resource in the audit record, for
    /// mutating verbs whose target is in the request body.
    #[allow(clippy::result_large_err)]
    async fn authed_target<T>(
        &self,
        req: &Request<T>,
        verb: Verb,
        target: &str,
    ) -> Result<AuthCtx, Status> {
        let ctx = self.checked_auth(req, verb, target).await?;
        // gRPC does not implement `Idempotency-Key` (the HTTP adapter owns the
        // key store and replays stored HTTP replies). A key sent here for a
        // keyed verb is REFUSED, after authentication, instead of being
        // ignored: silently running a mutation the caller believed protected is
        // the one outcome a retrying client cannot detect. The greeting does
        // not advertise `idempotency.v1` on this transport either.
        if req.metadata().contains_key("idempotency-key")
            && super::routes::verb_idempotent_by_key(verb)
        {
            return Err(Status::unimplemented(
                "idempotency_unsupported: gRPC does not honour idempotency-key; \
                 use the HTTP API, or omit the key",
            ));
        }
        if is_audited(verb) {
            grpc_audit(&ctx.pairing_id, &ctx.label, verb, target, AuditOutcome::Ok);
        }
        Ok(ctx)
    }

    #[allow(clippy::result_large_err)]
    async fn authed_merge_add<T>(
        &self,
        req: &Request<T>,
        worktree: &str,
    ) -> Result<AuthCtx, Status> {
        let ctx = self.checked_auth(req, Verb::MergeAdd, "").await?;
        if !thegn_core::control::route_to_host_token_allows_worktree(
            ctx.scopes, &ctx.label, worktree,
        ) {
            grpc_audit(
                &ctx.pairing_id,
                &ctx.label,
                Verb::MergeAdd,
                "",
                AuditOutcome::NoScope,
            );
            return Err(Status::permission_denied(
                "route-to-host token is not authorized for this worktree",
            ));
        }
        grpc_audit(
            &ctx.pairing_id,
            &ctx.label,
            Verb::MergeAdd,
            "",
            AuditOutcome::Ok,
        );
        Ok(ctx)
    }
}

/// Emit one control audit record (gRPC adapter) naming caller, capability,
/// target resource (empty where a handler has not threaded one) and outcome.
/// Never a secret — only the public pairing id half.
fn grpc_audit(pairing_id: &str, label: &str, verb: Verb, target: &str, outcome: AuditOutcome) {
    let rec = AuditRecord::for_verb(pairing_id, label, verb, target, outcome);
    tracing::info!(
        target: "thegn::control::audit",
        pairing_id = rec.pairing_id,
        label = rec.label,
        capability = rec.capability,
        scope = rec.scope.as_str(),
        resource = rec.target,
        outcome = rec.outcome.as_str(),
    );
}

/// Default program for a `split` with no argv: the daemon's login shell.
/// Greeting features on this transport: what the daemon advertises minus the
/// two features whose protocol exists only over HTTP (`idempotency.v1` keys,
/// `input-ack.v1` attach acknowledgements).
fn grpc_features(api: &dyn super::ControlApi) -> Vec<String> {
    let mut features = api.features();
    features.retain(|feature| {
        feature != thegn_core::features::FEATURE_IDEMPOTENCY_V1
            && feature != thegn_core::control_wire::FEATURE_INPUT_ACK_V1
    });
    features
}

fn scopes_csv(ctx: &AuthCtx) -> String {
    ctx.scopes.to_csv()
}

/// `EventFrame` → proto `Event` (mechanical; the reverse exists for tests).
pub fn frame_to_proto(frame: &EventFrame) -> proto::Event {
    use proto::event::Kind;
    let kind = match frame {
        EventFrame::Hello(h) => Kind::Hello(proto::Hello {
            proto: h.proto,
            server: h.server.clone(),
            scopes: h
                .scopes
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(","),
        }),
        EventFrame::SessionModel(model) => Kind::SessionModel(proto::SemanticSessionModel {
            session_id: model.session_id.clone(),
            revision: model.revision,
            model_json: serde_json::to_string(&model.model).unwrap_or_default(),
        }),
        EventFrame::LayoutDelta(delta) => Kind::LayoutDelta(proto::SemanticLayoutDelta {
            session_id: delta.session_id.clone(),
            base_revision: delta.base_revision,
            revision: delta.revision,
            operations_json: serde_json::to_string(&delta.operations).unwrap_or_default(),
        }),
        EventFrame::FocusChanged(focus) => Kind::FocusChanged(proto::FocusChanged {
            session_id: focus.session_id.clone(),
            pane: focus.pane,
        }),
        EventFrame::PaneSnapshot {
            session,
            seq,
            cols,
            rows,
            bytes,
        } => Kind::Snapshot(proto::PaneSnapshot {
            session: session.clone(),
            seq: *seq,
            cols: u32::from(*cols),
            rows: u32::from(*rows),
            bytes: bytes.clone(),
        }),
        EventFrame::PaneDelta {
            session,
            seq,
            bytes,
        } => Kind::Delta(proto::PaneDelta {
            session: session.clone(),
            seq: *seq,
            bytes: bytes.clone(),
        }),
        EventFrame::Activity { json } => Kind::Activity(proto::Activity { json: json.clone() }),
        EventFrame::Lease {
            session,
            kind,
            expires_at,
        } => Kind::Lease(proto::LeaseEvent {
            session: session.clone(),
            kind: match kind {
                LeaseEventKind::Opened => "opened",
                LeaseEventKind::Refreshed => "refreshed",
                LeaseEventKind::Released => "released",
                LeaseEventKind::Reaped => "reaped",
                LeaseEventKind::Unknown => "unknown",
            }
            .to_string(),
            expires_at: *expires_at,
        }),
        EventFrame::Pairing {
            pairing_id,
            label,
            scope,
            state,
        } => Kind::Pairing(proto::PairingEvent {
            pairing_id: pairing_id.clone(),
            label: label.clone(),
            scopes: scope.clone(),
            state: match state {
                PairingState::Requested => "requested",
                PairingState::Approved => "approved",
                PairingState::Revoked => "revoked",
                PairingState::Unknown => "unknown",
            }
            .to_string(),
        }),
        EventFrame::Sessions => Kind::Sessions(proto::Empty {}),
        EventFrame::SessionExit { session, code } => Kind::Exit(proto::SessionExit {
            session: session.clone(),
            code: *code,
        }),
        EventFrame::Lagged { missed } => Kind::Lagged(proto::Lagged { missed: *missed }),
        EventFrame::Notice { kind, json } => Kind::Notice(proto::Notice {
            kind: kind.as_str().to_string(),
            json: json.clone(),
        }),
        // The view stream is HTTP/WebSocket only (`views.subscribe` does not
        // claim the gRPC surface), so no gRPC stream ever produces one; an
        // empty event is the safe answer if one is mapped anyway.
        // A frame this build cannot decode is decoder-only; it is never one a
        // daemon produces, so it maps to the same empty event.
        EventFrame::ViewSnapshot { .. }
        | EventFrame::ViewDelta { .. }
        | EventFrame::ViewGone { .. }
        | EventFrame::InputAck { .. }
        | EventFrame::Unknown { .. } => {
            return proto::Event { seq: 0, kind: None };
        }
    };
    proto::Event {
        seq: match frame {
            EventFrame::PaneSnapshot { seq, .. } | EventFrame::PaneDelta { seq, .. } => *seq,
            _ => 0,
        },
        kind: Some(kind),
    }
}

/// Parse the generic observer subscription request through the same canonical
/// vocabulary used by HTTP/SSE and the CLI.
fn observer_filter(request: proto::EventsRequest) -> Result<FeedFilter, Box<Status>> {
    FeedFilter::from_parts(
        (!request.kinds.is_empty()).then_some(request.kinds),
        (!request.session.is_empty()).then_some(request.session),
        request.signal_lag,
    )
    .map_err(|error| Box::new(Status::invalid_argument(error.to_string())))
}

fn info_to_proto(i: &super::SessionInfo) -> proto::SessionInfo {
    proto::SessionInfo {
        id: i.id.clone(),
        worktree: i.worktree.clone().unwrap_or_default(),
        program: i.program.clone(),
        cwd: i.cwd.clone().unwrap_or_default(),
        rows: u32::from(i.rows),
        cols: u32::from(i.cols),
        created_at_ms: i.created_at_ms,
        attached_clients: i.attached_clients,
        lease_expires_at: i.lease_expires_at,
        error_active: i.error_active,
        forked_from: i.forked_from.clone(),
        provider_sandbox: i.provider_sandbox.clone(),
    }
}

type EventStream = Pin<Box<dyn Stream<Item = Result<proto::Event, Status>> + Send>>;

#[tonic::async_trait]
impl Control for GrpcControl {
    async fn list_sessions(
        &self,
        req: Request<proto::ListSessionsRequest>,
    ) -> Result<Response<proto::ListSessionsReply>, Status> {
        self.authed(&req, Verb::ListSessions).await?;
        let sessions = self.api.list_sessions().await.map_err(Status::from)?;
        Ok(Response::new(proto::ListSessionsReply {
            sessions: sessions.iter().map(info_to_proto).collect(),
        }))
    }

    async fn search_sessions(
        &self,
        req: Request<proto::SearchSessionsRequest>,
    ) -> Result<Response<proto::SessionSearchReply>, Status> {
        let ctx = self.authed(&req, Verb::SearchSessions).await?;
        let request = req.into_inner();
        let query = bounded_string(request.query, "query")?;
        if query.trim().is_empty() {
            return Err(Status::invalid_argument("query must not be empty"));
        }
        let scope = if request.scope.is_empty() {
            "workspace"
        } else {
            request.scope.as_str()
        };
        let worktree = match scope {
            "workspace" if request.worktree.is_empty() => None,
            "worktree" if !request.worktree.is_empty() => {
                Some(bounded_string(request.worktree, "worktree")?)
            }
            "workspace" => {
                return Err(Status::invalid_argument(
                    "workspace scope does not take worktree",
                ));
            }
            "worktree" => {
                return Err(Status::invalid_argument("worktree scope requires worktree"));
            }
            _ => {
                return Err(Status::invalid_argument(
                    "scope must be worktree or workspace",
                ));
            }
        };
        let reply = self
            .api
            .search_sessions(&query, worktree.as_deref(), request.regex)
            .await
            .map_err(Status::from)?;
        // A Lead-confined search has credential shapes redacted, as on HTTP.
        Ok(Response::new(session_search_to_proto(
            super::http::redact_search_for(&ctx, reply),
        )))
    }

    type AttachStream = EventStream;

    async fn attach(
        &self,
        req: Request<proto::AttachRequest>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        // THE-3213: an observer attach needs only read. gRPC carries no
        // upstream on this stream (input and resize are the separate
        // write-scoped `SendInput`/`Resize` RPCs), so the scope is the whole fix.
        let need = required_attach_scope(req.get_ref().observer);
        let ctx = self
            .checked_auth_needing(&req, Verb::Attach, "", need)
            .await?;
        if is_audited(Verb::Attach) {
            grpc_audit(
                &ctx.pairing_id,
                &ctx.label,
                Verb::Attach,
                "",
                AuditOutcome::Ok,
            );
        }
        let store = self.store.clone();
        let r = req.into_inner();
        // THE-3213: an observer never holds the shared layout, so it skips the
        // write-side layout admission.
        let mut admission = if r.observer {
            None
        } else {
            let admission_id = self
                .api
                .admit_layout(&ctx, &r.client_id, &r.session)
                .await
                .map_err(Status::from)?;
            Some(LayoutAdmissionGuard {
                api: Arc::clone(&self.api),
                ctx: ctx.clone(),
                client_id: r.client_id.clone(),
                session: r.session.clone(),
                admission_id,
                released: false,
            })
        };
        let kind = if r.observer {
            AttachKind::Observer
        } else {
            AttachKind::Interactive
        };
        let client_id = if r.observer {
            super::observer_subscription_id(&r.client_id)
        } else {
            r.client_id.clone()
        };
        // Bound what one pairing can hold open; the slot lives as long as the
        // stream task below and is released when it ends.
        let slot = self
            .api
            .attach_admission()
            .map(|admission| admission.admit(&ctx))
            .transpose()
            .map_err(Status::from)?;
        let principal = ctx.principal();
        let reply = self
            .api
            .attach_as(
                &principal,
                &client_id,
                &r.session,
                kind,
                r.rows.min(u16::MAX as u32) as u16,
                r.cols.min(u16::MAX as u32) as u16,
                // The proto has no history flag yet; gRPC attaches are always
                // fresh clients, so the full-context snapshot is correct.
                true,
            )
            .await
            .map_err(Status::from)?;
        let snapshot = frame_to_proto(&reply.snapshot);
        let attachment_id = reply.attachment_id;
        let mut frames = reply.frames;
        let api = Arc::clone(&self.api);
        let stream = async_stream(move |tx| async move {
            let _slot = slot;
            // A failed snapshot send means the client is gone: skip the loop
            // and fall through to the detach below.
            let live = tx.send(Ok(snapshot)).await.is_ok();
            let mut expiry_check = tokio::time::interval(std::time::Duration::from_secs(1));
            expiry_check.tick().await;
            if live {
                loop {
                    tokio::select! {
                        // The client hung up: notice it now, not on the next
                        // frame an idle session may never produce.
                        () = tx.closed() => break,
                        _ = expiry_check.tick() => {
                            if !pairing_is_live(store.clone(), &ctx).await {
                                let _ = tx
                                    .send(Err(Status::permission_denied(
                                        "pairing revoked or expired",
                                    )))
                                    .await;
                                break;
                            }
                        }
                        frame = frames.recv() => match frame {
                            Some(frame) => {
                                if tx.send(Ok(frame_to_proto(&frame))).await.is_err() {
                                    break;
                                }
                            }
                            None => break, // session ended / subscriber dropped
                        }
                    }
                }
            }
            // As the WebSocket adapter does: unregister the client on the way
            // out, or it keeps counting as attached (holding off the relay
            // lease) until the session next prints. An observer unregisters
            // its private subscription id (THE-3213).
            let _ = api
                .detach_attachment_as(&principal, &client_id, &r.session, attachment_id)
                .await; // best-effort: nothing to report to a closed stream
            if let Some(admission) = admission.as_mut() {
                admission.release().await;
            }
        });
        Ok(Response::new(stream))
    }

    async fn detach(
        &self,
        req: Request<proto::DetachRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        let ctx = self.authed(&req, Verb::Detach).await?;
        let r = req.into_inner();
        // Only this caller's own subscription: a client id is not a capability.
        self.api
            .detach_as(&ctx.principal(), &r.client_id, &r.session)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::Empty {}))
    }

    async fn open_session(
        &self,
        req: Request<proto::OpenSessionRequest>,
    ) -> Result<Response<proto::SessionInfo>, Status> {
        self.authed(&req, Verb::OpenSession).await?;
        let r = req.into_inner();
        let spec = OpenSpec {
            argv: r.argv,
            cwd: (!r.cwd.is_empty()).then_some(r.cwd),
            env: r.env.into_iter().map(|e| (e.key, e.value)).collect(),
            rows: r.rows.min(u16::MAX as u32) as u16,
            cols: r.cols.min(u16::MAX as u32) as u16,
            worktree: (!r.worktree.is_empty()).then_some(r.worktree),
            // `OpenSessionRequest` has no agent/adopt fields, so a gRPC caller
            // gets the raw-argv path and the daemon caps it (see the
            // `sessions.open` SURFACE_GAPS entry).
            ..Default::default()
        };
        let info = self.api.open(spec).await.map_err(Status::from)?;
        Ok(Response::new(info_to_proto(&info)))
    }

    async fn fork_session(
        &self,
        req: Request<proto::ForkSessionRequest>,
    ) -> Result<Response<proto::SessionInfo>, Status> {
        self.authed(&req, Verb::ForkSession).await?;
        let r = req.into_inner();
        let info = self
            .api
            .fork(ForkSpec {
                session: r.session,
                harness: (!r.harness.is_empty()).then_some(r.harness),
                agent: (!r.agent.is_empty()).then_some(r.agent),
                cwd: (!r.cwd.is_empty()).then_some(r.cwd),
                worktree: (!r.worktree.is_empty()).then_some(r.worktree),
                scrollback: r.scrollback,
                adopt: r.adopt,
                tab: r.tab,
            })
            .await
            .map_err(Status::from)?;
        Ok(Response::new(info_to_proto(&info)))
    }

    async fn send_input(
        &self,
        req: Request<proto::SendInputRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.authed(&req, Verb::SendInput).await?;
        let r = req.into_inner();
        self.api
            .send_input(&r.session, r.bytes)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::Empty {}))
    }

    async fn resize(
        &self,
        req: Request<proto::ResizeRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.authed(&req, Verb::Resize).await?;
        let r = req.into_inner();
        self.api
            .resize(
                &r.session,
                r.rows.min(u16::MAX as u32) as u16,
                r.cols.min(u16::MAX as u32) as u16,
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::Empty {}))
    }

    async fn snapshot(
        &self,
        req: Request<proto::SnapshotRequest>,
    ) -> Result<Response<proto::Event>, Status> {
        let ctx = self.authed(&req, Verb::Snapshot).await?;
        let r = req.into_inner();
        let mut frame = self.api.snapshot(&r.session).await.map_err(Status::from)?;
        // b155: a Lead-confined snapshot has credential shapes redacted, as
        // on HTTP.
        if ctx.lead_confined
            && let EventFrame::PaneSnapshot { bytes, .. } = &mut frame
        {
            let redacted =
                match thegn_core::lead_confine::redact_credentials(&String::from_utf8_lossy(bytes))
                {
                    std::borrow::Cow::Owned(redacted) => Some(redacted),
                    std::borrow::Cow::Borrowed(_) => None,
                };
            if let Some(redacted) = redacted {
                *bytes = redacted.into_bytes();
            }
        }
        Ok(Response::new(frame_to_proto(&frame)))
    }

    async fn kill_session(
        &self,
        req: Request<proto::KillSessionRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.authed(&req, Verb::KillSession).await?;
        let r = req.into_inner();
        self.api.kill(&r.session).await.map_err(Status::from)?;
        Ok(Response::new(proto::Empty {}))
    }

    async fn open_worktree(
        &self,
        req: Request<proto::OpenWorktreeRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.authed(&req, Verb::OpenWorktree).await?;
        let r = req.into_inner();
        self.api
            .open_worktree(&r.repo, (!r.branch.is_empty()).then_some(r.branch.as_str()))
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::Empty {}))
    }

    async fn open_editor(
        &self,
        req: Request<proto::OpenEditorRequest>,
    ) -> Result<Response<proto::OpenEditorReply>, Status> {
        self.authed(&req, Verb::OpenEditor).await?;
        let r = req.into_inner();
        let line = r
            .line
            .map(usize::try_from)
            .transpose()
            .map_err(|_| Status::invalid_argument("line is too large"))?;
        let col = r
            .col
            .map(usize::try_from)
            .transpose()
            .map_err(|_| Status::invalid_argument("col is too large"))?;
        let request = EditorOpenRequest {
            worktree: r.worktree,
            path: (!r.path.is_empty()).then_some(r.path),
            line,
            col,
        };
        let target = request
            .target()
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        self.api.open_editor(target).await.map_err(Status::from)?;
        Ok(Response::new(proto::OpenEditorReply { queued: true }))
    }

    async fn list_worktrees(
        &self,
        req: Request<proto::ListWorktreesRequest>,
    ) -> Result<Response<proto::ListWorktreesReply>, Status> {
        self.authed(&req, Verb::ListWorktrees).await?;
        let worktrees = self.api.list_worktrees().await.map_err(Status::from)?;
        Ok(Response::new(proto::ListWorktreesReply {
            worktrees: worktrees
                .into_iter()
                .map(|w| proto::WorktreeInfo {
                    path: w.path,
                    branch: w.branch,
                    repo_root: w.repo_root,
                    location: w.location,
                    created_at: w.created_at,
                })
                .collect(),
        }))
    }

    async fn assign_worktree_folder(
        &self,
        req: Request<proto::AssignWorktreeFolderRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.authed(&req, Verb::FolderAssign).await?;
        let req = req.into_inner();
        let req = super::FolderAssignReq {
            worktree: req.worktree,
            folder: req.folder,
            clear: req.clear,
        };
        req.action().map_err(Status::from)?;
        self.api.folder_assign(req).await.map_err(Status::from)?;
        Ok(Response::new(proto::Empty {}))
    }

    async fn wait(
        &self,
        req: Request<proto::WaitRequest>,
    ) -> Result<Response<proto::WaitReply>, Status> {
        self.authed(&req, Verb::Wait).await?;
        let r = req.into_inner();
        let cond = wait_condition(&r.condition_kind, r.regex)?;
        let outcome = self
            .api
            .wait(&r.session, cond, r.timeout_ms)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::WaitReply {
            matched: outcome.matched,
            condition: outcome.condition,
            exit_code: outcome.exit_code,
        }))
    }

    async fn split(
        &self,
        req: Request<proto::SplitRequest>,
    ) -> Result<Response<proto::SessionInfo>, Status> {
        self.authed(&req, Verb::Split).await?;
        let r = req.into_inner();
        let dir = match r.dir.as_str() {
            "" | "right" => SplitDir::Right,
            "down" => SplitDir::Down,
            _ => return Err(Status::invalid_argument("dir must be right or down")),
        };
        // Inherit the live target's worktree, cwd and geometry (the proto's
        // "empty/0 = inherit the target's" contract, as on HTTP); a finished
        // session is not a split target.
        let target = self
            .api
            .list_sessions()
            .await
            .map_err(Status::from)?
            .into_iter()
            .find(|si| si.id == r.session && si.exited_at_ms.is_none())
            .ok_or_else(|| {
                Status::from(ControlError::NotFound(format!("session {}", r.session)))
            })?;
        let argv = r.argv;
        let rows = r.rows.min(u16::MAX as u32) as u16;
        let cols = r.cols.min(u16::MAX as u32) as u16;
        let spec = OpenSpec {
            argv,
            cwd: nonempty(&r.cwd).map(str::to_string),
            env: r.env.into_iter().map(|e| (e.key, e.value)).collect(),
            rows: if rows == 0 { target.rows } else { rows },
            cols: if cols == 0 { target.cols } else { cols },
            worktree: target.worktree,
            ..Default::default()
        };
        let info = self
            .api
            .split(&r.session, dir, spec)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(info_to_proto(&info)))
    }

    async fn preview_fetch(
        &self,
        req: Request<proto::PreviewFetchRequest>,
    ) -> Result<Response<proto::PreviewFetchReply>, Status> {
        self.authed(&req, Verb::PreviewFetch).await?;
        let r = req.into_inner();
        let reply = self
            .api
            .preview_fetch(PreviewFetchRequest {
                url: r.url,
                worktree: (!r.worktree.is_empty()).then_some(r.worktree),
                include_console: r.include_console,
            })
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::PreviewFetchReply {
            url: reply.url,
            status: u32::from(reply.status),
            content_type: reply.content_type.unwrap_or_default(),
            body: reply.body,
            truncated: reply.truncated,
            console_errors: reply.console_errors,
            diagnostics_source: reply.diagnostics_source,
        }))
    }

    async fn git_status(
        &self,
        req: Request<proto::GitStatusRequest>,
    ) -> Result<Response<proto::GitStatusReply>, Status> {
        self.authed(&req, Verb::GitStatus).await?;
        let r = req.into_inner();
        let files = self
            .api
            .git_status(&r.worktree)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::GitStatusReply {
            files: files
                .into_iter()
                .map(|f| proto::GitFileStatus {
                    path: f.path,
                    code: f.code,
                })
                .collect(),
        }))
    }

    async fn git_stage(
        &self,
        req: Request<proto::GitStageRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.authed(&req, Verb::GitStage).await?;
        let r = req.into_inner();
        self.api
            .git_stage(&r.worktree, &r.paths)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::Empty {}))
    }

    async fn git_commit(
        &self,
        req: Request<proto::GitCommitRequest>,
    ) -> Result<Response<proto::GitCommitReply>, Status> {
        self.authed(&req, Verb::GitCommit).await?;
        let r = req.into_inner();
        let commit = self
            .api
            .git_commit(&r.worktree, &r.message)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::GitCommitReply { commit }))
    }

    async fn merge_list(
        &self,
        req: Request<proto::MergeListRequest>,
    ) -> Result<Response<proto::MergeListReply>, Status> {
        self.authed(&req, Verb::MergeList).await?;
        let r = req.into_inner();
        let rows = self
            .api
            .merge_list(&r.worktree)
            .await
            .map_err(Status::from)?;
        let rows_json = serde_json::to_string(&rows).map_err(response_encoding_error)?;
        Ok(Response::new(proto::MergeListReply { rows_json }))
    }

    async fn merge_add(
        &self,
        req: Request<proto::MergeAddRequest>,
    ) -> Result<Response<proto::MergeAddReply>, Status> {
        self.authed_merge_add(&req, &req.get_ref().worktree).await?;
        let r = req.into_inner();
        let message = self
            .api
            .merge_add(&r.worktree)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::MergeAddReply { message }))
    }

    async fn merge_clear(
        &self,
        req: Request<proto::MergeClearRequest>,
    ) -> Result<Response<proto::MergeClearReply>, Status> {
        self.authed(&req, Verb::MergeClear).await?;
        let r = req.into_inner();
        let cleared = self
            .api
            .merge_clear(&r.worktree)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::MergeClearReply {
            cleared: cleared as u64,
        }))
    }

    async fn calendar_events(
        &self,
        req: Request<proto::CalendarEventsRequest>,
    ) -> Result<Response<proto::CalendarEventsReply>, Status> {
        self.authed(&req, Verb::CalendarEvents).await?;
        let r = req.into_inner();
        let reply = self
            .api
            .calendar_events(&r.from, &r.to)
            .await
            .map_err(Status::from)?;
        let events_json = serde_json::to_string(&reply.events).map_err(response_encoding_error)?;
        Ok(Response::new(proto::CalendarEventsReply {
            events_json,
            skipped_rows: reply.skipped_rows,
            incomplete: reply.incomplete,
        }))
    }

    async fn calendar_clocks(
        &self,
        req: Request<proto::CalendarClocksRequest>,
    ) -> Result<Response<proto::CalendarClocksReply>, Status> {
        self.authed(&req, Verb::CalendarClocks).await?;
        let clocks = self.api.calendar_clocks().await.map_err(Status::from)?;
        let clocks_json = serde_json::to_string(&clocks).map_err(response_encoding_error)?;
        Ok(Response::new(proto::CalendarClocksReply { clocks_json }))
    }

    type EventsStream = EventStream;

    async fn events(
        &self,
        req: Request<proto::EventsRequest>,
    ) -> Result<Response<Self::EventsStream>, Status> {
        let ctx = self.authed(&req, Verb::Events).await?;
        let slot = self
            .api
            .feed_admission()
            .map(|admission| admission.admit(&ctx))
            .transpose()
            .map_err(Status::from)?;
        let store = self.store.clone();
        let filter = observer_filter(req.into_inner()).map_err(|status| *status)?;
        let hello = frame_to_proto(&EventFrame::Hello(thegn_core::control_wire::Hello {
            proto: thegn_core::control_wire::PROTO_VERSION,
            proto_min: thegn_core::control_wire::PROTO_VERSION,
            proto_max: thegn_core::control_wire::PROTO_VERSION,
            server: self.server_label.clone(),
            features: grpc_features(&*self.api),
            scopes: [
                Scope::Read,
                Scope::Write,
                Scope::Git,
                Scope::MergeAdd,
                Scope::Exec,
                Scope::Admin,
            ]
            .into_iter()
            .filter(|s| ctx.scopes.contains(*s))
            .collect(),
            limits: Box::default(),
        }));
        let mut rx = self.api.subscribe();
        let shutdown = self.shutdown.clone();
        let stream = async_stream(move |tx| async move {
            let _slot = slot;
            if tx.send(Ok(hello)).await.is_err() {
                return; // client already gone
            }
            let mut expiry_check = tokio::time::interval(std::time::Duration::from_secs(1));
            expiry_check.tick().await;
            loop {
                tokio::select! {
                    // Release the broadcast receiver as soon as the client
                    // hangs up, not on the next published event.
                    () = tx.closed() => return,
                    _ = shutdown.cancelled() => return,
                    _ = expiry_check.tick() => {
                        if !pairing_is_live(store.clone(), &ctx).await {
                            let _ = tx
                                .send(Err(Status::permission_denied(
                                    "pairing revoked or expired",
                                )))
                                .await;
                            return;
                        }
                    }
                    received = rx.recv() => match received {
                        Ok(frame) => {
                            if is_pairing_revocation(&frame, &ctx) {
                                let _ = tx
                                    .send(Err(Status::permission_denied(
                                        "pairing revoked or expired",
                                    )))
                                    .await;
                                return;
                            }
                            if filter.matches(&frame)
                                && tx.send(Ok(frame_to_proto(&frame))).await.is_err()
                            {
                                return;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                            if filter.signal_lag
                                && tx
                                    .send(Ok(frame_to_proto(&EventFrame::Lagged { missed })))
                                    .await
                                    .is_err()
                            {
                                return;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    }
                }
            }
        });
        Ok(Response::new(stream))
    }

    async fn lease_status(
        &self,
        req: Request<proto::LeaseStatusRequest>,
    ) -> Result<Response<proto::LeaseStatusReply>, Status> {
        self.authed(&req, Verb::LeaseStatus).await?;
        let rows = self.api.lease_status().await.map_err(Status::from)?;
        Ok(Response::new(proto::LeaseStatusReply {
            leases: rows
                .into_iter()
                .map(|l| proto::Lease {
                    lease_id: l.lease_id,
                    session: l.session_id,
                    kind: l.kind,
                    client: l.client_id.unwrap_or_default(),
                    expires_at: l.expires_at,
                })
                .collect(),
        }))
    }

    async fn pr_status(
        &self,
        req: Request<proto::PrStatusRequest>,
    ) -> Result<Response<proto::PrStatusReply>, Status> {
        self.authed(&req, Verb::PrStatus).await?;
        let rows = self.api.pr_status().await.map_err(Status::from)?;
        Ok(Response::new(proto::PrStatusReply {
            prs: rows
                .into_iter()
                .map(|r| proto::PrStatusRow {
                    worktree: r.worktree,
                    branch: r.branch,
                    number: r.number,
                    title: r.title,
                    state: r.state,
                    url: r.url,
                    is_draft: r.is_draft,
                    fetched_at: r.fetched_at,
                })
                .collect(),
        }))
    }

    async fn mcp_proxy_status(
        &self,
        req: Request<proto::McpProxyStatusRequest>,
    ) -> Result<Response<proto::McpProxyStatusReply>, Status> {
        self.authed(&req, Verb::McpProxyStatus).await?;
        let status = self.api.mcp_proxy_status().await.map_err(Status::from)?;
        let status_json = serde_json::to_string(&status).map_err(response_encoding_error)?;
        Ok(Response::new(proto::McpProxyStatusReply { status_json }))
    }

    async fn mcp_proxy_reload(
        &self,
        req: Request<proto::McpProxyReloadRequest>,
    ) -> Result<Response<proto::McpProxyReloadReply>, Status> {
        self.authed(&req, Verb::McpProxyReload).await?;
        let report = self.api.mcp_proxy_reload().await.map_err(Status::from)?;
        let report_json = serde_json::to_string(&report).map_err(response_encoding_error)?;
        Ok(Response::new(proto::McpProxyReloadReply { report_json }))
    }

    async fn issues_list(
        &self,
        req: Request<proto::IssuesListRequest>,
    ) -> Result<Response<proto::IssuesListReply>, Status> {
        self.authed(&req, Verb::IssuesList).await?;
        let request = req.into_inner();
        if request.cursor.as_deref() == Some("") {
            return Err(Status::invalid_argument("cursor must not be empty"));
        }
        let statuses = request
            .status
            .iter()
            .map(|status| super::http::parse_issue_statuses(status))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Status::invalid_argument)?
            .into_iter()
            .flatten()
            .collect();
        let filter = thegn_core::issue::IssueFilter {
            statuses,
            project_id: (!request.project.is_empty()).then_some(request.project),
            query: (!request.query.is_empty()).then_some(request.query),
            limit: request.limit as usize,
            cursor: request.cursor,
            ..Default::default()
        };
        let listing = self
            .api
            .issues_list(&filter, nonempty(&request.repo))
            .await
            .map_err(Status::from)?;
        let listing_json = serde_json::to_string(&listing).map_err(response_encoding_error)?;
        Ok(Response::new(proto::IssuesListReply { listing_json }))
    }

    async fn issues_get(
        &self,
        req: Request<proto::IssuesGetRequest>,
    ) -> Result<Response<proto::IssuesGetReply>, Status> {
        self.authed(&req, Verb::IssuesGet).await?;
        let request = req.into_inner();
        crate::issue::validate_control_issue_id(&request.id)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let detail = self
            .api
            .issues_get(
                &request.id,
                nonempty(&request.repo),
                nonempty(&request.account),
            )
            .await
            .map_err(Status::from)?;
        let detail_json = serde_json::to_string(&detail).map_err(response_encoding_error)?;
        Ok(Response::new(proto::IssuesGetReply { detail_json }))
    }

    async fn issues_update(
        &self,
        req: Request<proto::IssuesUpdateRequest>,
    ) -> Result<Response<proto::IssuesUpdateReply>, Status> {
        self.authed(&req, Verb::IssuesUpdate).await?;
        let request = req.into_inner();
        crate::issue::validate_control_issue_id(&request.id)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let patch = request
            .patch
            .map(issue_patch_from_proto)
            .transpose()?
            .unwrap_or_default();
        let issue = self
            .api
            .issues_update(
                &request.id,
                &patch,
                nonempty(&request.repo),
                nonempty(&request.account),
            )
            .await
            .map_err(Status::from)?;
        let issue_json = serde_json::to_string(&issue).map_err(response_encoding_error)?;
        Ok(Response::new(proto::IssuesUpdateReply { issue_json }))
    }

    async fn issues_comment(
        &self,
        req: Request<proto::IssuesCommentRequest>,
    ) -> Result<Response<proto::IssuesCommentReply>, Status> {
        self.authed(&req, Verb::IssuesComment).await?;
        let request = req.into_inner();
        crate::issue::validate_control_issue_id(&request.id)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        self.api
            .issues_comment(
                &request.id,
                &request.body,
                nonempty(&request.repo),
                nonempty(&request.account),
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::IssuesCommentReply {
            commented: request.id,
        }))
    }

    async fn dispatches_list(
        &self,
        req: Request<proto::DispatchesListRequest>,
    ) -> Result<Response<proto::DispatchesListReply>, Status> {
        self.authed(&req, Verb::DispatchesList).await?;
        let request = req.into_inner();
        let limit = if request.limit == 0 {
            thegn_core::db::Db::ROSTER_HISTORY_LIMIT
        } else {
            usize::try_from(request.limit)
                .map_err(|_| Status::invalid_argument("limit is too large"))?
        };
        if limit == 0 || limit > thegn_core::db::Db::ROSTER_ACTIVE_LIMIT {
            return Err(Status::invalid_argument(format!(
                "limit must be between 1 and {}",
                thegn_core::db::Db::ROSTER_ACTIVE_LIMIT
            )));
        }
        let page = self
            .api
            .dispatches_list(request.before, limit)
            .await
            .map_err(Status::from)?;
        let dispatches_json =
            serde_json::to_string(&page.dispatches).map_err(response_encoding_error)?;
        Ok(Response::new(proto::DispatchesListReply {
            dispatches_json,
            truncated: page.truncated,
            next_before: page.next_before,
        }))
    }

    async fn dispatches_put(
        &self,
        req: Request<proto::DispatchesPutRequest>,
    ) -> Result<Response<proto::DispatchesPutReply>, Status> {
        self.authed(&req, Verb::DispatchesPut).await?;
        let request = req.into_inner();
        let row = self
            .api
            .dispatch_put(super::DispatchPutReq {
                issue_id: request.issue_id,
                worktree_path: request.worktree_path,
                agent_name: request.agent_name,
                stage: request.stage,
                parent_id: request.parent_id,
                session_id: request.session_id,
                artifact_path: request.artifact_path,
                lead: request.lead.map(dispatch_lead_from_proto),
            })
            .await
            .map_err(Status::from)?;
        let dispatch_json = serde_json::to_string(&row).map_err(response_encoding_error)?;
        Ok(Response::new(proto::DispatchesPutReply { dispatch_json }))
    }

    async fn dispatches_set_status(
        &self,
        req: Request<proto::DispatchesSetStatusRequest>,
    ) -> Result<Response<proto::DispatchesSetStatusReply>, Status> {
        let id = req.get_ref().id.to_string();
        self.authed_target(&req, Verb::DispatchesSetStatus, &id)
            .await?;
        let request = req.into_inner();
        if request.status.is_empty() {
            return Err(Status::invalid_argument("status is required"));
        }
        let status = thegn_core::issue::AgentDispatchStatus::parse(&request.status);
        let result = match request.lead {
            Some(lead) => {
                self.api
                    .dispatch_set_status_led(request.id, status, dispatch_lead_from_proto(lead))
                    .await
            }
            None => self.api.dispatch_set_status(request.id, status).await,
        };
        result.map_err(Status::from)?;
        Ok(Response::new(proto::DispatchesSetStatusReply {
            id: request.id,
            status: status.as_str().to_string(),
        }))
    }

    async fn notify_push(
        &self,
        req: Request<proto::NotifyPushRequest>,
    ) -> Result<Response<proto::NotifyPushReply>, Status> {
        self.authed(&req, Verb::NotifyPush).await?;
        let r = req.into_inner();
        let id = self
            .api
            .notify_push(super::PushedNote {
                title: r.title,
                body: r.body,
                urgency: (!r.urgency.is_empty()).then_some(r.urgency),
                source: (!r.source.is_empty()).then_some(r.source),
                kind: None,
                worktree: None,
                automation_origin: r.automation_origin.map(|origin| super::AutomationOrigin {
                    root_event_id: origin.root_event_id,
                    rule_id: origin.rule_id,
                    run_id: origin.run_id,
                }),
            })
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::NotifyPushReply { id }))
    }

    async fn automations_list(
        &self,
        req: Request<proto::AutomationsListRequest>,
    ) -> Result<Response<proto::AutomationsListReply>, Status> {
        self.authed(&req, Verb::AutomationsList).await?;
        let rules = self.api.automations_list().await.map_err(Status::from)?;
        let rules_json = serde_json::to_string(&rules).map_err(response_encoding_error)?;
        Ok(Response::new(proto::AutomationsListReply { rules_json }))
    }

    async fn automations_test(
        &self,
        req: Request<proto::AutomationsTestRequest>,
    ) -> Result<Response<proto::AutomationsTestReply>, Status> {
        self.authed(&req, Verb::AutomationsTest).await?;
        let request = req.into_inner();
        let event = serde_json::from_str(&request.event_json).map_err(|_| {
            Status::invalid_argument("event is invalid; check its fields and retry")
        })?;
        let reply = self
            .api
            .automations_test(super::AutomationTestRequest {
                rule: request.rule,
                event,
                at: request.at,
            })
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::AutomationsTestReply {
            rule: reply.rule,
            decisions_json: reply.decisions.to_string(),
            executed: reply.executed,
        }))
    }

    async fn tools_run(
        &self,
        req: Request<proto::ToolsRunRequest>,
    ) -> Result<Response<proto::SessionInfo>, Status> {
        self.authed(&req, Verb::ToolsRun).await?;
        let request = req.into_inner();
        let session = self
            .api
            .tools_run(super::ToolRunRequest {
                name: request.name,
                worktree: (!request.worktree.is_empty()).then_some(request.worktree),
                automation_origin: request.automation_origin.map(|origin| {
                    super::AutomationOrigin {
                        root_event_id: origin.root_event_id,
                        rule_id: origin.rule_id,
                        run_id: origin.run_id,
                    }
                }),
            })
            .await
            .map_err(Status::from)?;
        Ok(Response::new(info_to_proto(&session)))
    }

    async fn sessions_record(
        &self,
        req: Request<proto::SessionsRecordRequest>,
    ) -> Result<Response<proto::SessionsRecordReply>, Status> {
        // An oversize id is refused below; don't copy it into the audit log.
        let session = req.get_ref().session.as_str();
        let target = if session.len() <= MAX_CONTROL_FIELD_BYTES {
            session
        } else {
            ""
        };
        self.authed_target(&req, Verb::RecordSession, target)
            .await?;
        let request = req.into_inner();
        let session = bounded_string(request.session, "session")?;
        let spec = match bounded_string(request.op, "op")?.as_str() {
            "start" => super::RecordSpec::Start,
            "stop" => super::RecordSpec::Stop,
            "status" => super::RecordSpec::Status,
            _ => {
                return Err(Status::invalid_argument(
                    "op must be start, stop, or status",
                ));
            }
        };
        let status = self
            .api
            .record_session(&session, spec)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::SessionsRecordReply {
            recording: status.recording,
            path: status.path,
            bytes: status.bytes,
            capped: status.capped,
            truncated: status.truncated,
            dropped_bytes: status.dropped_bytes,
            stopping: status.stopping,
        }))
    }

    async fn agent_sessions(
        &self,
        req: Request<proto::AgentSessionsRequest>,
    ) -> Result<Response<proto::AgentSessionsReply>, Status> {
        self.authed(&req, Verb::AgentSessions).await?;
        let request = req.into_inner();
        let worktree = bounded_string(request.worktree, "worktree")?;
        let harness = bounded_string(request.harness, "harness")?;
        let sessions = self
            .api
            .agent_sessions(nonempty(&worktree), nonempty(&harness))
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::AgentSessionsReply {
            sessions: sessions
                .into_iter()
                .map(|session| proto::AgentSession {
                    harness: session.harness,
                    id: session.id,
                    worktree: session.worktree,
                    mtime: session.mtime,
                    summary: session.summary,
                    unlinked: session.unlinked,
                })
                .collect(),
        }))
    }

    async fn worktrees_create(
        &self,
        req: Request<proto::WorktreesCreateRequest>,
    ) -> Result<Response<proto::WorktreeInfo>, Status> {
        self.authed(&req, Verb::WorktreeCreate).await?;
        let request = req.into_inner();
        let created = self
            .api
            .worktree_create(super::WorktreeCreateReq {
                repo: bounded_optional(request.repo, "repo")?,
                issue: bounded_optional(request.issue, "issue")?,
                branch: bounded_optional(request.branch, "branch")?,
                env_name: None,
                ..Default::default()
            })
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::WorktreeInfo {
            path: created.path,
            branch: created.branch,
            repo_root: created.repo_root,
            location: created.location,
            created_at: created.created_at,
        }))
    }

    async fn me(&self, req: Request<proto::MeRequest>) -> Result<Response<proto::MeReply>, Status> {
        let ctx = self.authed(&req, Verb::Me).await?;
        Ok(Response::new(proto::MeReply {
            pairing_id: ctx.pairing_id.clone(),
            label: ctx.label.clone(),
            scopes: scopes_csv(&ctx),
        }))
    }
}

/// Bridge a producer closure onto a boxed tonic response stream.
fn async_stream<F, Fut>(f: F) -> EventStream
where
    F: FnOnce(tokio::sync::mpsc::Sender<Result<proto::Event, Status>>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    tokio::spawn(f(tx));
    Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }))
}

/// Every host capability the gRPC mirror implements, by catalog id. One entry
/// per `Control` service method above; the coverage test pins it against
/// `CATALOG` so a verb added to HTTP but not mirrored here must be excused
/// in `SURFACE_GAPS` (and a mirrored one must have its excuse removed).
pub const GRPC_CAPS: &[&str] = &[
    "sessions.list",
    "sessions.search",
    "sessions.attach",
    "sessions.detach",
    "sessions.open",
    "sessions.fork",
    "sessions.input",
    "sessions.resize",
    "sessions.snapshot",
    "sessions.kill",
    "sessions.wait",
    "sessions.split",
    "worktrees.list",
    "folders.assign",
    "worktrees.open",
    "editor.open",
    "preview.fetch",
    "git.status",
    "git.stage",
    "git.commit",
    "merge.list",
    "merge.add",
    "merge.clear",
    "calendar.events",
    "calendar.clocks",
    "events.subscribe",
    "leases.list",
    "me",
    "pr.status",
    "mcp_proxy.status",
    "mcp_proxy.reload",
    "issues.list",
    "issues.get",
    "issues.update",
    "issues.comment",
    "dispatches.list",
    "dispatches.put",
    "dispatches.set_status",
    "notify.push",
    "automations.list",
    "automations.test",
    "tools.run",
    "sessions.record",
    "agent.sessions",
    "worktrees.create",
];

fn session_search_to_proto(reply: super::SessionSearchReply) -> proto::SessionSearchReply {
    proto::SessionSearchReply {
        hits: reply
            .hits
            .into_iter()
            .map(|hit| proto::SessionSearchHit {
                session_id: hit.session_id,
                worktree: hit.worktree.unwrap_or_default(),
                pane: hit.pane,
                line: hit.line,
                captured_at_ms: hit.captured_at_ms.unwrap_or_default(),
                has_captured_at_ms: hit.captured_at_ms.is_some(),
                closed_at_ms: hit.closed_at_ms.unwrap_or_default(),
                has_closed_at_ms: hit.closed_at_ms.is_some(),
            })
            .collect(),
        truncated: reply.truncated,
    }
}

const MAX_CONTROL_FIELD_BYTES: usize = 64 * 1024;

#[allow(clippy::result_large_err)]
fn bounded_string(value: String, field: &str) -> Result<String, Status> {
    if value.len() > MAX_CONTROL_FIELD_BYTES {
        return Err(Status::resource_exhausted(format!(
            "{field} exceeds {MAX_CONTROL_FIELD_BYTES} bytes"
        )));
    }
    Ok(value)
}

#[allow(clippy::result_large_err)]
fn bounded_optional(value: Option<String>, field: &str) -> Result<Option<String>, Status> {
    value.map(|value| bounded_string(value, field)).transpose()
}

/// Map the proto's `condition_kind` string onto a [`WaitCondition`]. Empty
/// means the documented default (`exited`); anything outside the documented
/// set is refused, as the HTTP body's closed enum is, rather than silently
/// becoming a wait for the PTY to exit.
#[allow(clippy::result_large_err)]
fn wait_condition(kind: &str, regex: String) -> Result<WaitCondition, Status> {
    Ok(match kind {
        "" | "exited" => WaitCondition::Exited,
        "idle" => WaitCondition::Idle,
        "blocked" => WaitCondition::Blocked,
        "done" => WaitCondition::Done,
        "output_matches" => WaitCondition::OutputMatches { regex },
        _ => {
            return Err(Status::invalid_argument(
                "condition_kind must be exited, idle, blocked, done or output_matches",
            ));
        }
    })
}

fn nonempty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

#[allow(clippy::result_large_err)]
fn issue_patch_from_proto(
    patch: proto::IssuePatch,
) -> Result<thegn_core::issue::IssuePatch, Status> {
    let status = patch
        .status
        .map(|status| match status.as_str() {
            "backlog" => Ok(thegn_core::issue::IssueStatus::Backlog),
            "todo" => Ok(thegn_core::issue::IssueStatus::Todo),
            "in_progress" => Ok(thegn_core::issue::IssueStatus::InProgress),
            "done" => Ok(thegn_core::issue::IssueStatus::Done),
            "cancelled" => Ok(thegn_core::issue::IssueStatus::Cancelled),
            _ => Err(Status::invalid_argument("unknown issue status")),
        })
        .transpose()?;
    let priority = patch
        .priority
        .map(|priority| match priority.as_str() {
            "urgent" => Ok(thegn_core::issue::IssuePriority::Urgent),
            "high" => Ok(thegn_core::issue::IssuePriority::High),
            "medium" => Ok(thegn_core::issue::IssuePriority::Medium),
            "low" => Ok(thegn_core::issue::IssuePriority::Low),
            "none" => Ok(thegn_core::issue::IssuePriority::None),
            _ => Err(Status::invalid_argument("unknown issue priority")),
        })
        .transpose()?;
    Ok(thegn_core::issue::IssuePatch {
        status,
        title: patch.title,
        assignee_me: patch.assignee_me,
        priority,
    })
}

fn dispatch_lead_from_proto(lead: proto::DispatchLead) -> super::DispatchLeadReq {
    super::DispatchLeadReq {
        lease: lead.lease,
        owner: lead.owner,
        lease_gen: lead.lease_gen,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn grpc_methods_cover_catalog() {
        let problems = thegn_core::capability::coverage_problems(
            thegn_core::capability::Surface::Grpc,
            super::GRPC_CAPS,
        );
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    use super::*;
    use thegn_core::control_wire::Hello;

    #[test]
    fn grpc_internal_status_hides_sensitive_error_chain() {
        let error = ControlError::Internal(anyhow::anyhow!(
            "SQL failure for /home/foreign-user/state.db: rusqlite::Error {{ token: SENTINEL_TOKEN }}"
        ));
        let status = Status::from(error);
        assert_eq!(status.code(), tonic::Code::Internal);
        for forbidden in [
            "Error {",
            "rusqlite",
            "SQL failure",
            "foreign-user",
            "SENTINEL_TOKEN",
        ] {
            assert!(!status.message().contains(forbidden));
        }
        assert!(status.message().contains("retry"));
        assert!(status.message().contains("request id:"));
    }

    #[test]
    fn grpc_response_encoding_status_is_safe() {
        // serde_json writes a non-finite float as `null`; a non-string map key
        // is a real encoding failure.
        let cause =
            serde_json::to_string(&std::collections::BTreeMap::from([((1, 2), 3)])).unwrap_err();
        let status = response_encoding_error(cause);
        assert_eq!(status.code(), tonic::Code::Internal);
        assert!(
            status
                .message()
                .starts_with("could not encode the response; retry the request")
        );
        let request_id = status
            .message()
            .split("[request id: ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']');
        assert!(super::super::http::valid_internal_request_id(request_id));
        let logged = super::super::http::internal_error_log_line(
            request_id,
            &anyhow::Error::new(
                serde_json::to_string(&std::collections::BTreeMap::from([((1, 2), 3)]))
                    .unwrap_err(),
            )
            .context("could not encode the control response"),
        );
        assert!(logged.contains(&format!("request_id={request_id}")));
        assert!(logged.contains("could not encode the control response"));
    }

    #[test]
    fn session_search_reply_maps_sources_time_and_truncation() {
        let reply = session_search_to_proto(super::super::SessionSearchReply {
            hits: vec![super::super::SessionSearchHit {
                session_id: "session-a".into(),
                worktree: Some("/worktree".into()),
                pane: "session-a".into(),
                line: "error: linker".into(),
                captured_at_ms: Some(42),
                closed_at_ms: Some(100),
            }],
            truncated: true,
        });
        assert_eq!(reply.hits[0].session_id, "session-a");
        assert_eq!(reply.hits[0].worktree, "/worktree");
        assert_eq!(reply.hits[0].line, "error: linker");
        assert_eq!(reply.hits[0].captured_at_ms, 42);
        assert!(reply.hits[0].has_captured_at_ms);
        assert_eq!(reply.hits[0].closed_at_ms, 100);
        assert!(reply.hits[0].has_closed_at_ms);
        assert!(reply.truncated);
    }

    #[test]
    fn tonic_request_carries_listener_peer_identity() {
        let mut request = Request::new(proto::MeRequest {});
        request.extensions_mut().insert(ConnectInfo(IpcConnectInfo {
            endpoint: "/tmp/thegn.sock".into(),
            peer: crate::ipc::PeerIdentity::UnixEuid(42),
        }));
        let peer = request
            .extensions()
            .get::<ConnectInfo<IpcConnectInfo>>()
            .map(|ConnectInfo(info)| &info.peer);
        assert!(auth::implicit_local_admin(true, Some(42), peer));
        assert!(!auth::implicit_local_admin(true, Some(7), peer));
    }

    #[test]
    fn grpc_observer_rejects_attach_only_kinds_with_supported_set() {
        for kind in ["snapshot", "delta"] {
            let error = observer_filter(proto::EventsRequest {
                kinds: vec![kind.into()],
                session: String::new(),
                signal_lag: false,
            })
            .unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
            assert!(error.message().contains("supported observer kinds:"));
            assert!(error.message().contains("activity"));
        }
    }

    #[test]
    fn grpc_accepts_the_complete_canonical_observer_vocabulary() {
        for kind in thegn_core::control_wire::OBSERVER_KINDS {
            let filter = observer_filter(proto::EventsRequest {
                kinds: vec![(*kind).into()],
                session: String::new(),
                signal_lag: false,
            })
            .unwrap();
            assert_eq!(filter.kinds, Some(vec![(*kind).to_string()]));
        }
    }

    /// proto `Event` → `EventFrame`, for the round-trip test (lossy on
    /// unknown strings by construction — the wire enums are ours).
    fn proto_to_frame(e: &proto::Event) -> EventFrame {
        use proto::event::Kind;
        match e.kind.as_ref().expect("kind") {
            Kind::Hello(h) => EventFrame::Hello(Hello {
                proto: h.proto,
                proto_min: 0,
                proto_max: 0,
                server: h.server.clone(),
                features: Vec::new(),
                scopes: h
                    .scopes
                    .split(',')
                    .filter_map(|s| match s {
                        "read" => Some(Scope::Read),
                        "write" => Some(Scope::Write),
                        "git" => Some(Scope::Git),
                        "merge_add" => Some(Scope::MergeAdd),
                        "exec" => Some(Scope::Exec),
                        "admin" => Some(Scope::Admin),
                        _ => None,
                    })
                    .collect(),
                limits: Box::default(),
            }),
            Kind::SessionModel(model) => {
                EventFrame::SessionModel(thegn_core::control_wire::SessionModel {
                    session_id: model.session_id.clone(),
                    revision: model.revision,
                    model: serde_json::from_str(&model.model_json)
                        .unwrap_or(serde_json::Value::Null),
                })
            }
            Kind::LayoutDelta(delta) => {
                EventFrame::LayoutDelta(thegn_core::control_wire::LayoutDelta {
                    session_id: delta.session_id.clone(),
                    base_revision: delta.base_revision,
                    revision: delta.revision,
                    operations: serde_json::from_str(&delta.operations_json).unwrap_or_default(),
                })
            }
            Kind::FocusChanged(focus) => {
                EventFrame::FocusChanged(thegn_core::control_wire::FocusChanged {
                    session_id: focus.session_id.clone(),
                    pane: focus.pane,
                })
            }
            Kind::Snapshot(s) => EventFrame::PaneSnapshot {
                session: s.session.clone(),
                seq: s.seq,
                cols: s.cols as u16,
                rows: s.rows as u16,
                bytes: s.bytes.clone(),
            },
            Kind::Delta(d) => EventFrame::PaneDelta {
                session: d.session.clone(),
                seq: d.seq,
                bytes: d.bytes.clone(),
            },
            Kind::Activity(a) => EventFrame::Activity {
                json: a.json.clone(),
            },
            Kind::Lease(l) => EventFrame::Lease {
                session: l.session.clone(),
                kind: match l.kind.as_str() {
                    "opened" => LeaseEventKind::Opened,
                    "refreshed" => LeaseEventKind::Refreshed,
                    "released" => LeaseEventKind::Released,
                    _ => LeaseEventKind::Reaped,
                },
                expires_at: l.expires_at,
            },
            Kind::Pairing(p) => EventFrame::Pairing {
                pairing_id: p.pairing_id.clone(),
                label: p.label.clone(),
                scope: p.scopes.clone(),
                state: match p.state.as_str() {
                    "requested" => PairingState::Requested,
                    "approved" => PairingState::Approved,
                    _ => PairingState::Revoked,
                },
            },
            Kind::Sessions(_) => EventFrame::Sessions,
            Kind::Exit(x) => EventFrame::SessionExit {
                session: x.session.clone(),
                code: x.code,
            },
            Kind::Lagged(l) => EventFrame::Lagged { missed: l.missed },
            Kind::Notice(n) => EventFrame::Notice {
                kind: thegn_core::control_wire::NoticeKind::parse(&n.kind)
                    .unwrap_or(thegn_core::control_wire::NoticeKind::Notification),
                json: n.json.clone(),
            },
        }
    }

    #[test]
    fn every_frame_round_trips_through_proto() {
        let frames = vec![
            EventFrame::Hello(Hello {
                proto: 1,
                proto_min: 0,
                proto_max: 0,
                server: "h thegn 0.1".into(),
                features: Vec::new(),
                scopes: vec![Scope::Read, Scope::Git],
                limits: Box::default(),
            }),
            EventFrame::SessionModel(thegn_core::control_wire::SessionModel {
                session_id: "s".into(),
                revision: 4,
                model: serde_json::json!({"groups": []}),
            }),
            EventFrame::LayoutDelta(thegn_core::control_wire::LayoutDelta {
                session_id: "s".into(),
                base_revision: 4,
                revision: 5,
                operations: vec![serde_json::json!({"op":"split"})],
            }),
            EventFrame::FocusChanged(thegn_core::control_wire::FocusChanged {
                session_id: "s".into(),
                pane: Some(2),
            }),
            EventFrame::PaneSnapshot {
                session: "s".into(),
                seq: 9,
                cols: 80,
                rows: 24,
                bytes: b"\x1b[2J".to_vec(),
            },
            EventFrame::PaneDelta {
                session: "s".into(),
                seq: 10,
                bytes: vec![0, 255, 3],
            },
            EventFrame::Activity {
                json: r#"{"k":1}"#.into(),
            },
            EventFrame::Lease {
                session: "s".into(),
                kind: LeaseEventKind::Reaped,
                expires_at: Some(5),
            },
            EventFrame::Pairing {
                pairing_id: "p".into(),
                label: "phone".into(),
                scope: "read".into(),
                state: PairingState::Requested,
            },
            EventFrame::Sessions,
            EventFrame::SessionExit {
                session: "s".into(),
                code: Some(1),
            },
            EventFrame::SessionExit {
                session: "s".into(),
                code: None,
            },
            EventFrame::Lagged { missed: 4 },
            EventFrame::Notice {
                kind: thegn_core::control_wire::NoticeKind::AutomationRun,
                json: r#"{"rule":"r"}"#.into(),
            },
        ];
        for f in frames {
            assert_eq!(proto_to_frame(&frame_to_proto(&f)), f, "{f:?}");
        }
    }

    #[test]
    fn session_info_lineage_is_additive_on_the_grpc_wire() {
        let info = crate::control::SessionInfo {
            id: "child".into(),
            forked_from: Some("parent".into()),
            ..Default::default()
        };
        let wire = super::info_to_proto(&info);
        assert_eq!(wire.forked_from.as_deref(), Some("parent"));
        assert_eq!(wire.provider_sandbox, None);

        let applied = crate::control::SessionInfo {
            provider_sandbox: Some("provider VM boundary owns command isolation".into()),
            ..info
        };
        assert_eq!(
            super::info_to_proto(&applied).provider_sandbox.as_deref(),
            Some("provider VM boundary owns command isolation")
        );

        let legacy = crate::control::SessionInfo::default();
        assert_eq!(super::info_to_proto(&legacy).forked_from, None);
    }
}
