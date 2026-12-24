//! Push watcher for the mpv backend: one long-lived IPC connection with
//! `observe_property` registered for everything a snapshot shows, so the host
//! re-reads on a change instead of on a timer.
//!
//! `time-pos` and `duration` are deliberately not observed. mpv reports
//! `time-pos` for every frame, and re-estimates `duration` continuously for
//! live and some variable-bitrate files; either would turn the push path into
//! a poll. A seek, and the start of playback, wake through `playback-restart`.

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::{MediaError, MediaWatch};

/// Properties whose changes alter a snapshot.
const OBSERVED: &[&str] = &[
    "pause",
    "idle-active",
    "metadata",
    "media-title",
    "volume",
    "loop-file",
    "loop-playlist",
    "video-format",
    "seekable",
    "playlist-pos",
    "playlist-count",
];

/// Longest event line kept. Only the fact that a property changed matters, so
/// a longer one (a huge tag) is drained and still counts as a change.
const MAX_EVENT_LINE_BYTES: usize = 64 * 1024;

/// What one line from mpv means to the watcher.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    Change,
    /// Reply to the observe request with this id, and whether mpv accepted it.
    Reply(u64, bool),
    Shutdown,
    Other,
}

fn classify(line: &[u8]) -> Line {
    let Ok(msg) = serde_json::from_slice::<Value>(line) else {
        return Line::Other;
    };
    match msg.get("event").and_then(Value::as_str) {
        Some("property-change" | "playback-restart") => Line::Change,
        Some("shutdown") => Line::Shutdown,
        Some(_) => Line::Other,
        None => match msg.get("request_id").and_then(Value::as_u64) {
            Some(id) => Line::Reply(
                id,
                msg.get("error").and_then(Value::as_str) == Some("success"),
            ),
            None => Line::Other,
        },
    }
}

/// A live mpv event subscription. Dropping it closes the connection, which
/// also makes mpv forget the observers.
pub struct MpvWatch {
    reader: BufReader<OwnedReadHalf>,
    // Kept open: closing our write side makes mpv drop the client.
    _writer: OwnedWriteHalf,
    /// Partial line carried across a cancelled `changed()` call.
    line: Vec<u8>,
    line_too_long: bool,
    /// A change arrived while the observers were being registered.
    pending: bool,
    ended: bool,
}

impl MpvWatch {
    /// Register the observers on an authenticated connection and wait for mpv
    /// to accept each one, so a watcher that could never fire is an error (the
    /// host then polls) and not a silent stream. The caller bounds the time.
    pub(crate) async fn register(
        reader: OwnedReadHalf,
        mut writer: OwnedWriteHalf,
    ) -> Result<Self, MediaError> {
        let mut request = String::new();
        for (id, name) in (1u64..).zip(OBSERVED) {
            let line = json!({"command": ["observe_property", id, name], "request_id": id});
            request.push_str(&line.to_string());
            request.push('\n');
        }
        writer
            .write_all(request.as_bytes())
            .await
            .map_err(|e| MediaError::Backend(format!("mpv observe: {e}")))?;
        let mut watch = MpvWatch {
            reader: BufReader::new(reader),
            _writer: writer,
            line: Vec::new(),
            line_too_long: false,
            pending: false,
            ended: false,
        };
        let mut accepted = 0;
        while accepted < OBSERVED.len() {
            match watch.next_line().await {
                Some(Line::Reply(_, true)) => accepted += 1,
                Some(Line::Reply(id, false)) => {
                    return Err(MediaError::Backend(format!(
                        "mpv rejected observe_property {id}"
                    )));
                }
                // mpv sends each property's current value once. Keep that as
                // one wake: it closes the gap since the host's last snapshot.
                Some(Line::Change) => watch.pending = true,
                Some(Line::Other) => {}
                Some(Line::Shutdown) | None => {
                    return Err(MediaError::Backend("mpv closed the socket".into()));
                }
            }
        }
        Ok(watch)
    }

    /// The next whole line, or `None` when the connection is over. Cancel-safe:
    /// consumed bytes live on `self`, and `fill_buf` is the only await.
    async fn next_line(&mut self) -> Option<Line> {
        loop {
            let buf = match self.reader.fill_buf().await {
                Ok(buf) if !buf.is_empty() => buf,
                Ok(_) => return None,
                Err(error) => {
                    tracing::debug!(target: "thegn::media", %error, "mpv event read failed");
                    return None;
                }
            };
            let newline = buf.iter().position(|b| *b == b'\n');
            let take = newline.unwrap_or(buf.len());
            if self.line_too_long || self.line.len() + take > MAX_EVENT_LINE_BYTES {
                self.line_too_long = true;
                self.line.clear();
            } else {
                self.line.extend_from_slice(&buf[..take]);
            }
            self.reader.consume(newline.map_or(take, |at| at + 1));
            if newline.is_some() {
                let line = if std::mem::take(&mut self.line_too_long) {
                    Line::Change
                } else {
                    classify(&self.line)
                };
                self.line.clear();
                return Some(line);
            }
        }
    }
}

