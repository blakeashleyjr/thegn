//! macOS universal now-playing via the **mediaremote-adapter**. Apple gated the
//! private `MRMediaRemoteGetNowPlayingInfo` read path for unsigned binaries on
//! 15.4+, so a system-signed helper (the `mediaremote-adapter` project) is the
//! supported way to read the system Now-Playing session — which covers *every*
//! app (browsers, Spotify, Music, VLC, …), unlike the per-app AppleScript floor.
//!
//! We shell out to the adapter: `get` for a one-shot snapshot, `stream` for a
//! push watcher that emits a JSON line per change (the ~0%-idle contract). The
//! adapter command is discovered from `$THEGN_MEDIAREMOTE_ADAPTER` (a
//! space-separated argv prefix) or the `mediaremote-adapter` binary on `PATH`.
//! When it isn't installed, [`MediaRemote::connect`] returns `None` and the
//! caller falls back to [`crate::applescript`].
//!
//! Pure JSON decoding lives in `mediaremote_parse` (Linux-testable).

use futures::future::BoxFuture;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::helper::{self, Limits};
use crate::mediaremote_parse;
use crate::model::MediaState;
use crate::{MediaBackend, MediaCaps, MediaError, MediaWatch};

/// The adapter-backed macOS backend. Holds the resolved argv prefix; each read
/// spawns the adapter (cheap, and nothing COM-like to keep alive).
pub struct MediaRemote {
    /// argv prefix, e.g. `["mediaremote-adapter"]` — subcommand is appended.
    argv: Vec<String>,
}

impl MediaRemote {
    /// Discover the adapter and probe it. `None` when it isn't installed/usable,
    /// so `auto` falls back to AppleScript.
    pub async fn connect() -> Option<MediaRemote> {
        let argv = discover_argv();
        let mr = MediaRemote { argv };
        // A successful, contract-valid `get` (even with an empty payload)
        // proves the adapter runs.
        match mr.run(&["get"]).await {
            Ok(out) => match mediaremote_parse::decode_get(&out) {
                Ok(_) => Some(mr),
                Err(error) => {
                    tracing::debug!(target: "thegn::media", %error, "MediaRemote adapter probe returned an invalid response");
                    None
                }
            },
            Err(error) => {
                tracing::debug!(target: "thegn::media", %error, "MediaRemote adapter probe failed");
                None
            }
        }
    }

    /// Run the adapter with `args` appended, returning trimmed stdout.
    async fn run(&self, args: &[&str]) -> Result<String, MediaError> {
        let (prog, base) = self
            .argv
            .split_first()
            .ok_or_else(|| MediaError::Unavailable("no mediaremote adapter".into()))?;
        let mut cmd = Command::new(prog);
        cmd.args(base).args(args);
        let out = helper::output(cmd, Limits::OP)
            .await
            .map_err(|e| e.into_media("mediaremote adapter"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(MediaError::Backend(helper::exit_diagnostic(
                "mediaremote adapter",
                out.status.code(),
                &out.stderr,
            )))
        }
    }

    pub async fn list_players(&self) -> Result<Vec<String>, MediaError> {
        match self.snapshot().await {
            Ok(Some(s)) if !s.player.is_empty() => Ok(vec![s.player]),
            Ok(_) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Spawn the streaming watcher (`stream`): one JSON line per change.
    pub async fn watch(&self) -> Result<MediaRemoteWatch, MediaError> {
        let (prog, base) = self
            .argv
            .split_first()
            .ok_or_else(|| MediaError::Unavailable("no mediaremote adapter".into()))?;
        let mut cmd = Command::new(prog);
        cmd.args(base)
            .arg("stream")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        // Own process group so Drop can take down adapter descendants too.
        crate::platform::prepare_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| MediaError::Unavailable(format!("mediaremote stream: {e}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| MediaError::Backend("mediaremote stream: no stdout".into()))?;
        Ok(MediaRemoteWatch {
            child,
            lines: BufReader::new(stdout),
            rec: Vec::new(),
        })
    }
}

impl MediaBackend for MediaRemote {
    fn snapshot(&self) -> BoxFuture<'_, Result<Option<MediaState>, MediaError>> {
        Box::pin(async move {
            let out = self.run(&["get"]).await?;
            mediaremote_parse::decode_get(&out)
        })
    }

    // The adapter's control verbs (`play`, `pause`, `next`, `previous`) map onto
    // the shared transport; where the adapter build lacks a verb it errors and
    // the UI simply reports it.
    fn play_pause(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.run(&["toggle"]).await.map(|_| ()) })
    }
    fn next(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.run(&["next"]).await.map(|_| ()) })
    }
    fn previous(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.run(&["previous"]).await.map(|_| ()) })
    }
    fn set_shuffle(&self, _on: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { Err(MediaError::Unsupported("shuffle".into())) })
    }
    fn set_loop(&self, _mode: crate::model::LoopMode) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { Err(MediaError::Unsupported("loop".into())) })
    }
    fn volume_step(&self, _delta: f64) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { Err(MediaError::Unsupported("volume step".into())) })
    }
    fn playlists(&self) -> BoxFuture<'_, Result<Vec<crate::model::Playlist>, MediaError>> {
        Box::pin(async move { Err(MediaError::Unsupported("playlists".into())) })
    }
    fn activate_playlist<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move { Err(MediaError::Unsupported("playlist activation".into())) })
    }

    fn players(&self) -> BoxFuture<'_, Result<Vec<String>, MediaError>> {
        Box::pin(async move { self.list_players().await })
    }

    /// The adapter's `watch` stream push watcher.
    fn watch(&self) -> BoxFuture<'_, Result<Option<Box<dyn MediaWatch + Send>>, MediaError>> {
        Box::pin(async move {
            MediaRemote::watch(self)
                .await
                .map(|w| Some(Box::new(w) as Box<dyn MediaWatch + Send>))
        })
    }

    fn caps(&self) -> MediaCaps {
        MediaCaps {
            shuffle: false,
            loop_mode: false,
            volume: false,
            playlists: false,
            signals: true, // push via `stream`
            seek: false,
            art: false,
            queue: false,
            abs_volume: false,
            chapters: false,
            fullscreen: false,
        }
    }
}

