//! `thegn events tail` — a thin client for the daemon's live event feed.
//!
//! The daemon owns filtering, authorization, bounded delivery, and lag
//! signaling. This command only validates the shared filter and formats the
//! frames returned by the typed control client; it never polls or enables
//! session input.

use anyhow::{Result, anyhow};
use clap::Subcommand;
use thegn_core::config::Config;
use thegn_core::control_wire::{EventFrame, FeedFilter};
use thegn_core::outln;
use thegn_svc::control::client::{AttachStream, ControlClient, StreamEnd, frame_json};

#[derive(Subcommand, Clone)]
pub enum Action {
    /// Stream the daemon's live event feed until it disconnects.
    Tail {
        /// Comma-separated event kinds to receive. The greeting is always
        /// delivered first; valid kinds are shown in the control schema. The
        /// opt-in Lead kinds `notification`, `dispatch` and `automation_run`
        /// are delivered only when named here.
        #[arg(long)]
        kinds: Option<String>,
        /// Only session-keyed events for this session.
        #[arg(long)]
        session: Option<String>,
        /// Emit a visible frame when the bounded feed skips events.
        #[arg(long)]
        signal_lag: bool,
        /// Emit one canonical JSON frame per line (NDJSON).
        #[arg(long)]
        json: bool,
    },
    /// Stream a session's semantic model and ordered layout deltas.
    Layout {
        /// Session whose semantic layout should be followed.
        session: String,
        /// Emit one canonical JSON frame per line (NDJSON).
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_async(cfg, action))
}

async fn run_async(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Tail {
            kinds,
            session,
            signal_lag,
            json,
        } => {
            let filter = FeedFilter::parse(kinds.as_deref(), session.as_deref(), signal_lag)
                .map_err(|e| anyhow!("invalid event filter: {e}"))?;
            let client = connect_client(cfg, json).await?;
            let stream = client.subscribe_events_opts(&filter).await?;
            drain(stream, json).await
        }
        Action::Layout { session, json } => {
            let client = connect_client(cfg, json).await?;
            let stream = client.subscribe_layout(&session).await?;
            drain(stream, json).await
        }
    }
}

async fn connect_client(cfg: &Config, json: bool) -> Result<ControlClient> {
    match crate::cmd::session::connect(cfg).await {
        Ok(client) => Ok(client),
        Err(error) => {
            if json {
                outln!("{}", serde_json::json!({ "error": "no_daemon" }));
            }
            Err(error)
        }
    }
}

pub(crate) async fn drain(mut stream: AttachStream, json: bool) -> Result<()> {
    while let Some(frame) = stream.frames.recv().await {
        outln!("{}", format_frame(&frame, json)?);
    }
    let end = stream.end.await.unwrap_or_else(|_| {
        StreamEnd::TransportLost("stream ended without a terminal outcome".into())
    });
    match end {
        StreamEnd::CleanClose => Ok(()),
        StreamEnd::Protocol(message) => Err(anyhow!("event stream protocol error: {message}")),
        StreamEnd::IdentityMismatch { expected, got } => Err(anyhow!(
            "event stream identity mismatch: expected {expected}, got {got}"
        )),
        StreamEnd::SequenceGap { expected, got } => Err(anyhow!(
            "event stream sequence gap: expected {expected}, got {got}"
        )),
        StreamEnd::RevisionGap { expected, got } => Err(anyhow!(
            "layout stream revision gap: expected base {expected}, got {got}; fetch a fresh snapshot"
        )),
        StreamEnd::TransportLost(message) => Err(anyhow!("event stream transport lost: {message}")),
        StreamEnd::LivenessTimeout => Err(anyhow!("event stream liveness timeout")),
        StreamEnd::ConsumerGone => Err(anyhow!("event stream consumer disappeared")),
    }
}