impl MediaWatch for MpvWatch {
    fn changed(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            if std::mem::take(&mut self.pending) {
                return true;
            }
            while !self.ended {
                match self.next_line().await {
                    Some(Line::Change) => return true,
                    Some(Line::Reply(..) | Line::Other) => {}
                    Some(Line::Shutdown) | None => self.ended = true,
                }
            }
            false
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MediaBackend, MpvIpc};
    use std::time::Duration;
    use tokio::net::UnixListener;
    use tokio::net::unix::OwnedWriteHalf;

    /// Fake mpv that answers every observe request with `error`, then hands
    /// its write side to the test. `initial` is sent before the replies.
    fn observing_server(
        error: &'static str,
        initial: &'static str,
    ) -> (
        tempfile::TempDir,
        MpvIpc,
        tokio::task::JoinHandle<(Vec<Value>, OwnedWriteHalf)>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mpv.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            let mut lines = BufReader::new(rd).lines();
            let mut seen = Vec::new();
            wr.write_all(initial.as_bytes()).await.unwrap();
            while seen.len() < OBSERVED.len() {
                let line = lines.next_line().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let reply = json!({"request_id": request["request_id"], "error": error});
                seen.push(request["command"].clone());
                if wr.write_all(format!("{reply}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
            // Keep the read side open for as long as the test holds the writer.
            tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
            (seen, wr)
        });
        let mpv = MpvIpc::new(path.to_string_lossy().into_owned());
        (dir, mpv, server)
    }

    async fn is_quiet(watch: &mut Box<dyn MediaWatch + Send>) -> bool {
        tokio::time::timeout(Duration::from_millis(50), watch.changed())
            .await
            .is_err()
    }

    #[tokio::test]
    async fn observe_event_wakes_the_watcher_and_unrelated_events_do_not() {
        let (_dir, mpv, server) = observing_server("success", "");
        assert!(mpv.caps().signals);
        let mut watch = mpv.watch().await.unwrap().unwrap();
        let (seen, mut wr) = server.await.unwrap();
        for (request, name) in seen.iter().zip(OBSERVED) {
            assert_eq!(request[0], "observe_property");
            assert_eq!(request[2], *name);
        }
        assert!(!OBSERVED.contains(&"time-pos"), "one event per frame");
        assert!(is_quiet(&mut watch).await);

        wr.write_all(b"{\"event\":\"audio-reconfig\"}\nnot json\n")
            .await
            .unwrap();
        assert!(is_quiet(&mut watch).await);

        // Split across a cancelled wait: the partial line must not be lost.
        wr.write_all(b"{\"event\":\"property-change\",\"id\":1,")
            .await
            .unwrap();
        assert!(is_quiet(&mut watch).await);
        wr.write_all(b"\"name\":\"pause\",\"data\":true}\n")
            .await
            .unwrap();
        assert!(watch.changed().await);
        assert!(is_quiet(&mut watch).await);

        wr.write_all(b"{\"event\":\"playback-restart\"}\n")
            .await
            .unwrap();
        assert!(watch.changed().await, "a finished seek moves the position");

        drop(wr);
        assert!(!watch.changed().await);
        assert!(!watch.changed().await, "an ended stream stays ended");
    }

    #[tokio::test]
    async fn oversized_change_is_drained_and_still_wakes() {
        let (_dir, mpv, server) = observing_server("success", "");
        let mut watch = mpv.watch().await.unwrap().unwrap();
        let (_seen, mut wr) = server.await.unwrap();
        let long = "x".repeat(MAX_EVENT_LINE_BYTES * 2);
        let writer = tokio::spawn(async move {
            wr.write_all(
                format!("{{\"event\":\"property-change\",\"data\":\"{long}\"}}\n").as_bytes(),
            )
            .await
            .unwrap();
            wr
        });
        assert!(watch.changed().await);
        let _wr = writer.await.unwrap();
        assert!(is_quiet(&mut watch).await);
    }

    #[tokio::test]
    async fn initial_values_are_one_wake_and_shutdown_ends_the_stream() {
        let (_dir, mpv, server) = observing_server(
            "success",
            "{\"event\":\"property-change\",\"id\":1}\n{\"event\":\"property-change\",\"id\":2}\n",
        );
        let mut watch = mpv.watch().await.unwrap().unwrap();
        let (_seen, mut wr) = server.await.unwrap();
        assert!(watch.changed().await);
        assert!(is_quiet(&mut watch).await);
        wr.write_all(b"{\"event\":\"shutdown\"}\n").await.unwrap();
        assert!(!watch.changed().await);
    }

    #[tokio::test]
    async fn rejected_observer_is_an_error_and_a_missing_mpv_is_polled() {
        let (_dir, mpv, _server) = observing_server("invalid parameter", "");
        assert!(matches!(mpv.watch().await, Err(MediaError::Backend(_))));

        // Not running yet: no stream, so the host polls until it appears.
        let absent = MpvIpc::new("/nonexistent/mpv.sock".into());
        assert!(absent.watch().await.unwrap().is_none());
    }
}