/// The streaming watcher: each `stream` line is one now-playing change.
pub struct MediaRemoteWatch {
    child: Child,
    lines: BufReader<tokio::process::ChildStdout>,
    /// Partial record carried across a cancelled `changed()` call.
    rec: Vec<u8>,
}

/// Longest stream record accepted; a longer line is treated as a broken stream.
const MAX_RECORD: u64 = 64 * 1024;

impl MediaWatch for MediaRemoteWatch {
    fn changed(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            // A newline-terminated record ⇒ a change; EOF, error, or an
            // oversize record ⇒ stream ended (Drop then kills the tree). There
            // is deliberately no read-idle deadline: a push stream is silent
            // between changes, and a timer would break the 0%-idle contract.
            let room = MAX_RECORD.saturating_sub(self.rec.len() as u64);
            let n = (&mut self.lines)
                .take(room)
                .read_until(b'\n', &mut self.rec)
                .await;
            let whole = matches!(n, Ok(n) if n > 0) && self.rec.last() == Some(&b'\n');
            if whole {
                self.rec.clear();
            }
            whole
        })
    }
}

impl Drop for MediaRemoteWatch {
    fn drop(&mut self) {
        // Kill the whole adapter tree while the leader is unreaped (`id()` is
        // None once reaped, so we never killpg a recycled pgid); `kill_on_drop`
        // then reaps the leader in the background.
        if let Some(pid) = self.child.id() {
            crate::platform::kill_group(pid);
        }
        let _ = self.child.start_kill(); // best-effort: child may already have exited
    }
}

/// The adapter argv: `$THEGN_MEDIAREMOTE_ADAPTER` (space-split) overrides;
/// otherwise the `mediaremote-adapter` binary on `PATH`.
fn discover_argv() -> Vec<String> {
    if let Ok(cmd) = std::env::var("THEGN_MEDIAREMOTE_ADAPTER") {
        let argv: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
        if !argv.is_empty() {
            return argv;
        }
    }
    vec!["mediaremote-adapter".to_string()]
}

