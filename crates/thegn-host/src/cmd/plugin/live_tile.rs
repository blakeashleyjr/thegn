//! Interactive adapter for a resident plugin preview.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tg_kit::ratatui::{buffer::Buffer, layout::Rect};
use tg_kit::{AppTile, ChangeHook, InputEvent, InputResult, Key, Theme};
use thegn_core::plugin_api::{PluginCallback, RpcError, RpcErrorCode, RpcResponse};
use thegn_core::plugin_app::{AppEvent, AppEventParams, AppEventResult, AppView};
use thegn_plugin_ui::UiEngine;
use thegn_svc::plugin::{SessionEvent, SessionWriter};

pub(super) const MAX_PENDING_EVENTS: usize = 256;
pub(super) const REQUEST_ACK_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const MAX_OUTSTANDING_REQUESTS: usize = thegn_svc::plugin::session::MAX_QUEUED_FRAMES;

#[derive(Default)]
pub(super) struct Inbox {
    latest_view: Option<(u64, AppView)>,
    rejected_views: u64,
    sequence: u64,
    transient_note: Option<(u64, String)>,
    events: VecDeque<Incoming>,
    /// Plugin requests awaiting a "denied" reply, queued apart from `events` so
    /// a junk or response flood can never crowd one out (THE-3306).
    requests: VecDeque<u64>,
    request_overflow: bool,
    dropped: u64,
    exited: Option<Option<i32>>,
    signalled: bool,
}

enum Incoming {
    Response(RpcResponse),
    Request { id: u64 },
    Junk,
}

struct Pending {
    event: AppEventParams,
    deadline: Instant,
}

pub(super) struct LiveTile {
    ui: UiEngine,
    surface: String,
    writer: SessionWriter,
    inbox: Arc<Mutex<Inbox>>,
    dirty: bool,
    area: Rect,
    pending: BTreeMap<u64, Pending>,
    pending_denials: VecDeque<u64>,
    denial_retry_at: Option<Instant>,
    /// Transient note (rejected views, dropped events); cleared when a valid
    /// view arrives so later UI diagnostics surface again.
    status_note: Option<String>,
    /// Sticky note: the plugin exited.
    exit_note: Option<String>,
    request_timeout: Duration,
}

impl LiveTile {
    pub(super) fn new(
        surface: String,
        writer: SessionWriter,
        inbox: Arc<Mutex<Inbox>>,
        request_timeout: Duration,
    ) -> Self {
        Self {
            ui: UiEngine::new(Theme::prism()),
            surface,
            writer,
            inbox,
            dirty: true,
            area: Rect::default(),
            pending: BTreeMap::new(),
            pending_denials: VecDeque::new(),
            denial_retry_at: None,
            status_note: None,
            exit_note: None,
            request_timeout,
        }
    }

    fn send(&mut self, event: AppEvent) {
        let params = AppEventParams {
            surface: self.surface.clone(),
            session: self.writer.session_token().to_owned(),
            state_scope: self
                .ui
                .view()
                .map(|view| view.state_scope.clone())
                .unwrap_or_default(),
            revision: self.ui.view().map_or(0, |view| view.revision),
            focus_ticket: None,
            event,
        };
        if let Err(error) = params.validate() {
            self.ui.delivery_failed(error);
            self.dirty = true;
            return;
        }
        let wire = serde_json::json!({"kind":"App","payload":params});
        if params.event.reliable() {
            if self.pending.len() >= MAX_OUTSTANDING_REQUESTS {
                self.ui.delivery_failed("too many unacknowledged events");
                self.dirty = true;
                return;
            }
            match self.writer.request(PluginCallback::OnEvent, wire) {
                Ok(id) => {
                    if let AppEvent::Submit(submission) = &params.event {
                        self.ui
                            .mark_submitted(&submission.widget, &submission.instance);
                    }
                    self.pending.insert(
                        id,
                        Pending {
                            event: params,
                            deadline: Instant::now() + self.request_timeout,
                        },
                    );
                }
                Err(error) => {
                    if let AppEvent::Submit(submission) = &params.event {
                        self.ui.submission_failed(
                            &params.state_scope,
                            &submission.widget,
                            &submission.instance,
                            &error.to_string(),
                        );
                    } else {
                        self.ui
                            .delivery_failed(format!("Input was not delivered: {error}"));
                    }
                }
            }
        } else {
            let result = match &params.event {
                AppEvent::Change(change) => self.writer.notify_coalesced(
                    PluginCallback::OnEvent,
                    &format!(
                        "{}:change:{}:{}",
                        self.surface, params.state_scope, change.widget
                    ),
                    wire,
                ),
                AppEvent::Select(selection) => self.writer.notify_coalesced(
                    PluginCallback::OnEvent,
                    &format!("{}:select:{}", self.surface, selection.widget),
                    wire,
                ),
                AppEvent::Resize { widget, .. } => self.writer.notify_coalesced(
                    PluginCallback::OnEvent,
                    &format!("{}:resize:{widget}", self.surface),
                    wire,
                ),
                AppEvent::Visibility { .. } | AppEvent::Focus { .. } | AppEvent::Closed => {
                    self.writer.notify_control(PluginCallback::OnEvent, wire)
                }
                _ => self.writer.notify(PluginCallback::OnEvent, wire),
            };
            if let Err(error) = result {
                self.ui
                    .delivery_failed(format!("Input was not delivered: {error}"));
            }
        }
        self.dirty = true;
    }

