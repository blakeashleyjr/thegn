//! Slack Socket Mode event normalization (THE-2734-S1).
//!
//! The daemon owns connection and run lifecycle. This adapter consumes frames
//! from an established Socket Mode connection, acknowledges envelopes, and
//! emits normalized mention/reply events without starting work.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use serde::Deserialize;
use thegn_core::config::SlackSocketConfig;
use tokio_tungstenite::tungstenite::Message;

const MAX_DELIVERIES: usize = 4096;
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OPEN_BODY: usize = 64 * 1024;

/// A normalized Slack message admitted for the configured workspaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackEvent {
    /// Slack's stable Events API event id.
    pub delivery_id: String,
    /// `mention` for an app mention, `reply` for a threaded reply.
    pub kind: SlackEventKind,
    /// Workspace and channel identity, stable across reconnects.
    pub channel_id: String,
    /// Workspace, channel, and root timestamp identity.
    pub thread_id: String,
    /// Workspace and user identity.
    pub actor_id: String,
    /// Untrusted Slack message text.
    pub text: String,
}

/// The kind of admitted Slack event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackEventKind {
    Mention,
    Reply,
}

/// Result of consuming one Socket Mode frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlackReceiveOutcome {
    /// The frame was a hello, rejected event, duplicate, or otherwise skipped.
    Skipped,
    /// Slack requested a connection refresh, or the socket reached EOF.
    Reconnect,
    /// A new normalized event was admitted.
    Event(SlackEvent),
}

/// A Socket Mode frame source with envelope acknowledgement.
pub trait SlackSocket {
    /// Receive one text frame; `None` means the connection closed.
    fn receive<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<String>, SlackSocketError>>;
    /// Acknowledge an envelope by its Slack envelope id.
    fn acknowledge<'a>(
        &'a mut self,
        envelope_id: &'a str,
    ) -> BoxFuture<'a, Result<(), SlackSocketError>>;
}

/// A transport or acknowledgement failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackSocketError(pub String);

impl std::fmt::Display for SlackSocketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SlackSocketError {}

/// Slack's WebSocket connection opened through `apps.connections.open`.
pub struct SlackWebSocket {
    stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}

/// Resolve the app token and open a Socket Mode websocket. The Slack-provided
/// URL is restricted to secure Slack hosts before it is used.
pub async fn connect(config: &SlackSocketConfig) -> Result<SlackWebSocket, SlackSocketError> {
    connect_with(
        config,
        |raw| {
            Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    crate::secret::resolve(
                        &raw,
                        thegn_core::secretref::BareAs::Literal,
                        "inbox:slack_socket",
                    )
                })
                .await
                .ok()
                .flatten()
            })
        },
        |token| Box::pin(open_socket(token)),
    )
    .await
}

async fn connect_with<R, RFut, O, OFut>(
    config: &SlackSocketConfig,
    resolve_token: R,
    open_transport: O,
) -> Result<SlackWebSocket, SlackSocketError>
where
    R: FnOnce(String) -> RFut,
    RFut: Future<Output = Option<String>>,
    O: FnOnce(String) -> OFut,
    OFut: Future<Output = Result<SlackWebSocket, SlackSocketError>>,
{
    if !config.enabled || config.allowed_workspaces.is_empty() {
        return Err(SlackSocketError("Slack Socket Mode is disabled".into()));
    }
    let reference = thegn_core::secretref::SecretRef::parse(
        &config.app_token,
        thegn_core::secretref::BareAs::Literal,
    );
    if reference.is_literal() || !reference.is_configured() {
        return Err(SlackSocketError(
            "Slack app token must be a SecretRef".into(),
        ));
    }
    let token = resolve_token(config.app_token.clone())
        .await
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| SlackSocketError("Slack app token could not be resolved".into()))?;
    open_transport(token).await
}

