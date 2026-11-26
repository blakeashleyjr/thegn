//! macOS **fallback** backend driving Music.app + Spotify via `osascript`
//! (AppleScript). Universal now-playing (any app, incl. browser tabs) comes from
//! [`crate::mediaremote`], which `auto` prefers; this per-app floor runs only
//! when the MediaRemote adapter isn't installed. No entitlement, every macOS
//! version — it scripts the two reliably-scriptable players directly (broader
//! apps like VLC/browsers aren't uniformly scriptable, so they're covered by the
//! MediaRemote path rather than faked here).
//!
//! Poll mode (`caps.signals = false`): the host re-snapshots on the
//! `[media] poll_interval_secs` ticker. The unit-separated read output is folded
//! by the Linux-testable `applescript_parse`.

use futures::future::BoxFuture;
use tokio::process::Command;

use crate::model::{LoopMode, MediaState, Playlist};
use crate::{MediaBackend, MediaCaps, MediaError};

/// Players probed, in priority order. The first running + non-stopped one wins.
const APPS: &[&str] = &["Spotify", "Music"];

/// `osascript` controller for the app selected by the last snapshot.
pub struct AppleScript {
    /// Target selected by the most recent snapshot. Control commands in the
    /// GUI are state-derived, so they must not re-resolve to another app.
    snapshot_app: std::sync::Mutex<Option<&'static str>>,
    /// Whether controls use `snapshot_app` (off by default: the TUI's controls
    /// act on whichever app is active now).
    pin_controls: bool,
}

impl AppleScript {
    pub fn new() -> Self {
        AppleScript {
            snapshot_app: std::sync::Mutex::new(None),
            pin_controls: false,
        }
    }

    /// Send controls to the app the last snapshot read (the GUI's
    /// read-then-write flow).
    #[must_use]
    pub fn with_pinned_controls(mut self, pin: bool) -> Self {
        self.pin_controls = pin;
        self
    }

    /// Read one app; `Ok(None)` when it isn't running or is stopped.
    async fn read_one(&self, app: &str) -> Result<Option<String>, MediaError> {
        let line = osascript(&crate::applescript_parse::read_script(app)).await?;
        Ok(if line.is_empty() { None } else { Some(line) })
    }

    /// The first running + non-stopped player (the control target).
    async fn active_app(&self) -> Result<Option<(&'static str, String)>, MediaError> {
        let mut reads = Vec::with_capacity(APPS.len());
        for app in APPS {
            reads.push((*app, self.read_one(app).await));
        }
        crate::applescript_parse::pick_active(reads)
    }