    fn apply_intents(&mut self, intents: Vec<AppEvent>) {
        for event in intents {
            self.send(event);
        }
    }

    fn handle_response(&mut self, response: RpcResponse) {
        let Some(pending) = self.pending.remove(&response.id) else {
            return;
        };
        // A Submit marked its form pending when it was sent; every outcome
        // (error, malformed or good acknowledgment) must release it, or the
        // form refuses resubmission with "A submission is still pending".
        if let AppEvent::Submit(submission) = &pending.event.event {
            if let Some(error) = response.error {
                let message = if error.message.is_empty() {
                    "Submission failed; outcome unknown".to_string()
                } else {
                    error.message
                };
                self.ui.acknowledge(
                    &pending.event.state_scope,
                    &submission.widget,
                    &submission.instance,
                    submission.draft_version,
                    &submission.values,
                    &AppEventResult {
                        message,
                        ..Default::default()
                    },
                    false,
                );
            } else if let Some(result) = response
                .result
                .filter(serde_json::Value::is_object)
                .and_then(|value| serde_json::from_value::<AppEventResult>(value).ok())
            {
                self.ui.acknowledge(
                    &pending.event.state_scope,
                    &submission.widget,
                    &submission.instance,
                    submission.draft_version,
                    &submission.values,
                    &result,
                    true,
                );
            } else {
                self.ui.submission_failed(
                    &pending.event.state_scope,
                    &submission.widget,
                    &submission.instance,
                    "Malformed acknowledgment; outcome unknown",
                );
            }
        } else if let Some(error) = response.error {
            self.ui.delivery_failed(error.message);
        }
        self.dirty = true;
    }
}

/// Queue one session event and pulse the harness only on the first unseen change.
pub(super) fn on_session_event(
    inbox: &Mutex<Inbox>,
    surface: &str,
    hook: &ChangeHook,
    event: SessionEvent,
) {
    let should_signal = {
        let mut inbox = inbox.lock().unwrap_or_else(|error| error.into_inner());
        match event {
            SessionEvent::Message(message)
                if message.method == "update"
                    && message
                        .params
                        .get("surface")
                        .and_then(serde_json::Value::as_str)
                        == Some(surface) =>
            {
                let view = message
                    .params
                    .get("app")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<AppView>(value).ok());
                match view {
                    Some(view) if view.validate().is_ok() => {
                        inbox.sequence = inbox.sequence.saturating_add(1);
                        inbox.latest_view = Some((inbox.sequence, view));
                    }
                    _ => {
                        inbox.sequence = inbox.sequence.saturating_add(1);
                        inbox.rejected_views = inbox.rejected_views.saturating_add(1);
                        inbox.transient_note = Some((
                            inbox.sequence,
                            format!("{} invalid plugin view(s) rejected", inbox.rejected_views),
                        ));
                    }
                }
            }
            SessionEvent::Message(message) => {
                if let Some(id) = message.id {
                    push_event(&mut inbox, Incoming::Request { id });
                }
            }
            SessionEvent::Response(response) => {
                push_event(&mut inbox, Incoming::Response(response))
            }
            SessionEvent::Junk(_) => push_event(&mut inbox, Incoming::Junk),
            SessionEvent::Exit { code } => inbox.exited = Some(code),
        }
        let changed = inbox.latest_view.is_some()
            || !inbox.events.is_empty()
            || !inbox.requests.is_empty()
            || inbox.rejected_views > 0
            || inbox.request_overflow
            || inbox.exited.is_some();
        let signal = changed && !inbox.signalled;
        if signal {
            inbox.signalled = true;
        }
        signal
    };
    if should_signal {
        hook();
    }
}

fn push_event(inbox: &mut Inbox, event: Incoming) {
    if matches!(&event, Incoming::Request { .. }) && inbox.requests.len() >= MAX_PENDING_EVENTS {
        inbox.request_overflow = true;
        inbox.dropped = inbox.dropped.saturating_add(1);
        inbox.sequence = inbox.sequence.saturating_add(1);
        inbox.transient_note = Some((inbox.sequence, format!("{} events dropped", inbox.dropped)));
        return;
    }
    let queued = match &event {
        Incoming::Request { .. } => inbox.requests.len(),
        Incoming::Response(_) | Incoming::Junk => inbox.events.len(),
    };
    if queued >= MAX_PENDING_EVENTS {
        inbox.dropped = inbox.dropped.saturating_add(1);
        inbox.sequence = inbox.sequence.saturating_add(1);
        inbox.transient_note = Some((inbox.sequence, format!("{} events dropped", inbox.dropped)));
        return;
    }
    match event {
        Incoming::Request { id } => inbox.requests.push_back(id),
        other => inbox.events.push_back(other),
    }
}

/// Queue newly arrived host-call ids behind denials already waiting for writer
/// capacity. Returns true when the total would exceed the bounded request
/// budget, so the caller closes the session instead of letting a flooding
/// plugin grow memory without limit across pumps.
fn enqueue_denials(pending: &mut VecDeque<u64>, requests: VecDeque<u64>) -> bool {
    if pending.len().saturating_add(requests.len()) > MAX_PENDING_EVENTS {
        return true;
    }
    pending.extend(requests);
    false
}

