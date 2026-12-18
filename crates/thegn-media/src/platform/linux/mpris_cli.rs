//! `playerctl` CLI fallback for MPRIS — used when the native `zbus` path can't
//! open a session bus. Drives the same `org.mpris.MediaPlayer2` players through
//! the `playerctl` binary. No playlist support (playerctl exposes none); the UI
//! gates that off [`MediaCaps::playlists`].

use std::collections::HashSet;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::process::Command;

use crate::helper::{self, Limits};
use crate::model::{
    LoopMode, MAX_FIELD_BYTES, MAX_ID_BYTES, MediaKind, MediaState, PLAYER_LIST_LIMIT,
    PlaybackState, Playlist, is_valid_opaque_id,
};
use crate::{MediaBackend, MediaCaps, MediaError, MediaSnapshot};

/// Field separator for the `metadata --format` template. `markup_escape` turns
/// C0 control bytes other than TAB/LF/CR into character references, so metadata
/// fields cannot contain this raw delimiter.
const SEP: char = '\u{1f}';
const FIELDS: usize = 13;
const FORMAT: &str = "{{markup_escape(playerName)}}\u{1f}{{markup_escape(status)}}\u{1f}{{markup_escape(title)}}\u{1f}{{markup_escape(artist)}}\u{1f}{{markup_escape(album)}}\u{1f}{{markup_escape(mpris:length)}}\u{1f}{{markup_escape(position)}}\u{1f}{{markup_escape(shuffle)}}\u{1f}{{markup_escape(loopStatus)}}\u{1f}{{markup_escape(volume)}}\u{1f}{{markup_escape(mpris:artUrl)}}\u{1f}{{markup_escape(xesam:url)}}\u{1f}{{markup_escape(mpris:trackid)}}";

pub struct MprisCli {
    priority: Vec<String>,
    /// Pin follow-up controls to the player that produced the last snapshot.
    /// Without this, playerctl reapplies its priority filter on every command
    /// and can send state-derived writes to a newly active player.
    snapshot_player: std::sync::Mutex<Option<String>>,
    /// Whether controls use `snapshot_player` (off by default: the TUI's
    /// controls act on whatever the priority list selects now).
    pin_controls: bool,
}

impl MprisCli {
    pub fn new(priority: Vec<String>) -> Self {
        Self {
            priority,
            snapshot_player: std::sync::Mutex::new(None),
            pin_controls: false,
        }
    }

    /// Send controls to the player the last snapshot read (the GUI's
    /// read-then-write flow). Reads always use the priority list.
    #[must_use]
    pub fn with_pinned_controls(mut self, pin: bool) -> Self {
        self.pin_controls = pin;
        self
    }

    /// Is the `playerctl` binary on `PATH`? One-shot probe, async and bounded so
    /// a wedged binary can neither block a worker thread nor stall resolution.
    pub async fn available() -> bool {
        let mut cmd = Command::new("playerctl");
        cmd.arg("--version");
        matches!(helper::output(cmd, Limits::PROBE).await, Ok(o) if o.status.success())
    }

    /// `--player=a,b,c` priority list, when configured; a control from a
    /// pinned client uses the player the last snapshot read instead.
    fn player_arg(&self, control: bool) -> Option<String> {
        if control
            && self.pin_controls
            && let Some(player) = self
                .snapshot_player
                .lock()
                .ok()
                .and_then(|player| player.clone())
        {
            return Some(format!("--player={player}"));
        }
        let names: Vec<&str> = self
            .priority
            .iter()
            .map(String::as_str)
            .filter(|p| !p.is_empty())
            .collect();
        if names.is_empty() {
            None
        } else {
            Some(format!("--player={}", names.join(",")))
        }
    }

    /// Run `playerctl <args>`, removing only its final record terminator.
    async fn run(&self, args: &[&str]) -> Result<String, MediaError> {
        self.run_as(args, true).await
    }