/// Format every feed frame through the shared client JSON projection. JSON
/// mode is deliberately one compact document per frame so it can be piped to
/// `jq` while the human mode remains useful at a terminal.
pub(crate) fn format_frame(frame: &EventFrame, json: bool) -> Result<String> {
    if json {
        let json = serde_json::to_string(&frame_json(frame))?;
        return Ok(thegn_core::pipeline_report::json_terminal_safe(&json).into_owned());
    }
    Ok(match frame {
        EventFrame::Hello(hello) => format!(
            "hello proto={} server={} scopes={}",
            hello.proto,
            clean(&hello.server),
            hello
                .scopes
                .iter()
                .map(|scope| scope.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
        EventFrame::SessionModel(model) => format!(
            "session_model session={} revision={}",
            clean(&model.session_id),
            model.revision
        ),
        EventFrame::LayoutDelta(delta) => format!(
            "layout_delta session={} revision={} operations={}",
            clean(&delta.session_id),
            delta.revision,
            delta.operations.len()
        ),
        EventFrame::FocusChanged(focus) => format!(
            "focus_changed session={} pane={}",
            clean(&focus.session_id),
            focus
                .pane
                .map_or_else(|| "-".into(), |pane| pane.to_string())
        ),
        EventFrame::PaneSnapshot {
            session,
            seq,
            cols,
            rows,
            bytes,
        } => format!(
            "snapshot session={} seq={seq} size={cols}x{rows} bytes={}",
            clean(session),
            bytes.len()
        ),
        EventFrame::PaneDelta {
            session,
            seq,
            bytes,
        } => format!(
            "delta session={} seq={seq} bytes={}",
            clean(session),
            bytes.len()
        ),
        EventFrame::Activity { json } => format!("activity {}", clean(json)),
        EventFrame::Lease {
            session,
            kind,
            expires_at,
        } => format!(
            "lease session={} event={} expires_at={}",
            clean(session),
            lease_kind_name(*kind),
            expires_at.map_or_else(|| "-".into(), |at| at.to_string())
        ),
        EventFrame::Pairing {
            pairing_id,
            label,
            scope,
            state,
        } => format!(
            "pairing id={} label={} scope={} state={}",
            clean(pairing_id),
            clean(label),
            clean(scope),
            pairing_state_name(*state)
        ),
        EventFrame::Sessions => "sessions changed".into(),
        EventFrame::SessionExit { session, code } => format!(
            "exit session={} code={}",
            clean(session),
            code.map_or_else(|| "?".into(), |code| code.to_string())
        ),
        EventFrame::Lagged { missed } => format!("[lagged: missed {missed} frame(s)]"),
        EventFrame::Notice { kind, json } => format!("{} {}", kind.as_str(), clean(json)),
        EventFrame::InputAck { seq } => format!("input_ack seq={seq}"),
        EventFrame::ViewSnapshot {
            topic,
            epoch,
            incarnation,
            rev,
            schema,
            stale,
            stale_since_ms,
            body,
        } => format!(
            "view_snapshot topic={} epoch={epoch} incarnation={incarnation} rev={rev} \
             schema={schema}{}{} bytes={}",
            clean(topic),
            if *stale { " stale" } else { "" },
            stale_since_ms.map_or_else(String::new, |at| format!(" stale_since_ms={at}")),
            body.len()
        ),
        EventFrame::ViewDelta {
            topic,
            epoch,
            incarnation,
            base_rev,
            rev,
            body,
        } => format!(
            "view_delta topic={} epoch={epoch} incarnation={incarnation} \
             base_rev={base_rev} rev={rev} bytes={}",
            clean(topic),
            body.len()
        ),
        EventFrame::ViewGone {
            topic,
            epoch,
            incarnation,
        } => format!(
            "view_gone topic={} epoch={epoch} incarnation={incarnation}",
            clean(topic)
        ),
        EventFrame::Unknown { tag, len } => format!("unknown tag={tag} bytes={len}"),
    })
}

/// A frame string for the terminal: controls and formatting characters are
/// neutralized and the result is bounded.
/// Pairing labels are chosen by the device that redeemed a pairing code, so
/// they must not reach the terminal as escape sequences.
fn clean(value: &str) -> String {
    super::fleet::sanitize_text(value, 256)
}

fn lease_kind_name(kind: thegn_core::control_wire::LeaseEventKind) -> &'static str {
    match kind {
        thegn_core::control_wire::LeaseEventKind::Opened => "opened",
        thegn_core::control_wire::LeaseEventKind::Refreshed => "refreshed",
        thegn_core::control_wire::LeaseEventKind::Released => "released",
        thegn_core::control_wire::LeaseEventKind::Reaped => "reaped",
        thegn_core::control_wire::LeaseEventKind::Unknown => "unknown",
    }
}

fn pairing_state_name(state: thegn_core::control_wire::PairingState) -> &'static str {
    match state {
        thegn_core::control_wire::PairingState::Requested => "requested",
        thegn_core::control_wire::PairingState::Approved => "approved",
        thegn_core::control_wire::PairingState::Revoked => "revoked",
        thegn_core::control_wire::PairingState::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use thegn_core::control::Scope;
    use thegn_core::control_wire::{Hello, LeaseEventKind, PairingState};

    #[tokio::test]
    async fn drain_uses_typed_terminal_outcome() {
        let (frames, frame_rx) = tokio::sync::mpsc::channel(1);
        let (control, _control_rx) = tokio::sync::mpsc::channel(1);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        drop(frames);
        end_tx
            .send(StreamEnd::Protocol("bad frame".into()))
            .unwrap();
        let error = drain(
            AttachStream {
                frames: frame_rx,
                control,
                end: end_rx,
            },
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("protocol error"));

        let (frames, frame_rx) = tokio::sync::mpsc::channel(1);
        let (control, _control_rx) = tokio::sync::mpsc::channel(1);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        drop(frames);
        end_tx.send(StreamEnd::CleanClose).unwrap();
        drain(
            AttachStream {
                frames: frame_rx,
                control,
                end: end_rx,
            },
            false,
        )
        .await
        .unwrap();
    }

    #[test]
    fn human_formatter_keeps_greeting_and_lag_visible() {
        let hello = EventFrame::Hello(Hello {
            proto: 1,
            proto_min: 0,
            proto_max: 0,
            server: "daemon".into(),
            features: Vec::new(),
            scopes: vec![Scope::Read],
            limits: Box::default(),
        });
        assert_eq!(
            format_frame(&hello, false).unwrap(),
            "hello proto=1 server=daemon scopes=read"
        );
        assert_eq!(
            format_frame(&EventFrame::Lagged { missed: 7 }, false).unwrap(),
            "[lagged: missed 7 frame(s)]"
        );
        assert_eq!(
            format_frame(
                &EventFrame::Notice {
                    kind: thegn_core::control_wire::NoticeKind::Notification,
                    json: "{\"id\":3}".into(),
                },
                false
            )
            .unwrap(),
            "notification {\"id\":3}"
        );
    }

    #[test]
    fn human_formatter_strips_terminal_controls_from_frame_strings() {
        let frame = EventFrame::Pairing {
            pairing_id: "p1".into(),
            label: "phone\u{1b}]52;c;aGk=\u{7}\u{202e}\r\nforged".into(),
            scope: "read".into(),
            state: PairingState::Requested,
        };
        let line = format_frame(&frame, false).unwrap();
        assert_eq!(
            line,
            "pairing id=p1 label=phone\u{fffd}]52;c;aGk=\u{fffd}\u{fffd}\u{fffd}\u{fffd}forged scope=read state=requested"
        );
        let exit = EventFrame::SessionExit {
            session: "s\u{1b}[2J".into(),
            code: Some(1),
        };
        assert_eq!(
            format_frame(&exit, false).unwrap(),
            "exit session=s\u{fffd}[2J code=1"
        );
    }

    #[test]
    fn json_formatter_uses_the_canonical_frame_shape() {
        let frame = EventFrame::Pairing {
            pairing_id: "p1".into(),
            label: "laptop".into(),
            scope: "read".into(),
            state: PairingState::Approved,
        };
        let value: serde_json::Value =
            serde_json::from_str(&format_frame(&frame, true).unwrap()).unwrap();
        assert_eq!(value["kind"], "pairing");
        assert_eq!(value["state"], "approved");
    }

    #[test]
    fn human_formatter_sanitizes_opaque_activity_and_notice_payloads() {
        let activity = EventFrame::Activity {
            json: "{\"x\":\"a\u{1b}[2J\u{202e}b\"}".into(),
        };
        let notice = EventFrame::Notice {
            kind: thegn_core::control_wire::NoticeKind::Dispatch,
            json: "{\"x\":\"a\u{7}\u{202e}b\"}".into(),
        };

        assert_eq!(
            format_frame(&activity, false).unwrap(),
            "activity {\"x\":\"a\u{fffd}[2J\u{fffd}b\"}"
        );
        assert_eq!(
            format_frame(&notice, false).unwrap(),
            "dispatch {\"x\":\"a\u{fffd}\u{fffd}b\"}"
        );
    }

    #[test]
    fn pairing_ndjson_escapes_bidi_and_round_trips_the_label() {
        let frame = EventFrame::Pairing {
            pairing_id: "p1".into(),
            label: "left\u{202e}right".into(),
            scope: "read".into(),
            state: PairingState::Requested,
        };
        let json = format_frame(&frame, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert!(!json.contains('\u{202e}'));
        assert_eq!(parsed["label"], "left\u{202e}right");
    }

    #[test]
    fn all_human_frame_variants_are_renderable() {
        let frames = [
            EventFrame::Hello(Hello {
                proto: 1,
                proto_min: 0,
                proto_max: 0,
                server: "daemon".into(),
                features: Vec::new(),
                scopes: vec![Scope::Read],
                limits: Box::default(),
            }),
            EventFrame::PaneSnapshot {
                session: "s".into(),
                seq: 1,
                cols: 80,
                rows: 24,
                bytes: vec![1],
            },
            EventFrame::PaneDelta {
                session: "s".into(),
                seq: 2,
                bytes: vec![2],
            },
            EventFrame::Activity { json: "{}".into() },
            EventFrame::Lease {
                session: "s".into(),
                kind: LeaseEventKind::Opened,
                expires_at: None,
            },
            EventFrame::Pairing {
                pairing_id: "p".into(),
                label: "l".into(),
                scope: "read".into(),
                state: PairingState::Requested,
            },
            EventFrame::Sessions,
            EventFrame::SessionExit {
                session: "s".into(),
                code: Some(0),
            },
            EventFrame::Lagged { missed: 1 },
            EventFrame::Notice {
                kind: thegn_core::control_wire::NoticeKind::Dispatch,
                json: "{}".into(),
            },
        ];
        for frame in frames {
            assert!(!format_frame(&frame, false).unwrap().is_empty());
        }
    }

    #[test]
    fn parser_uses_the_shared_filter_vocabulary() {
        let filter = FeedFilter::parse(Some("activity,exit"), Some("s1"), true).unwrap();
        assert_eq!(filter.kinds, Some(vec!["activity".into(), "exit".into()]));
        assert_eq!(filter.session.as_deref(), Some("s1"));
        assert!(filter.signal_lag);
        for kind in thegn_core::control_wire::OBSERVER_KINDS {
            assert!(FeedFilter::parse(Some(kind), None, false).is_ok(), "{kind}");
        }
    }

    #[test]
    fn cli_observer_rejects_attach_only_kinds_before_connecting() {
        for kind in ["snapshot", "delta"] {
            let error = run(
                &Config::default(),
                Action::Tail {
                    kinds: Some(kind.into()),
                    session: None,
                    signal_lag: false,
                    json: false,
                },
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("invalid event filter"));
            assert!(error.contains("supported observer kinds:"));
        }
    }

    #[test]
    fn top_level_parser_exposes_events_tail_flags() {
        let cli = crate::Cli::try_parse_from([
            "thegn",
            "events",
            "tail",
            "--kinds",
            "activity,exit",
            "--session",
            "s1",
            "--signal-lag",
            "--json",
        ])
        .unwrap();
        let Some(crate::Command::Events {
            action:
                Action::Tail {
                    kinds,
                    session,
                    signal_lag,
                    json,
                },
        }) = cli.command
        else {
            panic!("events tail did not parse as the events command");
        };
        assert_eq!(kinds.as_deref(), Some("activity,exit"));
        assert_eq!(session.as_deref(), Some("s1"));
        assert!(signal_lag && json);
    }

    #[test]
    fn top_level_parser_exposes_events_layout_session() {
        let cli =
            crate::Cli::try_parse_from(["thegn", "events", "layout", "s1", "--json"]).unwrap();
        let Some(crate::Command::Events {
            action: Action::Layout { session, json },
        }) = cli.command
        else {
            panic!("events layout did not parse as the layout command");
        };
        assert_eq!(session, "s1");
        assert!(json);
    }

    #[test]
    fn missing_daemon_returns_the_shared_recoverable_error() {
        let _state = crate::testenv::IsolatedState::with_runtime_dir();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(crate::cmd::session::connect(&Config::default()));
        let error = match result {
            Ok(_) => panic!("fresh state must not discover a daemon"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("no thegn pane daemon is running")
        );
    }
}