#[cfg(all(test, unix))]
mod tests {
    use super::{MAX_RECORD, MediaRemote};
    use crate::model::PlaybackState;
    use crate::{MediaBackend, MediaError};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    fn fake_helper(dir: &std::path::Path, script: &str) -> std::path::PathBuf {
        let helper = dir.join("mediaremote-adapter");
        std::fs::write(&helper, script).unwrap();
        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&helper, permissions).unwrap();
        helper
    }

    #[tokio::test]
    async fn fake_get_helper_does_not_advertise_unreported_skip_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let helper = fake_helper(
            dir.path(),
            "#!/bin/sh\ntest \"$1\" = get || exit 2\nprintf '%s\\n' '{\"title\":\"Track\",\"playing\":true}'\n",
        );

        let backend = MediaRemote {
            argv: vec![helper.to_string_lossy().into_owned()],
        };
        let state = backend.snapshot().await.unwrap().unwrap();
        assert!(!state.can_go_next);
        assert!(!state.can_go_previous);
    }

    #[tokio::test]
    async fn failed_get_with_empty_stderr_reports_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("mediaremote-adapter");
        std::fs::write(&helper, "#!/bin/sh\nexit 7\n").unwrap();
        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let backend = MediaRemote {
            argv: vec![helper.to_string_lossy().into_owned()],
        };
        assert!(matches!(
            backend.run(&["get"]).await,
            Err(crate::MediaError::Backend(message))
                if message == "mediaremote adapter exited with status 7"
        ));
    }

    #[tokio::test]
    async fn fake_stream_starts_through_backend_trait_and_reports_eof() {
        let dir = tempfile::tempdir().unwrap();
        let helper = fake_helper(
            dir.path(),
            "#!/bin/sh\ntest \"$1\" = stream || exit 2\nprintf '%s\\n' '{\"title\":\"Track\"}'\n",
        );
        let backend = MediaRemote {
            argv: vec![helper.to_string_lossy().into_owned()],
        };

        let watch = MediaBackend::watch(&backend).await.unwrap();
        assert!(watch.is_some());

        let missing = MediaRemote {
            argv: vec![
                dir.path()
                    .join("missing-mediaremote-adapter")
                    .to_string_lossy()
                    .into_owned(),
            ],
        };
        assert!(matches!(
            MediaBackend::watch(&missing).await,
            Err(MediaError::Unavailable(_))
        ));

        let mut watch = watch.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), watch.changed())
                .await
                .unwrap()
        );
        assert!(
            !tokio::time::timeout(Duration::from_secs(2), watch.changed())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn fake_stream_accepts_limit_record_then_ends_on_oversized_record() {
        let dir = tempfile::tempdir().unwrap();
        let base_record_len = b"{\"title\":\"\"}".len();
        let valid_title_len = MAX_RECORD as usize - base_record_len - 1;
        let limit_record = format!("{{\"title\":\"{}\"}}", "x".repeat(valid_title_len));
        let oversized_record = format!("{{\"title\":\"{}\"}}", "x".repeat(valid_title_len + 1));
        let script = format!(
            "#!/bin/sh\ntest \"$1\" = stream || exit 2\nprintf '%s\\n' '{}' '{}'\nsleep 30\n",
            limit_record, oversized_record
        );
        let helper = fake_helper(dir.path(), &script);
        let backend = MediaRemote {
            argv: vec![helper.to_string_lossy().into_owned()],
        };

        let mut watch = MediaBackend::watch(&backend).await.unwrap().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), watch.changed())
                .await
                .unwrap()
        );
        assert!(
            !tokio::time::timeout(Duration::from_secs(2), watch.changed())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn fake_watch_notification_refreshes_active_session_and_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.json");
        let trigger = dir.path().join("trigger");
        std::fs::create_dir(&trigger).unwrap();
        std::fs::write(
            &session,
            r#"{"title":"First","player":"Music","playing":true}"#,
        )
        .unwrap();
        let helper = fake_helper(
            dir.path(),
            r#"#!/bin/sh
if [ "$3" = get ]; then
    cat "$1"
elif [ "$3" = stream ]; then
    while [ ! -e "$2/first" ]; do sleep 0.01; done
    printf '%s\n' '{"title":"notification one"}'
    while [ ! -e "$2/second" ]; do sleep 0.01; done
    printf '%s\n' '{"title":"notification two"}'
    sleep 30
else
    exit 2
fi
"#,
        );
        let backend = MediaRemote {
            argv: vec![
                helper.to_string_lossy().into_owned(),
                session.to_string_lossy().into_owned(),
                trigger.to_string_lossy().into_owned(),
            ],
        };

        let mut watch = MediaBackend::watch(&backend).await.unwrap().unwrap();
        std::fs::write(trigger.join("first"), "").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), watch.changed())
                .await
                .unwrap()
        );
        let first = MediaBackend::snapshot_with_caps(&backend)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.state.title, "First");
        assert_eq!(first.state.player, "Music");
        assert_eq!(first.state.state, PlaybackState::Playing);
        assert!(!first.state.can_go_next);
        assert!(!first.state.can_go_previous);

        std::fs::write(
            &session,
            r#"{"title":"Second","player":"VLC","playing":false}"#,
        )
        .unwrap();
        std::fs::write(trigger.join("second"), "").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), watch.changed())
                .await
                .unwrap()
        );
        let second = MediaBackend::snapshot_with_caps(&backend)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.state.title, "Second");
        assert_eq!(second.state.player, "VLC");
        assert_eq!(second.state.state, PlaybackState::Paused);
        assert!(!second.state.can_go_next);
        assert!(!second.state.can_go_previous);
        assert_eq!(second.caps, backend.caps());
    }
}