    /// `run`, for a read (`control == false`) or a control.
    async fn run_as(&self, args: &[&str], control: bool) -> Result<String, MediaError> {
        let mut cmd = Command::new("playerctl");
        if let Some(p) = self.player_arg(control) {
            cmd.arg(p);
        }
        cmd.args(args);
        let out = helper::output(cmd, Limits::OP)
            .await
            .map_err(|e| e.into_media("playerctl"))?;
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stdout = stdout.strip_suffix('\n').unwrap_or(&stdout);
            let stdout = stdout.strip_suffix('\r').unwrap_or(stdout);
            Ok(stdout.to_string())
        } else {
            tracing::debug!(
                target: "thegn::media",
                stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                "playerctl {args:?} failed"
            );
            Err(classify_failure(&out.stderr))
        }
    }

    pub async fn list_players(&self) -> Result<Vec<String>, MediaError> {
        // `--list-all` ignores the --player filter, so call playerctl directly.
        let mut cmd = Command::new("playerctl");
        cmd.arg("--list-all");
        let out = helper::output(cmd, Limits::OP)
            .await
            .map_err(|e| e.into_media("playerctl"))?;
        if !out.status.success() {
            return match classify_failure(&out.stderr) {
                MediaError::NoPlayer => Ok(Vec::new()),
                error => Err(error),
            };
        }
        Ok(parse_players(&out.stdout))
    }
}

impl MediaBackend for MprisCli {
    fn snapshot(&self) -> BoxFuture<'_, Result<Option<MediaState>, MediaError>> {
        Box::pin(async move {
            let line = match self.run_as(&["metadata", "--format", FORMAT], false).await {
                Ok(l) => l,
                Err(MediaError::NoPlayer) => return Ok(None),
                Err(e) => return Err(e),
            };
            let state = parse_line(&line)?;
            if let Ok(mut player) = self.snapshot_player.lock() {
                *player = Some(state.player.clone());
            }
            Ok(Some(state))
        })
    }

    fn snapshot_with_caps(&self) -> BoxFuture<'_, Result<Option<MediaSnapshot>, MediaError>> {
        Box::pin(async move {
            Ok(self.snapshot().await?.map(|state| MediaSnapshot {
                caps: snapshot_caps(&state),
                state,
            }))
        })
    }

    fn play_pause(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.run(&["play-pause"]).await.map(|_| ()) })
    }
    fn next(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.run(&["next"]).await.map(|_| ()) })
    }
    fn previous(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.run(&["previous"]).await.map(|_| ()) })
    }
    fn set_shuffle(&self, on: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            self.run(&["shuffle", if on { "On" } else { "Off" }])
                .await
                .map(|_| ())
        })
    }
    fn set_loop(&self, mode: LoopMode) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move { self.run(&["loop", mode.as_mpris()]).await.map(|_| ()) })
    }
    fn volume_step(&self, delta: f64) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            // playerctl relative-volume syntax: "0.05+" / "0.05-".
            let arg = format!("{:.3}{}", delta.abs(), if delta < 0.0 { "-" } else { "+" });
            self.run(&["volume", &arg]).await.map(|_| ())
        })
    }

    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, MediaError>> {
        Box::pin(async {
            Err(MediaError::Unsupported(
                "playerctl playlists are not implemented".into(),
            ))
        })
    }
    fn activate_playlist<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async {
            Err(MediaError::Unsupported(
                "playerctl playlist activation is not implemented".into(),
            ))
        })
    }

    fn seek(&self, offset: Duration, forward: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            // `playerctl position <secs>+` / `<secs>-` seeks relative.
            let arg = format!(
                "{:.3}{}",
                offset.as_secs_f64(),
                if forward { "+" } else { "-" }
            );
            self.run(&["position", &arg]).await.map(|_| ())
        })
    }
    fn set_position<'a>(
        &'a self,
        pos: Duration,
        _track_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            // Bare `playerctl position <secs>` sets an absolute position.
            let arg = format!("{:.3}", pos.as_secs_f64());
            self.run(&["position", &arg]).await.map(|_| ())
        })
    }
    fn set_volume(&self, level: u8) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let arg = format!("{:.3}", (level.min(100) as f64) / 100.0);
            self.run(&["volume", &arg]).await.map(|_| ())
        })
    }

    /// `playerctl --list-all`; no push watcher (the host polls).
    fn players(&self) -> BoxFuture<'_, Result<Vec<String>, MediaError>> {
        Box::pin(async move { self.list_players().await })
    }

    fn caps(&self) -> MediaCaps {
        // Pre-snapshot upper bound; each snapshot narrows this to reported fields.
        MediaCaps {
            shuffle: true,
            loop_mode: true,
            volume: true,
            playlists: false,
            signals: false, // host polls on [media] poll_interval_secs
            seek: true,
            art: true,
            queue: false,
            abs_volume: true,
            chapters: false,
            fullscreen: false,
        }
    }
}