async fn open_socket(token: String) -> Result<SlackWebSocket, SlackSocketError> {
    let client = crate::reqwest_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(OPEN_TIMEOUT)
        .build()
        .map_err(|_| SlackSocketError("Slack connection setup failed".into()))?;
    let response = client
        .post("https://slack.com/api/apps.connections.open")
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|_| SlackSocketError("Slack connection request failed".into()))?;
    if !response.status().is_success() {
        return Err(SlackSocketError(
            "Slack connection request was rejected".into(),
        ));
    }
    let body = read_open_body(response).await?;
    let opened: OpenResponse = serde_json::from_slice(&body)
        .map_err(|_| SlackSocketError("Slack returned an invalid connection response".into()))?;
    if !opened.ok {
        return Err(SlackSocketError(
            "Slack could not open a Socket Mode connection".into(),
        ));
    }
    let ws_url = opened
        .url
        .filter(|url| safe_slack_ws_url(url))
        .ok_or_else(|| SlackSocketError("Slack returned an unsafe websocket URL".into()))?;
    let (stream, _) = tokio::time::timeout(OPEN_TIMEOUT, tokio_tungstenite::connect_async(ws_url))
        .await
        .map_err(|_| SlackSocketError("Slack websocket connection timed out".into()))?
        .map_err(|_| SlackSocketError("Slack websocket connection failed".into()))?;
    Ok(SlackWebSocket { stream })
}

#[derive(Deserialize)]
struct OpenResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    url: Option<String>,
}

