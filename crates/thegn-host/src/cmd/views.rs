//! `thegn views tail` — a thin client for the daemon's view stream.
//!
//! The reference consumer of `views.subscribe`: it opens the stream, subscribes
//! to the requested topics and prints every snapshot, delta and gone frame. The
//! service decides what is built and when; this command never polls and never
//! reads the database or runs git itself.
//!
//! It reaches the service only through [`ControlHandle`](crate::control_handle),
//! as a command-line caller: the service that is already running (the one a pane
//! names in `THEGN_CONTROL_SOCKET`, else the daemon), or an error that names the
//! fix. It never hosts a private service, which would be empty, and never
//! starts a daemon for a read.

use anyhow::{Result, anyhow};
use clap::Subcommand;
use thegn_core::config::Config;
use thegn_core::outln;
use thegn_core::view::{FEATURE_VIEWS_V1, TopicId};

use crate::control_handle::{ControlStream, Next, Skew, StreamEnded, open_for_cli};

#[derive(Subcommand, Clone)]
pub enum Action {
    /// Stream view topics until the daemon disconnects.
    Tail {
        /// A topic to follow; repeat for several. `sessions`, `worktrees`,
        /// `status`, or `panel:<worktree path>`. Defaults to sessions,
        /// worktrees and status.
        #[arg(long = "topic")]
        topics: Vec<String>,
        /// Emit one canonical JSON frame per line (NDJSON), bodies included.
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

/// The topics named on the command line, or the default set.
fn topics(raw: &[String]) -> Result<Vec<TopicId>> {
    if raw.is_empty() {
        return Ok(vec![TopicId::Sessions, TopicId::Worktrees, TopicId::Status]);
    }
    raw.iter()
        .map(|arg| {
            let topic = parse_topic_arg(arg);
            if topic.is_known() {
                Ok(topic)
            } else {
                Err(anyhow!(
                    "unknown view topic {arg:?}; use sessions, worktrees, sidebar, status, weather, metrics, usage, notifications, lead, panel:<worktree path> or panel:<worktree id>:<section>"
                ))
            }
        })
        .collect()
}

/// `panel:/abs/path` names the worktree directly; anything else is a wire
/// topic (so `panel:%2Fabs%2Fpath` works too).
fn parse_topic_arg(arg: &str) -> TopicId {
    match arg.strip_prefix("panel:") {
        Some(path) if path.starts_with('/') => TopicId::Panel(path.to_owned()),
        _ => TopicId::parse(arg),
    }
}

async fn run_async(cfg: &Config, action: Action) -> Result<()> {
    let Action::Tail { topics: raw, json } = action;
    let topics = topics(&raw)?;
    let handle = match open_for_cli(cfg).await {
        Ok(handle) => handle,
        Err(error) => {
            if json {
                outln!("{}", serde_json::json!({ "error": "no_daemon" }));
            }
            return Err(error.into());
        }
    };
    // A daemon from before the view stream answers the upgrade with a bare 404.
    // Say what is wrong and what to do instead.
    if let Ok(Skew::RestartDaemon { .. }) = handle.skew(&[FEATURE_VIEWS_V1]).await {
        return Err(anyhow!(
            "the running daemon predates the view stream; restart it with `thegn daemon stop` \
             (sessions are kept) and run this again"
        ));
    }
    let stream = handle.views(&topics).await?;
    drain(stream, json).await
}

/// Print every frame until the stream ends, then report how it ended.
async fn drain(mut stream: ControlStream, json: bool) -> Result<()> {
    loop {
        match stream.next().await {
            Next::Frame(frame) => outln!("{}", crate::cmd::events::format_frame(&frame, json)?),
            // `next` waits for a frame or the end; it never reports empty.
            Next::Empty => {}
            Next::Ended(ended) => return end_result(ended),
        }
    }
}

fn end_result(ended: StreamEnded) -> Result<()> {
    match ended {
        StreamEnded::Clean => Ok(()),
        StreamEnded::TransportLost(why) => Err(anyhow!("view stream transport lost: {why}")),
        StreamEnded::SequenceGap { expected, got } => Err(anyhow!(
            "view stream sequence gap: expected {expected}, got {got}"
        )),
        StreamEnded::Protocol(why) => Err(anyhow!("view stream protocol error: {why}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn no_topics_means_the_default_set() {
        assert_eq!(
            topics(&[]).unwrap(),
            vec![TopicId::Sessions, TopicId::Worktrees, TopicId::Status]
        );
    }

    #[test]
    fn topic_arguments_accept_paths_and_wire_forms() {
        let got = topics(&[
            "panel:/home/u/w".into(),
            "panel:%2Fhome%2Fu%2Fw".into(),
            "status".into(),
        ])
        .unwrap();
        assert_eq!(got[0], TopicId::Panel("/home/u/w".into()));
        assert_eq!(got[0], got[1]);
        assert_eq!(got[2], TopicId::Status);
    }

    #[test]
    fn the_weather_topic_is_followable_by_name() {
        assert_eq!(topics(&["weather".into()]).unwrap(), vec![TopicId::Weather]);
    }

    #[test]
    fn unknown_topics_are_refused_before_connecting() {
        let error = topics(&["pins".into()]).unwrap_err().to_string();
        assert!(error.contains("unknown view topic"), "{error}");
        assert!(
            run(
                &Config::default(),
                Action::Tail {
                    topics: vec!["nope".into()],
                    json: false
                }
            )
            .is_err()
        );
    }

    #[test]
    fn views_tail_end_results_name_how_the_stream_ended() {
        assert!(end_result(StreamEnded::Clean).is_ok());
        for (ended, needle) in [
            (
                StreamEnded::TransportLost("reset".into()),
                "transport lost: reset",
            ),
            (
                StreamEnded::SequenceGap {
                    expected: 3,
                    got: 5,
                },
                "expected 3, got 5",
            ),
            (StreamEnded::Protocol("bad".into()), "protocol error: bad"),
        ] {
            let message = end_result(ended).unwrap_err().to_string();
            assert!(message.contains(needle), "{message}");
        }
    }

    /// The H7 case: with no service running, `views tail` fails naming the fix
    /// instead of hosting its own empty one, whatever `[daemon] enabled` says.
    #[test]
    fn views_tail_without_a_service_names_the_fix() {
        // An empty `THEGN_CONTROL_SOCKET` means "none", so a developer running
        // this inside a thegn pane does not reach their own live service.
        let _state = crate::testenv::IsolatedState::with_env(&[("THEGN_CONTROL_SOCKET", "")]);
        for enabled in [false, true] {
            let mut cfg = Config::default();
            cfg.daemon.enabled = enabled;
            let error = run(
                &cfg,
                Action::Tail {
                    topics: Vec::new(),
                    json: false,
                },
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("thegn serve"), "enabled={enabled}: {error}");
        }
    }

    #[test]
    fn top_level_parser_exposes_views_tail() {
        let cli = crate::Cli::try_parse_from([
            "thegn", "views", "tail", "--topic", "sessions", "--topic", "panel:/w", "--json",
        ])
        .unwrap();
        let Some(crate::Command::Views {
            action: Action::Tail { topics, json },
        }) = cli.command
        else {
            panic!("views tail did not parse as the views command");
        };
        assert_eq!(topics, vec!["sessions".to_owned(), "panel:/w".to_owned()]);
        assert!(json);
    }

    #[test]
    fn lead_is_a_known_view_topic() {
        assert_eq!(topics(&["lead".into()]).unwrap(), vec![TopicId::Lead]);
    }
}