    pub async fn list_players(&self) -> Result<Vec<String>, MediaError> {
        match self.active_app().await {
            Ok(Some((app, _))) => Ok(vec![app.to_string()]),
            Ok(None) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Send a control body to the active app (Spotify and Music share most verbs;
    /// the differing ones pass distinct bodies).
    async fn control(&self, spotify_body: &str, music_body: &str) -> Result<(), MediaError> {
        let app = self.selected_app().await?;
        let body = if app == "Spotify" {
            spotify_body
        } else {
            music_body
        };
        self.control_app(app, body).await
    }

    async fn selected_app(&self) -> Result<&'static str, MediaError> {
        if self.pin_controls
            && let Some(app) = self.snapshot_app.lock().ok().and_then(|app| *app)
        {
            return Ok(app);
        }
        let (app, _) = self.active_app().await?.ok_or(MediaError::NoPlayer)?;
        Ok(app)
    }

    async fn control_app(&self, app: &str, body: &str) -> Result<(), MediaError> {
        osascript(&format!(
            "if application \"{app}\" is running then\ntell application \"{app}\"\n{body}\nend tell\nend if"
        ))
        .await
        .map(|_| ())
    }
}

impl Default for AppleScript {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaBackend for AppleScript {
    fn snapshot(&self) -> BoxFuture<'_, Result<Option<MediaState>, MediaError>> {
        Box::pin(async move {
            match self.active_app().await? {
                Some((app, line)) => {
                    if let Ok(mut selected) = self.snapshot_app.lock() {
                        *selected = Some(app);
                    }
                    Ok(Some(crate::applescript_parse::parse_line(&line)?))
                }
                None => {
                    if let Ok(mut selected) = self.snapshot_app.lock() {
                        *selected = None;
                    }
                    Ok(None)
                }
            }
        })
    }

    fn play_pause(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.control("playpause", "playpause").await })
    }
    fn next(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.control("next track", "next track").await })
    }
    fn previous(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.control("previous track", "previous track").await })
    }
    fn set_shuffle(&self, on: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let v = if on { "true" } else { "false" };
            self.control(
                &format!("set shuffling to {v}"),
                &format!("set shuffle enabled to {v}"),
            )
            .await
        })
    }
    fn set_loop(&self, mode: LoopMode) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let app = self.selected_app().await?;
            let body = crate::applescript_parse::loop_body(app, mode)?;
            self.control_app(app, body).await
        })
    }
    fn volume_step(&self, delta: f64) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            // `sound volume` is 0..=100 on both apps; clamp in-script.
            let step = (delta * 100.0).round() as i64;
            let body = format!(
                "set v to (sound volume) + {step}\nif v > 100 then set v to 100\nif v < 0 then set v to 0\nset sound volume to v"
            );
            self.control(&body, &body).await
        })
    }

    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, MediaError>> {
        Box::pin(async move { Err(MediaError::Unsupported("AppleScript playlists".into())) })
    }
    fn activate_playlist<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            Err(MediaError::Unsupported(
                "AppleScript playlist activation".into(),
            ))
        })
    }

    fn seek(
        &self,
        offset: std::time::Duration,
        forward: bool,
    ) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            // `player position` is in seconds on both apps; nudge relative to it.
            let step = offset.as_secs_f64() * if forward { 1.0 } else { -1.0 };
            let body = format!(
                "set p to (player position) + {step}\nif p < 0 then set p to 0\nset player position to p"
            );
            self.control(&body, &body).await
        })
    }
    fn set_position<'a>(
        &'a self,
        pos: std::time::Duration,
        _track_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            let body = format!("set player position to {}", pos.as_secs_f64());
            self.control(&body, &body).await
        })
    }
    fn set_volume(&self, level: u8) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let body = format!("set sound volume to {}", level.min(100));
            self.control(&body, &body).await
        })
    }

    /// The running scriptable apps; no push watcher (the host polls).
    fn players(&self) -> BoxFuture<'_, Result<Vec<String>, MediaError>> {
        Box::pin(async move { self.list_players().await })
    }

    fn caps(&self) -> MediaCaps {
        MediaCaps {
            shuffle: true,
            loop_mode: true,
            volume: true,
            playlists: false,
            signals: false, // host polls on [media] poll_interval_secs
            seek: true,
            art: false,
            queue: false,
            abs_volume: true,
            chapters: false,
            fullscreen: false,
        }
    }
}

/// Run an AppleScript via `osascript -e`, returning trimmed stdout.
async fn osascript(script: &str) -> Result<String, MediaError> {
    osascript_with_command(script, Command::new("osascript")).await
}

async fn osascript_with_command(script: &str, mut cmd: Command) -> Result<String, MediaError> {
    cmd.arg("-e").arg(script);
    let out = crate::helper::output(cmd, crate::helper::Limits::OP)
        .await
        .map_err(|e| e.into_media("osascript"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(MediaError::Backend(crate::helper::exit_diagnostic(
            "osascript",
            out.status.code(),
            &out.stderr,
        )))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::osascript_with_command;
    use std::os::unix::fs::PermissionsExt;
    use tokio::process::Command;

    #[tokio::test]
    async fn failed_osascript_with_empty_stderr_reports_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("osascript");
        std::fs::write(&helper, "#!/bin/sh\nexit 7\n").unwrap();
        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&helper, permissions).unwrap();

        assert!(matches!(
            osascript_with_command("ignored", Command::new(helper))
                .await,
            Err(crate::MediaError::Backend(message))
                if message == "osascript exited with status 7"
        ));
    }
}