async fn read_open_body(mut response: reqwest::Response) -> Result<Vec<u8>, SlackSocketError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_OPEN_BODY as u64)
    {
        return Err(SlackSocketError(
            "Slack connection response is too large".into(),
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| SlackSocketError("Slack connection response could not be read".into()))?
    {
        if body.len() + chunk.len() > MAX_OPEN_BODY {
            return Err(SlackSocketError(
                "Slack connection response is too large".into(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn safe_slack_ws_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    url.scheme() == "wss"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url
            .host_str()
            .is_some_and(|host| host == "slack.com" || host.ends_with(".slack.com"))
}

impl SlackSocket for SlackWebSocket {
    fn receive<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<String>, SlackSocketError>> {
        Box::pin(async move {
            loop {
                match self.stream.next().await {
                    Some(Ok(Message::Text(text))) => return Ok(Some(text.to_string())),
                    Some(Ok(Message::Close(_))) | None => return Ok(None),
                    Some(Ok(_)) => continue,
                    Some(Err(_)) => {
                        return Err(SlackSocketError("Slack websocket receive failed".into()));
                    }
                }
            }
        })
    }

    fn acknowledge<'a>(
        &'a mut self,
        envelope_id: &'a str,
    ) -> BoxFuture<'a, Result<(), SlackSocketError>> {
        Box::pin(async move {
            let acknowledgement = serde_json::json!({ "envelope_id": envelope_id });
            self.stream
                .send(Message::Text(acknowledgement.to_string().into()))
                .await
                .map_err(|_| SlackSocketError("Slack envelope acknowledgement failed".into()))
        })
    }
}

/// Stateful frame adapter. Keep one value while reconnecting to preserve
/// duplicate suppression across Socket Mode connections.
pub struct SlackSocketAdapter {
    config: SlackSocketConfig,
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl SlackSocketAdapter {
    /// Construct an adapter. An off config or an empty workspace allowlist
    /// makes every incoming envelope inert.
    pub fn new(config: SlackSocketConfig) -> Self {
        Self {
            config,
            seen: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// Open a new Socket Mode connection for this adapter's configuration.
    pub async fn connect(&self) -> Result<SlackWebSocket, SlackSocketError> {
        connect(&self.config).await
    }

    /// Read and acknowledge one frame. Rejected and duplicate frames return
    /// [`SlackReceiveOutcome::Skipped`]. Slack refresh requests and EOF return
    /// [`SlackReceiveOutcome::Reconnect`]. Reuse this adapter after reconnecting
    /// to retain delivery history.
    pub async fn receive_event<S: SlackSocket>(
        &mut self,
        socket: &mut S,
    ) -> Result<SlackReceiveOutcome, SlackSocketError> {
        let Some(frame) = socket.receive().await? else {
            return Ok(SlackReceiveOutcome::Reconnect);
        };
        let envelope: serde_json::Value = match serde_json::from_str(&frame) {
            Ok(envelope) => envelope,
            Err(_) => return Ok(SlackReceiveOutcome::Skipped),
        };
        let envelope_id = envelope
            .get("envelope_id")
            .and_then(serde_json::Value::as_str);
        if let Some(envelope_id) = envelope_id {
            socket.acknowledge(envelope_id).await?;
        }
        if !self.config.enabled {
            return Ok(SlackReceiveOutcome::Skipped);
        }
        if envelope_id.is_none() {
            return Ok(SlackReceiveOutcome::Skipped);
        }
        if envelope.get("type").and_then(serde_json::Value::as_str) == Some("disconnect") {
            return Ok(SlackReceiveOutcome::Reconnect);
        }
        let Some(raw_payload) = envelope.get("payload") else {
            return Ok(SlackReceiveOutcome::Skipped);
        };
        let Ok(payload) = serde_json::from_value::<Payload>(raw_payload.clone()) else {
            return Ok(SlackReceiveOutcome::Skipped);
        };
        let Some(event) = normalize(payload, &self.config) else {
            return Ok(SlackReceiveOutcome::Skipped);
        };
        if !self.remember(event.delivery_id.clone()) {
            return Ok(SlackReceiveOutcome::Skipped);
        }
        Ok(SlackReceiveOutcome::Event(event))
    }

    fn remember(&mut self, delivery_id: String) -> bool {
        if self.seen.contains(&delivery_id) {
            return false;
        }
        self.seen.insert(delivery_id.clone());
        self.order.push_back(delivery_id);
        if self.order.len() > MAX_DELIVERIES
            && let Some(expired) = self.order.pop_front()
        {
            self.seen.remove(&expired);
        }
        true
    }
}

#[derive(Deserialize)]
struct Payload {
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    team_id: Option<String>,
    #[serde(default)]
    is_ext_shared_channel: bool,
    #[serde(default)]
    event: Option<SlackMessage>,
}

#[derive(Deserialize)]
struct SlackMessage {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    subtype: Option<String>,
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    user_team: Option<String>,
    #[serde(default)]
    team: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    ts: Option<String>,
    #[serde(default)]
    thread_ts: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

fn normalize(payload: Payload, config: &SlackSocketConfig) -> Option<SlackEvent> {
    let event = payload.event?;
    let workspace = payload.team_id?;
    if !config
        .allowed_workspaces
        .iter()
        .any(|allowed| allowed == &workspace)
    {
        return None;
    }
    let channel = event.channel?;
    let user = event.user?;
    let timestamp = event.ts?;
    let text = event.text?;
    let actor_workspace = match event.user_team.as_deref().or(event.team.as_deref()) {
        Some(team) if team.starts_with('T') => team,
        Some(_) => return None,
        None if payload.is_ext_shared_channel => return None,
        None => workspace.as_str(),
    };
    if !config
        .allowed_workspaces
        .iter()
        .any(|allowed| allowed == actor_workspace)
    {
        return None;
    }
    if event.bot_id.is_some()
        || event
            .subtype
            .as_deref()
            .is_some_and(|subtype| subtype.starts_with("bot_"))
        || config.bot_user_id == user
    {
        return None;
    }
    let thread_root = event.thread_ts.as_deref().unwrap_or(&timestamp);
    let kind = if event.kind == "app_mention" {
        SlackEventKind::Mention
    } else if event.kind == "message"
        && event.thread_ts.is_some()
        && thread_root != timestamp.as_str()
    {
        SlackEventKind::Reply
    } else {
        return None;
    };
    let delivery_id = payload.event_id.filter(|id| !id.trim().is_empty())?;
    Some(SlackEvent {
        delivery_id,
        kind,
        channel_id: format!("slack:{workspace}:{channel}"),
        thread_id: format!("slack:{workspace}:{channel}:{thread_root}"),
        actor_id: format!("slack:{actor_workspace}:{user}"),
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeSocket {
        frames: VecDeque<String>,
        acknowledgements: Vec<String>,
    }

    impl FakeSocket {
        fn new(frames: &[&str]) -> Self {
            Self {
                frames: frames.iter().map(|frame| (*frame).to_owned()).collect(),
                acknowledgements: Vec::new(),
            }
        }
    }

    impl SlackSocket for FakeSocket {
        fn receive<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<String>, SlackSocketError>> {
            Box::pin(async move { Ok(self.frames.pop_front()) })
        }

        fn acknowledge<'a>(
            &'a mut self,
            envelope_id: &'a str,
        ) -> BoxFuture<'a, Result<(), SlackSocketError>> {
            Box::pin(async move {
                self.acknowledgements.push(envelope_id.to_owned());
                Ok(())
            })
        }
    }

    fn config(enabled: bool) -> SlackSocketConfig {
        SlackSocketConfig {
            enabled,
            app_token: "env:SLACK_APP_TOKEN".into(),
            bot_user_id: "UBOT".into(),
            allowed_workspaces: vec!["T1".into()],
        }
    }

    const MENTION: &str = r#"{
        "envelope_id":"env-1",
        "payload":{
            "event_id":"Ev1","team_id":"T1",
            "event":{"type":"app_mention","user":"U1","channel":"C1",
                "ts":"100.1","text":"<@UBOT> do work"}
        }
    }"#;
    const REPLY: &str = r#"{
        "envelope_id":"env-2",
        "payload":{
            "event_id":"Ev2","team_id":"T1",
            "event":{"type":"message","user":"U2","channel":"C1",
                "ts":"100.2","thread_ts":"100.1","text":"more context"}
        }
    }"#;

    const HELLO: &str = r#"{"type":"hello"}"#;
    const SKIPPED: &str = r#"{"envelope_id":"env-skip","type":"events_api","payload":{}}"#;
    const REFRESH: &str =
        r#"{"envelope_id":"env-refresh","type":"disconnect","reason":"refresh_requested"}"#;

    #[tokio::test]
    async fn disabled_config_acknowledges_without_emitting_or_resolving_token() {
        let mut adapter = SlackSocketAdapter::new(config(false));
        let mut socket = FakeSocket::new(&[MENTION]);
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(socket.acknowledgements, ["env-1"]);
    }

    #[tokio::test]
    async fn normalizes_mentions_and_thread_replies_with_stable_identities() {
        let mut adapter = SlackSocketAdapter::new(config(true));
        let mut socket = FakeSocket::new(&[MENTION, REPLY]);
        let SlackReceiveOutcome::Event(mention) = adapter.receive_event(&mut socket).await.unwrap()
        else {
            panic!("mention should be admitted");
        };
        let SlackReceiveOutcome::Event(reply) = adapter.receive_event(&mut socket).await.unwrap()
        else {
            panic!("reply should be admitted");
        };
        assert_eq!(mention.kind, SlackEventKind::Mention);
        assert_eq!(mention.delivery_id, "Ev1");
        assert_eq!(mention.channel_id, "slack:T1:C1");
        assert_eq!(mention.thread_id, "slack:T1:C1:100.1");
        assert_eq!(mention.actor_id, "slack:T1:U1");
        assert_eq!(reply.kind, SlackEventKind::Reply);
        assert_eq!(reply.thread_id, mention.thread_id);
        assert_eq!(reply.actor_id, "slack:T1:U2");
    }

    #[tokio::test]
    async fn rejects_other_workspaces_and_bot_echoes_but_acknowledges() {
        let other = MENTION.replace("\"T1\"", "\"T2\"");
        let echo = MENTION.replace("\"U1\"", "\"UBOT\"");
        let mut adapter = SlackSocketAdapter::new(config(true));
        let mut socket = FakeSocket::new(&[&other, &echo]);
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(socket.acknowledgements, ["env-1", "env-1"]);
    }

    #[tokio::test]
    async fn duplicate_delivery_is_suppressed_across_reconnects() {
        let mut adapter = SlackSocketAdapter::new(config(true));
        let mut first = FakeSocket::new(&[MENTION]);
        assert!(matches!(
            adapter.receive_event(&mut first).await.unwrap(),
            SlackReceiveOutcome::Event(_)
        ));
        let mut reconnected = FakeSocket::new(&[MENTION]);
        assert_eq!(
            adapter.receive_event(&mut reconnected).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(reconnected.acknowledgements, ["env-1"]);
    }

    #[tokio::test]
    async fn skips_hello_and_envelopes_and_reconnects_on_refresh_or_eof() {
        let mut adapter = SlackSocketAdapter::new(config(true));
        let mut socket = FakeSocket::new(&[HELLO, SKIPPED, REFRESH]);
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Reconnect
        );
        assert_eq!(socket.acknowledgements, ["env-skip", "env-refresh"]);

        let mut closed = FakeSocket::new(&[]);
        assert_eq!(
            adapter.receive_event(&mut closed).await.unwrap(),
            SlackReceiveOutcome::Reconnect
        );
    }

    #[tokio::test]
    async fn refresh_redelivery_with_new_envelope_id_is_acknowledged_and_suppressed() {
        let redelivery = MENTION
            .replace("env-1", "env-2")
            .replace("Ev1", "Ev-redelivered");
        let original = MENTION.replace("Ev1", "Ev-redelivered");
        let mut adapter = SlackSocketAdapter::new(config(true));
        let mut first = FakeSocket::new(&[&original, REFRESH]);
        assert!(matches!(
            adapter.receive_event(&mut first).await.unwrap(),
            SlackReceiveOutcome::Event(_)
        ));
        assert_eq!(
            adapter.receive_event(&mut first).await.unwrap(),
            SlackReceiveOutcome::Reconnect
        );
        let mut replacement = FakeSocket::new(&[&redelivery]);
        assert_eq!(
            adapter.receive_event(&mut replacement).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(first.acknowledgements, ["env-1", "env-refresh"]);
        assert_eq!(replacement.acknowledgements, ["env-2"]);
    }

    #[tokio::test]
    async fn shared_channel_external_author_is_acknowledged_without_emission() {
        let shared = MENTION
            .replace(
                "\"event_id\":\"Ev1\",\"team_id\":\"T1\",",
                "\"event_id\":\"Ev1\",\"team_id\":\"T1\",\"is_ext_shared_channel\":true,",
            )
            .replace("\"user\":\"U1\",", "\"user\":\"U1\",\"user_team\":\"T2\",");
        let mut adapter = SlackSocketAdapter::new(config(true));
        let mut socket = FakeSocket::new(&[&shared]);
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(socket.acknowledgements, ["env-1"]);
    }

    #[tokio::test]
    async fn missing_or_empty_event_id_is_acknowledged_and_skipped() {
        let missing = MENTION.replace("\"event_id\":\"Ev1\",", "");
        let empty = MENTION.replace("\"event_id\":\"Ev1\"", "\"event_id\":\" \"");
        let mut adapter = SlackSocketAdapter::new(config(true));
        let mut socket = FakeSocket::new(&[&missing, &empty]);
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(
            adapter.receive_event(&mut socket).await.unwrap(),
            SlackReceiveOutcome::Skipped
        );
        assert_eq!(socket.acknowledgements, ["env-1", "env-1"]);
    }

    #[tokio::test]
    async fn disabled_or_unscoped_connection_skips_resolver_and_transport() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        for cfg in [
            config(false),
            SlackSocketConfig {
                allowed_workspaces: Vec::new(),
                ..config(true)
            },
        ] {
            let resolver_calls = Arc::new(AtomicUsize::new(0));
            let transport_calls = Arc::new(AtomicUsize::new(0));
            let resolver_count = Arc::clone(&resolver_calls);
            let transport_count = Arc::clone(&transport_calls);
            let result = connect_with(
                &cfg,
                move |_| {
                    resolver_count.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(None)
                },
                move |_| {
                    transport_count.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Err(SlackSocketError("unexpected transport".into())))
                },
            )
            .await;
            assert!(result.is_err());
            assert_eq!(resolver_calls.load(Ordering::SeqCst), 0);
            assert_eq!(transport_calls.load(Ordering::SeqCst), 0);
        }
    }
}