/// playerctl exposes no MPRIS `Can*` properties, so offer controls only when
/// the player reported the property they change.
fn snapshot_caps(state: &MediaState) -> MediaCaps {
    let volume = state.volume.is_some();
    MediaCaps {
        shuffle: state.shuffle.is_some(),
        loop_mode: state.loop_mode.is_some(),
        volume,
        playlists: false,
        signals: false,
        seek: state.can_seek,
        art: true,
        queue: false,
        abs_volume: volume,
        chapters: false,
        fullscreen: false,
    }
}

fn classify_failure(stderr: &[u8]) -> MediaError {
    let text = String::from_utf8_lossy(stderr);
    if text.contains("No players found") {
        return MediaError::NoPlayer;
    }
    let mut message: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(200)
        .collect();
    if message.trim().is_empty() {
        message = "playerctl exited unsuccessfully".into();
    }
    MediaError::Backend(message.trim().to_string())
}

/// Parse the escaped, `\x1f`-delimited metadata line atomically.
fn parse_line(line: &str) -> Result<MediaState, MediaError> {
    let encoded: Vec<&str> = line.split(SEP).collect();
    if encoded.len() != FIELDS {
        return Err(MediaError::Backend(format!(
            "malformed playerctl metadata record ({} fields)",
            encoded.len()
        )));
    }
    let f = encoded
        .into_iter()
        .enumerate()
        .map(|(index, field)| {
            let cap = if index == 12 {
                MAX_ID_BYTES
            } else {
                MAX_FIELD_BYTES
            };
            unescape_markup(field, cap)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let get = |i: usize| f[i].text.trim();

    let length = get(5)
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .map(|us| Duration::from_micros(us as u64));
    // `{{position}}` is microseconds in playerctl's templating.
    let position = get(6)
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
        .map(|us| Duration::from_micros(us as u64));

    let player = get(0).to_string();
    let art_raw = f[10].text.as_str();
    let art = art_raw.trim();
    let url = get(11);
    let trackid = f[12].text.as_str();
    Ok(MediaState {
        title: helper::clip_field(get(2)),
        artist: helper::clip_field(get(3)),
        album: helper::clip_field(get(4)),
        state: PlaybackState::from_mpris(get(1)),
        position,
        length,
        shuffle: parse_bool(get(7)),
        loop_mode: parse_loop(get(8)),
        volume: get(9)
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| (v * 100.0).round().clamp(0.0, 100.0) as u8),
        can_go_next: true,
        can_go_previous: true,
        art_url: (!art.is_empty()
            && !f[10].truncated
            && !art_raw.chars().any(char::is_control))
            .then(|| art.to_string()),
        kind: MediaKind::from_hints(&player, None, (!url.is_empty()).then_some(url)),
        // Only tracks with a reported length offer seeking; streams and tracks
        // with unknown length do not.
        can_seek: length.is_some(),
        track_id: (!trackid.is_empty() && !f[12].truncated)
            .then(|| trackid.to_string())
            .filter(|id| is_valid_opaque_id(id)),
        player: helper::clip_field(&player),
    })
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" => Some(true),
        "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

fn parse_loop(s: &str) -> Option<LoopMode> {
    LoopMode::parse_mpris(s)
}

struct Decoded {
    text: String,
    truncated: bool,
}

fn unescape_markup(s: &str, cap: usize) -> Result<Decoded, MediaError> {
    let mut decoded = String::with_capacity(s.len().min(cap));
    let mut truncated = false;
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        truncated |= helper::push_bounded(&mut decoded, &rest[..amp], cap);
        let entity = &rest[amp + 1..];
        let end = entity
            .find(';')
            .filter(|end| *end <= 16)
            .ok_or_else(malformed_escape)?;
        let entity = &entity[..end];
        let character = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "apos" => '\'',
            "quot" => '"',
            numeric if numeric.starts_with("#x") || numeric.starts_with("#X") => {
                if !numeric[2..].bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(malformed_escape());
                }
                let codepoint =
                    u32::from_str_radix(&numeric[2..], 16).map_err(|_| malformed_escape())?;
                char::from_u32(codepoint)
                    .filter(|ch| *ch != '\0')
                    .ok_or_else(malformed_escape)?
            }
            numeric if numeric.starts_with('#') => {
                if !numeric[1..].bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(malformed_escape());
                }
                let codepoint = numeric[1..]
                    .parse::<u32>()
                    .map_err(|_| malformed_escape())?;
                char::from_u32(codepoint)
                    .filter(|ch| *ch != '\0')
                    .ok_or_else(malformed_escape)?
            }
            _ => return Err(malformed_escape()),
        };
        let mut encoded = [0; 4];
        truncated |= helper::push_bounded(&mut decoded, character.encode_utf8(&mut encoded), cap);
        rest = entity_remainder(rest, amp, end);
    }
    truncated |= helper::push_bounded(&mut decoded, rest, cap);
    Ok(Decoded {
        text: decoded,
        truncated,
    })
}