fn admit_denials(
    pending: &mut VecDeque<u64>,
    mut respond: impl FnMut(&RpcResponse) -> Result<(), thegn_svc::plugin::session::SessionFailure>,
) -> Result<(), thegn_svc::plugin::session::SessionFailure> {
    while let Some(id) = pending.front().copied() {
        let response = RpcResponse::err(
            id,
            RpcError::new(RpcErrorCode::Denied, "plugin preview grants no host calls"),
        );
        respond(&response)?;
        pending.pop_front();
    }
    Ok(())
}

impl AppTile for LiveTile {
    fn id(&self) -> &str {
        "plugin-preview"
    }

    fn title(&self) -> String {
        "Plugin preview (live)".into()
    }

    fn pump(&mut self) -> bool {
        let (
            latest_view,
            events,
            requests,
            request_overflow,
            _rejected,
            _dropped,
            transient_note,
            exited,
        ) = {
            let mut inbox = self.inbox.lock().unwrap_or_else(|error| error.into_inner());
            inbox.signalled = false;
            (
                inbox.latest_view.take(),
                std::mem::take(&mut inbox.events),
                std::mem::take(&mut inbox.requests),
                std::mem::take(&mut inbox.request_overflow),
                std::mem::take(&mut inbox.rejected_views),
                std::mem::take(&mut inbox.dropped),
                std::mem::take(&mut inbox.transient_note),
                inbox.exited.take(),
            )
        };
        let mut changed = false;
        let view_sequence = latest_view.as_ref().map(|(sequence, _)| *sequence);
        if let Some((sequence, view)) = latest_view {
            match self.ui.replace_view(view) {
                Ok(()) => {
                    if transient_note
                        .as_ref()
                        .is_none_or(|(note_sequence, _)| *note_sequence <= sequence)
                    {
                        self.status_note = None;
                    }
                }
                Err(error) => self.ui.delivery_failed(error),
            }
            changed = true;
        }
        let had_requests = !requests.is_empty();
        let request_overflow =
            request_overflow || enqueue_denials(&mut self.pending_denials, requests);
        if request_overflow {
            self.writer.close();
            self.pending_denials.clear();
            self.denial_retry_at = None;
            self.status_note =
                Some("plugin preview host-call queue exhausted; session closed".into());
            changed = true;
        } else {
            let has_pending_denials = !self.pending_denials.is_empty();
            let writer = &self.writer;
            match admit_denials(&mut self.pending_denials, |response| {
                writer.respond(response)
            }) {
                Ok(()) => self.denial_retry_at = None,
                Err(thegn_svc::plugin::session::SessionFailure::Full) => {
                    self.denial_retry_at = Some(Instant::now() + Duration::from_millis(10));
                }
                Err(error) => {
                    self.writer.close();
                    self.pending_denials.clear();
                    self.denial_retry_at = None;
                    self.ui.delivery_failed(format!(
                        "plugin preview could not deny host call; session closed: {error}"
                    ));
                }
            }
            changed |= had_requests || has_pending_denials;
        }
        for event in events {
            match event {
                Incoming::Response(response) => self.handle_response(response),
                // Requests are routed to `Inbox::requests` by `push_event`.
                Incoming::Junk | Incoming::Request { .. } => changed = true,
            }
        }
        if !request_overflow
            && let Some((sequence, note)) = transient_note
            && view_sequence.is_none_or(|view_sequence| sequence > view_sequence)
        {
            self.status_note = Some(note);
            changed = true;
        }
        if let Some(code) = exited {
            self.exit_note = Some(format!("plugin exited (code {code:?}); Ctrl+Q closes"));
            changed = true;
        }
        let now = Instant::now();
        let expired = self
            .pending
            .iter()
            .filter_map(|(id, pending)| (pending.deadline <= now).then_some(*id))
            .collect::<Vec<_>>();
        for id in expired {
            if let Some(pending) = self.pending.remove(&id) {
                if let AppEvent::Submit(submission) = &pending.event.event {
                    self.ui.submission_failed(
                        &pending.event.state_scope,
                        &submission.widget,
                        &submission.instance,
                        "Outcome unknown: no acknowledgment within 10 s",
                    );
                } else {
                    self.ui
                        .delivery_failed("Outcome unknown: no acknowledgment within 10 s");
                }
                changed = true;
            }
        }
        if changed {
            self.dirty = true;
        }
        changed
    }

    fn wants_redraw(&self) -> bool {
        self.dirty
    }

    fn handle_input(&mut self, event: InputEvent) -> InputResult {
        if matches!(&event, InputEvent::Key { key: Key::Char('q'), modifiers } if modifiers.ctrl) {
            return InputResult::Exit;
        }
        let outcome = self.ui.input(event);
        self.apply_intents(outcome.intents);
        self.dirty = true;
        outcome.result
    }

    fn render(&mut self, area: Rect, buffer: &mut Buffer) {
        self.area = area;
        let intents = self.ui.prepare(area);
        self.apply_intents(intents);
        self.ui.paint(buffer);
        self.dirty = false;
    }

    fn cursor(&self) -> Option<(u16, u16)> {
        self.ui.cursor()
    }

    fn status_line(&self) -> Option<String> {
        self.exit_note
            .clone()
            .or_else(|| self.status_note.clone())
            .or_else(|| {
                self.ui
                    .view()
                    .is_none()
                    .then(|| "waiting for the plugin's first view".into())
            })
            .or_else(|| self.ui.status_line())
    }

