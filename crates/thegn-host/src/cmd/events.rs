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
use thegn_svc::control::client::{AttachStream, StreamEnd, frame_json};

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
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_async(cfg, action))
}

async fn run_async(cfg: &Config, action: Action) -> Result<()> {
    let Action::Tail {
        kinds,
        session,
        signal_lag,
        json,
    } = action;
    let filter = FeedFilter::parse(kinds.as_deref(), session.as_deref(), signal_lag)
        .map_err(|e| anyhow!("invalid event filter: {e}"))?;

    let client = match crate::cmd::session::connect(cfg).await {
        Ok(client) => client,
        Err(error) => {
            if json {
                outln!("{}", serde_json::json!({ "error": "no_daemon" }));
            }
            return Err(error);
        }
    };
    let stream = client.subscribe_events_opts(&filter).await?;
    drain(stream, json).await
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
        return Ok(serde_json::to_string(&frame_json(frame))?);
    }
    Ok(match frame {
        EventFrame::Hello(hello) => format!(
            "hello proto={} server={} scopes={}",
            hello.proto,
            hello.server,
            hello
                .scopes
                .iter()
                .map(|scope| scope.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
        EventFrame::PaneSnapshot {
            session,
            seq,
            cols,
            rows,
            bytes,
        } => format!(
            "snapshot session={session} seq={seq} size={cols}x{rows} bytes={}",
            bytes.len()
        ),
        EventFrame::PaneDelta {
            session,
            seq,
            bytes,
        } => format!("delta session={session} seq={seq} bytes={}", bytes.len()),
        EventFrame::Activity { json } => format!("activity {json}"),
        EventFrame::Lease {
            session,
            kind,
            expires_at,
        } => format!(
            "lease session={session} event={} expires_at={}",
            lease_kind_name(*kind),
            expires_at.map_or_else(|| "-".into(), |at| at.to_string())
        ),
        EventFrame::Pairing {
            pairing_id,
            label,
            scope,
            state,
        } => format!(
            "pairing id={pairing_id} label={label} scope={scope} state={}",
            pairing_state_name(*state)
        ),
        EventFrame::Sessions => "sessions changed".into(),
        EventFrame::SessionExit { session, code } => format!(
            "exit session={session} code={}",
            code.map_or_else(|| "?".into(), |code| code.to_string())
        ),
        EventFrame::Lagged { missed } => format!("[lagged: missed {missed} frame(s)]"),
        EventFrame::Notice { kind, json } => format!("{} {json}", kind.as_str()),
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
            "view_snapshot topic={topic} epoch={epoch} incarnation={incarnation} rev={rev} \
             schema={schema}{}{} bytes={}",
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
            "view_delta topic={topic} epoch={epoch} incarnation={incarnation} \
             base_rev={base_rev} rev={rev} bytes={}",
            body.len()
        ),
        EventFrame::ViewGone {
            topic,
            epoch,
            incarnation,
        } => format!("view_gone topic={topic} epoch={epoch} incarnation={incarnation}"),
        EventFrame::Unknown { tag, len } => format!("unknown tag={tag} bytes={len}"),
    })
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
    fn all_human_frame_variants_are_renderable() {
        let frames = [
            EventFrame::Hello(Hello {
                proto: 1,
                proto_min: 0,
                proto_max: 0,
                server: "daemon".into(),
                features: Vec::new(),
                scopes: vec![Scope::Read],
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