fn parse_players(output: &[u8]) -> Vec<String> {
    let mut players = Vec::new();
    let mut seen = HashSet::new();
    for line in String::from_utf8_lossy(output).lines() {
        let Some(player) = helper::valid_id(line.trim()) else {
            continue;
        };
        if seen.insert(player.clone()) {
            players.push(player);
            if players.len() == PLAYER_LIST_LIMIT {
                break;
            }
        }
    }
    players
}

fn entity_remainder(input: &str, amp: usize, entity_end: usize) -> &str {
    &input[amp + entity_end + 2..]
}

fn malformed_escape() -> MediaError {
    MediaError::Backend("malformed playerctl metadata escape".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn empty_priority_entries_are_not_passed_to_playerctl() {
        assert_eq!(MprisCli::new(vec![String::new()]).player_arg(false), None);
        assert_eq!(
            MprisCli::new(vec!["mpv".into(), String::new(), "spotify".into()])
                .player_arg(false)
                .as_deref(),
            Some("--player=mpv,spotify")
        );
    }

    #[test]
    fn parses_full_line() {
        let line = "spotify\u{1f}Playing\u{1f}Get Lucky\u{1f}Daft Punk\u{1f}Random Access Memories\u{1f}248000000\u{1f}1000000\u{1f}true\u{1f}Playlist\u{1f}0.80\u{1f}art\u{1f}url\u{1f}track-id";
        let s = parse_line(line).unwrap();
        assert_eq!(s.player, "spotify");
        assert_eq!(s.state, PlaybackState::Playing);
        assert_eq!(s.title, "Get Lucky");
        assert_eq!(s.artist, "Daft Punk");
        assert_eq!(s.album, "Random Access Memories");
        assert_eq!(s.length, Some(Duration::from_secs(248)));
        assert_eq!(s.position, Some(Duration::from_secs(1)));
        assert_eq!(s.shuffle, Some(true));
        assert_eq!(s.loop_mode, Some(LoopMode::Playlist));
        assert_eq!(s.volume, Some(80));
    }

    #[test]
    fn snapshot_caps_follow_the_fields_the_player_reported() {
        let line = "spotify\u{1f}Playing\u{1f}Get Lucky\u{1f}Daft Punk\u{1f}Random Access Memories\u{1f}248000000\u{1f}1000000\u{1f}true\u{1f}Playlist\u{1f}0.80\u{1f}art\u{1f}url\u{1f}track-id";
        let state = parse_line(line).unwrap();
        let caps = snapshot_caps(&state);
        assert!(caps.shuffle);
        assert!(caps.loop_mode);
        assert!(caps.volume);
        assert!(caps.abs_volume);
        assert!(caps.seek);
        assert!(caps.art);
        assert!(!caps.playlists);
        assert!(!caps.queue);
        assert!(!caps.chapters);
        assert!(!caps.fullscreen);
        assert!(!caps.signals);
    }

    #[test]
    fn unreported_fields_disable_their_controls() {
        let line = escaped_record([
            "mpv",
            "Paused",
            "Some Song",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
        ]);
        let state = parse_line(&line).unwrap();
        assert!(!state.can_seek);
        let caps = snapshot_caps(&state);
        assert!(!caps.shuffle);
        assert!(!caps.loop_mode);
        assert!(!caps.volume);
        assert!(!caps.abs_volume);
        assert!(!caps.seek);
    }

    #[test]
    fn a_track_without_length_is_not_seekable() {
        let mut fields = [
            "spotify",
            "Playing",
            "Get Lucky",
            "Daft Punk",
            "Random Access Memories",
            "",
            "1000000",
            "true",
            "Playlist",
            "0.80",
            "art",
            "url",
            "track-id",
        ];
        let without_length = escaped_record(fields);
        assert!(!parse_line(&without_length).unwrap().can_seek);

        fields[5] = "248000000";
        let with_length = escaped_record(fields);
        assert!(parse_line(&with_length).unwrap().can_seek);
    }

    fn escaped_record(fields: [&str; FIELDS]) -> String {
        fields
            .into_iter()
            .map(escape_markup_fixture)
            .collect::<Vec<_>>()
            .join(&SEP.to_string())
    }

    fn encoded_record(fields: [&str; FIELDS]) -> String {
        fields.join(&SEP.to_string())
    }

    fn escape_markup_fixture(value: &str) -> String {
        let mut escaped = String::new();
        for ch in value.chars() {
            match ch {
                '&' => escaped.push_str("&amp;"),
                '<' => escaped.push_str("&lt;"),
                '>' => escaped.push_str("&gt;"),
                '\'' => escaped.push_str("&apos;"),
                '"' => escaped.push_str("&quot;"),
                '\u{1f}' => escaped.push_str("&#x1f;"),
                control if control.is_control() && !matches!(control, '\t' | '\n' | '\r') => {
                    write!(escaped, "&#x{:x};", control as u32)
                        .expect("writing to String cannot fail");
                }
                other => escaped.push(other),
            }
        }
        escaped
    }

    #[test]
    fn markup_escaped_separator_round_trips_without_shifting_fields() {
        let line = escaped_record([
            "spotify",
            "Playing",
            "Title\u{1f}continued",
            "Artist",
            "Album",
            "248000000",
            "1000000",
            "true",
            "Playlist",
            "0.80",
            "art",
            "url",
            "track-id",
        ]);
        let state = parse_line(&line).unwrap();
        assert_eq!(state.title, "Title\u{1f}continued");
        assert_eq!(state.artist, "Artist");
        assert_eq!(state.album, "Album");
        assert_eq!(state.volume, Some(80));
    }

    #[test]
    fn markup_entities_decode_once() {
        let line = escaped_record([
            "spotify", "Playing", "&lt;", "AC&DC", "Album", "1", "0", "false", "None", "0.5", "",
            "", "",
        ]);
        let state = parse_line(&line).unwrap();
        assert_eq!(state.title, "&lt;");
        assert_eq!(state.artist, "AC&DC");
    }

    #[test]
    fn decode_clips_hostile_metadata_before_state_construction() {
        use crate::model::MAX_FIELD_BYTES;

        let hostile = format!(
            "\u{202e}\u{200b}start\rline\nnext\u{1b}{}",
            "artist".repeat(MAX_FIELD_BYTES)
        );
        let line = escaped_record([
            "spotify",
            "Playing",
            hostile.as_str(),
            hostile.as_str(),
            hostile.as_str(),
            "1",
            "0",
            "false",
            "None",
            "0.5",
            "",
            "",
            "",
        ]);
        let state = parse_line(&line).unwrap();
        for field in [&state.title, &state.artist, &state.album] {
            assert!(field.len() <= MAX_FIELD_BYTES);
            assert!(field.is_char_boundary(field.len()));
        }
        assert!(state.title.starts_with('\u{202e}'));
        assert!(state.title.contains('\u{200b}'));
        assert!(state.title.contains('\r'));
        assert!(state.title.contains('\n'));
        assert!(state.title.contains('\u{1b}'));
    }

    #[test]
    fn rejects_malformed_markup_entities() {
        let fields = [
            "spotify",
            "Playing",
            "Title &bogus;",
            "Artist",
            "Album",
            "1",
            "0",
            "false",
            "None",
            "0.5",
            "",
            "",
            "",
        ];
        let line = encoded_record(fields);
        assert!(
            matches!(parse_line(&line), Err(MediaError::Backend(message)) if message == "malformed playerctl metadata escape")
        );

        let fields = [
            "spotify",
            "Playing",
            "Title & no-semicolon",
            "Artist",
            "Album",
            "1",
            "0",
            "false",
            "None",
            "0.5",
            "",
            "",
            "",
        ];
        let line = encoded_record(fields);
        assert!(
            matches!(parse_line(&line), Err(MediaError::Backend(message)) if message == "malformed playerctl metadata escape")
        );

        let fields = [
            "spotify",
            "Playing",
            "Title &#x+1f;",
            "Artist",
            "Album",
            "1",
            "0",
            "false",
            "None",
            "0.5",
            "",
            "",
            "",
        ];
        let line = encoded_record(fields);
        assert!(
            matches!(parse_line(&line), Err(MediaError::Backend(message)) if message == "malformed playerctl metadata escape")
        );
    }

    #[test]
    fn format_markup_escapes_every_field() {
        assert_eq!(FORMAT.matches("markup_escape(").count(), FIELDS);
    }

    #[test]
    fn unknown_loop_status_stays_unknown() {
        let line = escaped_record([
            "spotify", "Playing", "Title", "Artist", "Album", "1", "0", "false", "weird", "0.5",
            "", "", "",
        ]);
        assert_eq!(parse_line(&line).unwrap().loop_mode, None);
    }

    #[test]
    fn nan_volume_is_unknown() {
        let line = "spotify\u{1f}Playing\u{1f}Title\u{1f}Artist\u{1f}Album\u{1f}1000000\u{1f}0\u{1f}true\u{1f}None\u{1f}nan\u{1f}art\u{1f}url\u{1f}track-id";
        let state = parse_line(line).unwrap();
        assert_eq!(state.volume, None);
    }

    #[test]
    fn tolerates_blank_fields() {
        // A player that exposes only status + title.
        let line = "mpv\u{1f}Paused\u{1f}Some Song\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}";
        let s = parse_line(line).unwrap();
        assert_eq!(s.player, "mpv");
        assert_eq!(s.state, PlaybackState::Paused);
        assert_eq!(s.title, "Some Song");
        assert_eq!(s.artist, "");
        assert_eq!(s.length, None);
        assert_eq!(s.shuffle, None);
        assert_eq!(s.loop_mode, None);
        assert_eq!(s.volume, None);
    }

    #[test]
    fn rejects_wrong_field_counts_and_delimiter_collisions() {
        let valid = "spotify\u{1f}Playing\u{1f}Title\u{1f}Artist\u{1f}Album\u{1f}1000000\u{1f}0\u{1f}true\u{1f}None\u{1f}0.8\u{1f}art\u{1f}url\u{1f}track-id";
        assert!(parse_line(valid).is_ok());

        let fields: Vec<&str> = valid.split(SEP).collect();
        let twelve_fields = fields[..12].join(&SEP.to_string());
        assert!(parse_line(&twelve_fields).is_err());
        let fourteen_fields = format!("{valid}{SEP}extra");
        assert!(parse_line(&fourteen_fields).is_err());

        // A raw separator in playerctl output violates the escaped framing protocol.
        let colliding_title = valid.replacen("Title", "Title\u{1f}Injected", 1);
        assert!(parse_line(&colliding_title).is_err());
    }

    #[test]
    fn volume_step_arg_format() {
        assert_eq!(format!("{:.3}{}", 0.05f64.abs(), "+"), "0.050+");
        assert_eq!(format!("{:.3}{}", (-0.05f64).abs(), "-"), "0.050-");
    }

    #[test]
    fn classifies_playerctl_failures_without_hiding_provider_errors() {
        assert_eq!(classify_failure(b"No players found"), MediaError::NoPlayer);
        assert_eq!(
            classify_failure(b"Cannot play: not supported\n"),
            MediaError::Backend("Cannot play: not supported".into())
        );
        let long = vec![b'x'; 300];
        assert!(
            matches!(classify_failure(&long), MediaError::Backend(message) if message.len() <= 200)
        );
        assert!(matches!(
            classify_failure(b"bad\x1b[31merror"),
            MediaError::Backend(message) if !message.chars().any(char::is_control)
        ));
    }

    #[tokio::test]
    async fn playlist_methods_are_unsupported() {
        let cli = MprisCli::new(vec![]);
        assert!(matches!(
            cli.playlists().await,
            Err(MediaError::Unsupported(_))
        ));
        assert!(matches!(
            cli.activate_playlist("x").await,
            Err(MediaError::Unsupported(_))
        ));
    }

    #[test]
    fn decode_budget_oversized_record_admits_within_the_state_ceiling() {
        use crate::budget::{MAX_STATE_BYTES, state_bytes};
        use crate::model::MAX_FIELD_BYTES;

        let big = "a".repeat(MAX_FIELD_BYTES * 3);
        let art = "u".repeat(MAX_FIELD_BYTES + 1);
        let record = escaped_record([
            big.as_str(),
            "Playing",
            big.as_str(),
            big.as_str(),
            big.as_str(),
            "248000000",
            "1000000",
            "true",
            "Playlist",
            "0.80",
            art.as_str(),
            "file:///m/clip.mp4",
            "track-1",
        ]);
        let parsed = parse_line(&record).expect("an oversized record still decodes");
        let admitted = parsed.admitted();

        assert_eq!(admitted.player.len(), MAX_FIELD_BYTES);
        assert_eq!(admitted.title.len(), MAX_FIELD_BYTES);
        assert_eq!(admitted.artist.len(), MAX_FIELD_BYTES);
        assert_eq!(admitted.album.len(), MAX_FIELD_BYTES);
        assert!(admitted.art_url.is_none());
        assert_eq!(admitted.track_id.as_deref(), Some("track-1"));
        assert_eq!(admitted.kind, MediaKind::Video);
        assert!(state_bytes(&admitted) <= MAX_STATE_BYTES);
    }

    #[test]
    fn decode_budget_opaque_ids_are_dropped_never_truncated() {
        use crate::model::MAX_ID_BYTES;

        let id = "t".repeat(MAX_ID_BYTES);
        let exact_record = escaped_record([
            "spotify",
            "Playing",
            "Title",
            "Artist",
            "Album",
            "1",
            "0",
            "false",
            "None",
            "0.5",
            "",
            "",
            id.as_str(),
        ]);
        let parsed_exact = parse_line(&exact_record).expect("the exact-limit id record decodes");
        assert_eq!(
            parsed_exact.track_id.as_deref().map(str::len),
            Some(MAX_ID_BYTES)
        );
        let exact = parsed_exact.admitted();
        assert_eq!(exact.track_id.as_deref(), Some(id.as_str()));
        assert_eq!(exact.track_id.as_deref().map(str::len), Some(MAX_ID_BYTES));

        let too_long_id = "t".repeat(MAX_ID_BYTES + 1);
        let too_long_record = escaped_record([
            "spotify",
            "Playing",
            "Title",
            "Artist",
            "Album",
            "1",
            "0",
            "false",
            "None",
            "0.5",
            "",
            "",
            too_long_id.as_str(),
        ]);
        let parsed_too_long =
            parse_line(&too_long_record).expect("the over-limit id record decodes");
        assert!(parsed_too_long.track_id.is_none());
        let too_long = parsed_too_long.admitted();
        assert!(too_long.track_id.is_none());

        let control_id = format!("a{}b", '\u{7}');
        let control_record = escaped_record([
            "spotify",
            "Playing",
            "Title",
            "Artist",
            "Album",
            "1",
            "0",
            "false",
            "None",
            "0.5",
            "",
            "",
            control_id.as_str(),
        ]);
        let control = parse_line(&control_record)
            .expect("the control-character id record decodes")
            .admitted();
        assert!(control.track_id.is_none());
    }

    #[test]
    fn rejects_edge_control_whitespace_in_artwork_url_and_track_id() {
        let mut fields = [
            "spotify",
            "Playing",
            "Title",
            "Artist",
            "Album",
            "1",
            "0",
            "false",
            "None",
            "0.5",
            "\tart-url",
            "",
            "track-id",
        ];
        let leading_tab_art = parse_line(&escaped_record(fields)).unwrap();
        assert!(leading_tab_art.art_url.is_none());

        fields[10] = "art-url";
        fields[12] = "track-id\t";
        let trailing_tab_id = parse_line(&escaped_record(fields)).unwrap();
        assert!(trailing_tab_id.track_id.is_none());
    }

    #[test]
    fn player_list_decode_deduplicates_a_duplicate_source_flood() {
        let flood = "spotify\n".repeat(100_000);
        assert_eq!(parse_players(flood.as_bytes()), vec!["spotify"]);
    }
}