    fn on_resize(&mut self, width: u16, height: u16) {
        self.area = Rect::new(0, 0, width, height);
        let intents = self.ui.prepare(self.area);
        self.apply_intents(intents);
        self.dirty = true;
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|pending| pending.deadline)
            .chain(self.denial_retry_at)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use thegn_core::plugin_app::AppEvent;
    use thegn_svc::plugin::{ResidentSession, ResidentSupervisor};

    #[allow(
        clippy::disallowed_macros,
        reason = "report when the optional Python runtime is unavailable"
    )]
    #[expect(
        clippy::disallowed_methods,
        reason = "probe whether the optional Python runtime is installed"
    )]
    fn python_available() -> bool {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: python3 is not installed");
            false
        } else {
            true
        }
    }

    struct Harness {
        _temp: tempfile::TempDir,
        runtime: tokio::runtime::Runtime,
        supervisor: ResidentSupervisor,
        session: ResidentSession,
        writer: SessionWriter,
        tile: LiveTile,
        updates: mpsc::Receiver<()>,
    }

    impl Harness {
        fn new(mode: &str) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let command = if mode == "request" {
                let script = temp.path().join("request.py");
                std::fs::write(
                    &script,
                    r#"import json, sys
print(json.dumps({"id":7,"method":"host.call","params":{"capability":"sessions.list","params":{}}}), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    if message.get("id") == 7:
        denied = message.get("error", {}).get("code") == "denied"
        app = {"state_scope":"fixture","revision":1,"status":"Synthetic","root":{"kind":"text","id":"text","title":"Fixture","text":"denied" if denied else "allowed"}}
        print(json.dumps({"method":"update","params":{"surface":"fixture.workspace","app":app}}), flush=True)
    if message.get("method") == "deactivate":
        break
"#,
                )
                .unwrap();
                vec!["python3".to_string(), script.display().to_string()]
            } else if mode == "denial-backpressure" {
                let script = temp.path().join("denial_backpressure.py");
                std::fs::write(
                    &script,
                    r#"import json, pathlib, sys, time
result = pathlib.Path(__file__).with_name("denials.txt")
for request_id in range(1, 71):
    print(json.dumps({"id":request_id,"method":"host.call","params":{"capability":"sessions.list","params":{}}}), flush=True)
time.sleep(1.5)
for line in sys.stdin:
    message = json.loads(line)
    if message.get("id") in range(1, 71) and "error" in message:
        with result.open("a") as output:
            output.write(str(message["id"]) + "\n")
    if message.get("method") == "deactivate":
        break
"#,
                )
                .unwrap();
                vec!["python3".to_string(), script.display().to_string()]
            } else if mode == "junk-then-request" {
                // More junk than the inbox holds, then a host call: the call must
                // still be answered (THE-3306).
                let script = temp.path().join("junk_then_request.py");
                std::fs::write(
                    &script,
                    r#"import json, sys
for n in range(300):
    print("junk line %d" % n, flush=True)
print(json.dumps({"id":7,"method":"host.call","params":{"capability":"sessions.list","params":{}}}), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    if message.get("id") == 7:
        denied = message.get("error", {}).get("code") == "denied"
        app = {"state_scope":"fixture","revision":1,"status":"Synthetic","root":{"kind":"text","id":"text","title":"Fixture","text":"denied" if denied else "allowed"}}
        print(json.dumps({"method":"update","params":{"surface":"fixture.workspace","app":app}}), flush=True)
    if message.get("method") == "deactivate":
        break
"#,
                )
                .unwrap();
                vec!["python3".to_string(), script.display().to_string()]
            } else if mode == "view-then-crash" {
                let script = temp.path().join("view_then_crash.py");
                std::fs::write(
                    &script,
                    r#"import json
app = {"state_scope":"fixture","revision":1,"status":"Synthetic","root":{"kind":"text","id":"text","title":"Fixture","text":"Ready"}}
print(json.dumps({"method":"update","params":{"surface":"fixture.workspace","app":app}}), flush=True)
raise SystemExit(3)
"#,
                )
                .unwrap();
                vec!["python3".to_string(), script.display().to_string()]
            } else {
                let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../examples/plugins/fixtures/fault.py");
                vec![
                    "python3".to_string(),
                    script.display().to_string(),
                    "--mode".to_string(),
                    mode.to_string(),
                ]
            };
            let manifest = format!(
                "id = \"live_tile_test\"\nname = \"Live tile test\"\nversion = \"0.1.0\"\napi = \"0.5.0\"\nmode = \"resident\"\ncapabilities = [\"surface:app\"]\ncommand = {}\n\n[[contributions]]\nid = \"workspace\"\nextension_point = \"AppTab\"\nlabel = \"Live\"\nsurface = \"fixture.workspace\"\n",
                serde_json::to_value(&command).unwrap(),
            );
            std::fs::write(temp.path().join("plugin.toml"), manifest).unwrap();
            let (plugin, surface) = super::super::live::load_plugin(temp.path()).unwrap();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let supervisor = ResidentSupervisor::new(runtime.handle().clone());
            let inbox = Arc::new(Mutex::new(Inbox::default()));
            let callback_inbox = inbox.clone();
            let (update_tx, updates) = mpsc::channel();
            let hook: ChangeHook = Arc::new(move || {
                update_tx.send(()).unwrap_or_default(); // best-effort: the preview loop is gone once the tile closes
            });
            let callback_hook = hook.clone();
            let callback_surface = surface.clone();
            let session = ResidentSession::spawn(
                &supervisor,
                "live_tile_test",
                &plugin.spec.command,
                &BTreeMap::new(),
                plugin.effective_cwd().as_deref(),
                move |event| {
                    on_session_event(&callback_inbox, &callback_surface, &callback_hook, event);
                },
            )
            .unwrap();
            let writer = session.writer();
            writer
                .notify_control(
                    PluginCallback::Activate,
                    serde_json::json!({
                        "api": thegn_core::plugin_api::API_VERSION,
                        "session": writer.session_token(),
                        "granted": ["surface:app"],
                        "background": false
                    }),
                )
                .unwrap();
            let tile = LiveTile::new(surface, writer.clone(), inbox, REQUEST_ACK_TIMEOUT);
            Self {
                _temp: temp,
                runtime,
                supervisor,
                session,
                writer,
                tile,
                updates,
            }
        }

        fn wait_for_change(&self) {
            self.updates
                .recv_timeout(Duration::from_secs(3))
                .expect("plugin should signal a session event");
        }

        fn close(self) {
            super::super::live::close_session(
                self.runtime,
                self.supervisor,
                self.session,
                &self.writer,
            )
            .unwrap();
        }
    }

    fn view(revision: u64) -> AppView {
        AppView {
            state_scope: "fixture".into(),
            revision,
            status: "Synthetic".into(),
            root: thegn_core::plugin_app::Widget::Text {
                id: "text".into(),
                title: "Fixture".into(),
                text: format!("revision {revision}"),
            },
        }
    }

    fn update_message(view: AppView) -> thegn_svc::plugin::SessionEvent {
        thegn_svc::plugin::SessionEvent::Message(thegn_core::plugin_api::RpcMessage {
            id: None,
            method: "update".into(),
            params: serde_json::json!({"surface":"fixture.workspace", "app":view}),
        })
    }

    #[test]
    fn live_tile_pump_applies_the_first_view_and_pulses_the_hook_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let hook: ChangeHook = {
            let calls = calls.clone();
            Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
            })
        };
        let inbox = Mutex::new(Inbox::default());
        on_session_event(&inbox, "fixture.workspace", &hook, update_message(view(1)));
        on_session_event(&inbox, "fixture.workspace", &hook, update_message(view(2)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        if !python_available() {
            return;
        }
        let mut harness = Harness::new("normal");
        harness.wait_for_change();
        assert!(harness.tile.pump());
        assert_eq!(harness.tile.ui.view().unwrap().revision, 1);
        harness.close();
    }

    #[test]
    fn live_tile_coalesces_a_view_flood_to_the_newest_revision() {
        let inbox = Mutex::new(Inbox::default());
        let hook: ChangeHook = Arc::new(|| {});
        for revision in 1..=2_000 {
            on_session_event(
                &inbox,
                "fixture.workspace",
                &hook,
                update_message(view(revision)),
            );
        }
        assert_eq!(
            inbox
                .lock()
                .unwrap()
                .latest_view
                .as_ref()
                .unwrap()
                .1
                .revision,
            2_000
        );
        if !python_available() {
            return;
        }
        // fault.py's flood mode emits revision 1, then 2..=2001: the newest revision is 2001. Waiting for 2000
        // only passed when a pump happened to land between the last two lines; coalescing past it failed the push.
        let mut harness = Harness::new("flood");
        harness.wait_for_change();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            harness.tile.pump();
            if harness
                .tile
                .ui
                .view()
                .is_some_and(|view| view.revision == 2_001)
            {
                break;
            }
            harness
                .updates
                .recv_timeout(Duration::from_millis(20))
                .unwrap_or_default();
        }
        assert_eq!(harness.tile.ui.view().unwrap().revision, 2_001);
        harness.close();
    }

    #[test]
    fn live_tile_denies_plugin_requests() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("request");
        harness.wait_for_change();
        harness.tile.pump();
        for _ in 0..50 {
            if harness.tile.pump()
                && harness
                    .tile
                    .ui
                    .view()
                    .is_some_and(|view| matches!(&view.root, thegn_core::plugin_app::Widget::Text { text, .. } if text == "denied"))
            {
                break;
            }
            harness
                .updates
                .recv_timeout(Duration::from_millis(20))
                .unwrap_or_default();
        }
        assert!(matches!(
            &harness.tile.ui.view().unwrap().root,
            thegn_core::plugin_app::Widget::Text { text, .. } if text == "denied"
        ));
        harness.close();
    }

    #[test]
    fn live_tile_exit_marks_the_status_and_keeps_the_last_view() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("view-then-crash");
        harness.wait_for_change();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            harness.tile.pump();
            if harness
                .tile
                .status_line()
                .is_some_and(|status| status.contains("plugin exited"))
            {
                break;
            }
            harness
                .updates
                .recv_timeout(Duration::from_millis(20))
                .unwrap_or_default();
        }
        assert_eq!(harness.tile.ui.view().unwrap().revision, 1);
        assert!(
            harness
                .tile
                .status_line()
                .unwrap()
                .contains("plugin exited")
        );
        harness.close();
    }

    #[test]
    fn live_tile_forwards_input_events_to_the_plugin() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("normal");
        harness.wait_for_change();
        harness.tile.pump();
        harness.tile.send(AppEvent::Invoke { id: "run".into() });
        for _ in 0..50 {
            if harness.tile.pump() && harness.tile.pending.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            harness.tile.pending.is_empty(),
            "plugin response should be processed"
        );
        harness.close();
    }

    #[test]
    fn live_tile_reliable_event_times_out_without_an_acknowledgment() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("no-read");
        harness.tile.send(AppEvent::Invoke { id: "run".into() });
        assert_eq!(harness.tile.pending.len(), 1);
        assert!(harness.tile.next_deadline().unwrap() >= Instant::now() + Duration::from_secs(9));
        for pending in harness.tile.pending.values_mut() {
            pending.deadline = Instant::now() - Duration::from_millis(1);
        }
        harness.tile.pump();
        assert!(harness.tile.pending.is_empty());
        assert!(
            harness
                .tile
                .ui
                .status_line()
                .unwrap()
                .contains("Outcome unknown")
        );
        harness.close();
    }

    fn submit_once(tile: &mut LiveTile) -> u64 {
        let before = tile.pending.keys().copied().collect::<Vec<_>>();
        tile.handle_input(InputEvent::Key {
            key: Key::Enter,
            modifiers: tg_kit::Modifiers {
                ctrl: true,
                alt: false,
                shift: false,
            },
        });
        let added = tile
            .pending
            .keys()
            .copied()
            .filter(|id| !before.contains(id))
            .collect::<Vec<_>>();
        assert_eq!(added.len(), 1, "status: {:?}", tile.ui.status_line());
        added[0]
    }

    #[test]
    fn live_tile_error_or_malformed_ack_releases_the_pending_submission() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("no-read");
        let form: AppView = serde_json::from_value(serde_json::json!({
            "state_scope": "fixture",
            "revision": 1,
            "root": {"kind": "form", "id": "edit", "instance": "1", "title": "Edit",
                     "fields": [{"id": "title", "label": "Title", "value": "x"}],
                     "submit": "Save"}
        }))
        .unwrap();
        harness.tile.ui.replace_view(form).unwrap();
        harness.tile.on_resize(50, 15);

        // An error acknowledgment must release the form for resubmission.
        let id = submit_once(&mut harness.tile);
        harness.tile.handle_response(RpcResponse::err(
            id,
            RpcError::new(RpcErrorCode::Denied, "refused by plugin"),
        ));
        assert!(harness.tile.pending.is_empty());
        // So must a malformed acknowledgment.
        let id = submit_once(&mut harness.tile);
        harness
            .tile
            .handle_response(RpcResponse::ok(id, serde_json::json!("not a result")));
        assert!(harness.tile.pending.is_empty());
        let id = submit_once(&mut harness.tile);
        harness
            .tile
            .handle_response(RpcResponse::ok(id, serde_json::json!({})));
        assert!(harness.tile.pending.is_empty());
        harness.close();
    }

    #[test]
    fn live_tile_empty_submit_error_replaces_pending_status_and_allows_resubmit() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("no-read");
        let form: AppView = serde_json::from_value(serde_json::json!({
            "state_scope": "fixture",
            "revision": 1,
            "root": {"kind": "form", "id": "edit", "instance": "1", "title": "Edit",
                     "fields": [{"id": "title", "label": "Title", "value": "x"}],
                     "submit": "Save"}
        }))
        .unwrap();
        harness.tile.ui.replace_view(form).unwrap();
        harness.tile.on_resize(50, 15);

        let id = submit_once(&mut harness.tile);
        harness.tile.handle_input(InputEvent::Key {
            key: Key::Enter,
            modifiers: tg_kit::Modifiers {
                ctrl: true,
                alt: false,
                shift: false,
            },
        });
        assert!(
            harness
                .tile
                .status_line()
                .is_some_and(|status| status.contains("submission is still pending"))
        );

        harness.tile.handle_response(RpcResponse::err(
            id,
            RpcError::new(RpcErrorCode::Denied, ""),
        ));
        assert!(
            harness
                .tile
                .status_line()
                .is_some_and(|status| status.contains("Submission failed; outcome unknown"))
        );
        assert!(harness.tile.pending.is_empty());
        submit_once(&mut harness.tile);
        harness.close();
    }

    #[test]
    fn live_tile_non_object_submit_ack_preserves_dirty_draft_and_allows_resubmit() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("no-read");
        let form: AppView = serde_json::from_value(serde_json::json!({
            "state_scope": "fixture",
            "revision": 1,
            "root": {"kind": "form", "id": "edit", "instance": "1", "title": "Edit",
                     "fields": [{"id": "title", "label": "Title", "value": "x"}],
                     "submit": "Save"}
        }))
        .unwrap();
        harness.tile.ui.replace_view(form).unwrap();
        harness.tile.on_resize(50, 15);
        harness.tile.handle_input(InputEvent::Key {
            key: Key::Char('!'),
            modifiers: tg_kit::Modifiers::NONE,
        });
        assert_eq!(harness.tile.ui.dirty_records(), 1);

        let id = submit_once(&mut harness.tile);
        harness
            .tile
            .handle_response(RpcResponse::ok(id, serde_json::json!([])));
        assert!(harness.tile.pending.is_empty());
        assert!(
            harness
                .tile
                .status_line()
                .is_some_and(|status| status.contains("Malformed acknowledgment; outcome unknown"))
        );
        assert_eq!(harness.tile.ui.dirty_records(), 1);
        submit_once(&mut harness.tile);
        harness.close();
    }

    #[test]
    fn live_tile_ctrl_q_exits() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("normal");
        assert_eq!(
            harness.tile.handle_input(InputEvent::Key {
                key: Key::Char('q'),
                modifiers: tg_kit::Modifiers {
                    ctrl: true,
                    alt: false,
                    shift: false,
                },
            }),
            InputResult::Exit
        );
        harness.close();
    }

    fn shows_denied(tile: &LiveTile) -> bool {
        tile.ui.view().is_some_and(|view| {
            matches!(&view.root, thegn_core::plugin_app::Widget::Text { text, .. } if text == "denied")
        })
    }

    #[test]
    fn live_tile_queue_keeps_requests_behind_a_junk_flood() {
        let mut inbox = Inbox::default();
        for _ in 0..300 {
            push_event(&mut inbox, Incoming::Junk);
        }
        push_event(&mut inbox, Incoming::Request { id: 7 });
        assert_eq!(inbox.events.len(), MAX_PENDING_EVENTS);
        assert_eq!(inbox.requests, VecDeque::from([7]));
        assert_eq!(inbox.dropped, (300 - MAX_PENDING_EVENTS) as u64);
    }

    #[test]
    fn live_tile_answers_a_request_sent_after_a_junk_flood() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("junk-then-request");
        // The first pump must not free inbox slots until the entire burst lands.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let inbox = harness.tile.inbox.lock().unwrap();
            if inbox.events.len() == MAX_PENDING_EVENTS
                && inbox.dropped == (300 - MAX_PENDING_EVENTS) as u64
                && inbox.requests.len() == 1
            {
                break;
            }
            drop(inbox);
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let inbox = harness.tile.inbox.lock().unwrap();
            assert_eq!(
                inbox.events.len(),
                MAX_PENDING_EVENTS,
                "junk burst reached the inbox"
            );
            assert_eq!(inbox.dropped, (300 - MAX_PENDING_EVENTS) as u64);
            assert_eq!(
                inbox.requests.len(),
                1,
                "host call arrived before the first pump"
            );
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !shows_denied(&harness.tile) {
            harness.tile.pump();
            harness
                .updates
                .recv_timeout(Duration::from_millis(20))
                .unwrap_or_default();
        }
        assert!(
            shows_denied(&harness.tile),
            "the host call behind the junk flood must get its denied reply"
        );
        harness.close();
    }

    #[test]
    fn live_tile_clears_rejection_before_a_later_valid_view_in_the_same_pump() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("no-read");
        let hook: ChangeHook = Arc::new(|| {});
        let inbox = harness.tile.inbox.clone();
        let mut invalid = view(1);
        invalid.root = thegn_core::plugin_app::Widget::Text {
            id: String::new(),
            title: "Fixture".into(),
            text: "bad".into(),
        };
        on_session_event(&inbox, "fixture.workspace", &hook, update_message(invalid));
        on_session_event(&inbox, "fixture.workspace", &hook, update_message(view(2)));
        harness.tile.pump();
        assert_eq!(harness.tile.ui.view().unwrap().revision, 2);
        assert!(
            !harness
                .tile
                .status_line()
                .unwrap_or_default()
                .contains("invalid plugin view(s) rejected")
        );

        harness.tile.pending.insert(
            99,
            Pending {
                event: AppEventParams {
                    surface: "fixture.workspace".into(),
                    session: "fixture".into(),
                    state_scope: "fixture".into(),
                    revision: 2,
                    focus_ticket: None,
                    event: AppEvent::Focus { focused: true },
                },
                deadline: Instant::now() + Duration::from_secs(5),
            },
        );
        on_session_event(
            &inbox,
            "fixture.workspace",
            &hook,
            thegn_svc::plugin::SessionEvent::Response(RpcResponse::err(
                99,
                RpcError::new(RpcErrorCode::Other, "later delivery failure"),
            )),
        );
        harness.tile.pump();
        assert!(
            harness
                .tile
                .status_line()
                .unwrap()
                .contains("later delivery failure")
        );
        harness.close();
    }

    #[test]
    fn live_tile_valid_view_clears_a_transient_status_note() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("no-read");
        let hook: ChangeHook = Arc::new(|| {});
        let inbox = harness.tile.inbox.clone();
        let mut invalid = view(1);
        invalid.root = thegn_core::plugin_app::Widget::Text {
            id: String::new(),
            title: "Fixture".into(),
            text: "bad".into(),
        };
        on_session_event(&inbox, "fixture.workspace", &hook, update_message(invalid));
        harness.tile.pump();
        assert!(
            harness
                .tile
                .status_line()
                .unwrap()
                .contains("invalid plugin view(s) rejected")
        );

        on_session_event(&inbox, "fixture.workspace", &hook, update_message(view(2)));
        harness.tile.pump();
        harness.tile.ui.delivery_failed("later delivery failure");
        assert!(
            harness
                .tile
                .status_line()
                .unwrap()
                .contains("later delivery failure"),
            "a valid view must clear the rejected-view note so later diagnostics show"
        );

        on_session_event(
            &inbox,
            "fixture.workspace",
            &hook,
            thegn_svc::plugin::SessionEvent::Exit { code: Some(3) },
        );
        harness.tile.pump();
        on_session_event(&inbox, "fixture.workspace", &hook, update_message(view(3)));
        harness.tile.pump();
        assert!(
            harness
                .tile
                .status_line()
                .unwrap()
                .contains("plugin exited"),
            "the exit note stays sticky"
        );
        harness.close();
    }

    #[test]
    fn live_tile_queue_is_bounded() {
        let mut inbox = Inbox::default();
        for _ in 0..(MAX_PENDING_EVENTS + 9) {
            push_event(&mut inbox, Incoming::Junk);
        }
        assert_eq!(inbox.events.len(), MAX_PENDING_EVENTS);
        assert_eq!(inbox.dropped, 9);
    }

    #[test]
    fn live_tile_request_overflow_marks_an_explicit_session_failure() {
        let mut inbox = Inbox::default();
        for id in 0..=MAX_PENDING_EVENTS as u64 {
            push_event(&mut inbox, Incoming::Request { id });
        }
        assert_eq!(inbox.requests.len(), MAX_PENDING_EVENTS);
        assert!(inbox.request_overflow);
        assert_eq!(inbox.dropped, 1);
    }

    #[test]
    fn live_tile_pending_denials_are_bounded_across_pumps() {
        let mut pending = VecDeque::new();
        assert!(!enqueue_denials(
            &mut pending,
            (0..MAX_PENDING_EVENTS as u64).collect()
        ));
        assert_eq!(pending.len(), MAX_PENDING_EVENTS);
        assert!(enqueue_denials(&mut pending, VecDeque::from_iter([9_999])));
        assert_eq!(pending.len(), MAX_PENDING_EVENTS);
    }

    #[test]
    fn live_tile_closes_the_session_when_pending_denials_exhaust_the_queue() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("no-read");
        harness.tile.pending_denials = (0..MAX_PENDING_EVENTS as u64).collect();
        {
            let mut inbox = harness.tile.inbox.lock().unwrap();
            push_event(&mut inbox, Incoming::Request { id: 9_999 });
        }
        harness.tile.pump();
        assert!(harness.writer.is_closed());
        assert!(harness.tile.pending_denials.is_empty());
        assert!(
            harness
                .tile
                .status_line()
                .unwrap()
                .contains("queue exhausted; session closed")
        );
        harness.close();
    }

    #[test]
    fn live_tile_closes_the_session_when_request_inbox_exhausts() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("no-read");
        {
            let mut inbox = harness.tile.inbox.lock().unwrap();
            for id in 0..=MAX_PENDING_EVENTS as u64 {
                push_event(&mut inbox, Incoming::Request { id });
            }
        }
        harness.tile.pump();
        assert!(harness.writer.is_closed());
        assert!(
            harness
                .tile
                .status_line()
                .unwrap()
                .contains("queue exhausted; session closed")
        );
        harness.close();
    }

    #[test]
    fn live_tile_keeps_denials_pending_until_writer_capacity_returns() {
        let mut pending = VecDeque::from_iter(0..70);
        let mut accepted = Vec::new();
        let mut available = 0;
        let first = admit_denials(&mut pending, |response| {
            if available == 0 {
                return Err(thegn_svc::plugin::session::SessionFailure::Full);
            }
            available -= 1;
            accepted.push(response.id);
            Ok(())
        });
        assert_eq!(first, Err(thegn_svc::plugin::session::SessionFailure::Full));
        assert_eq!(pending.len(), 70, "Full must not discard the first request");

        available = 32;
        assert_eq!(
            admit_denials(&mut pending, |response| {
                if available == 0 {
                    return Err(thegn_svc::plugin::session::SessionFailure::Full);
                }
                available -= 1;
                accepted.push(response.id);
                Ok(())
            }),
            Err(thegn_svc::plugin::session::SessionFailure::Full)
        );
        assert_eq!(accepted, (0..32).collect::<Vec<_>>());
        assert_eq!(pending, VecDeque::from_iter(32..70));

        available = 38; // exactly the 38 requests still pending
        admit_denials(&mut pending, |response| {
            if available == 0 {
                return Err(thegn_svc::plugin::session::SessionFailure::Full);
            }
            available -= 1;
            accepted.push(response.id);
            Ok(())
        })
        .unwrap();
        assert!(pending.is_empty());
        assert_eq!(accepted, (0..70).collect::<Vec<_>>());
    }

    #[test]
    fn live_tile_retries_every_denial_after_the_session_writer_fills() {
        if !python_available() {
            return;
        }
        let mut harness = Harness::new("denial-backpressure");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if harness.tile.inbox.lock().unwrap().requests.len() == 70 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(harness.tile.inbox.lock().unwrap().requests.len(), 70);

        let filler = serde_json::json!({"padding":"x".repeat(800_000)});
        let mut admitted = 0;
        loop {
            match harness
                .writer
                .notify_control(PluginCallback::OnEvent, filler.clone())
            {
                Ok(()) => admitted += 1,
                Err(thegn_svc::plugin::session::SessionFailure::Full) => break,
                Err(error) => panic!("writer fill failed: {error}"),
            }
        }
        assert!(admitted > 0, "the fixture must occupy the outbound writer");
        harness.tile.pump();
        assert!(
            !harness.tile.pending_denials.is_empty(),
            "denials that hit Full remain pending"
        );

        let recorded = harness._temp.path().join("denials.txt");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ids = Vec::new();
        while Instant::now() < deadline {
            harness.tile.pump();
            ids = std::fs::read_to_string(&recorded)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.parse::<u64>().ok())
                .collect();
            if ids.len() == 70 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        ids.sort_unstable();
        assert_eq!(ids, (1..=70).collect::<Vec<_>>());
        assert!(harness.tile.pending_denials.is_empty());
        harness.close();
    }
}
