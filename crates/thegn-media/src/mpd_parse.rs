//! Pure MPD-protocol decoders — folding `status` + `currentsong` key/value pairs
//! onto the shared [`MediaState`]. Split out of [`crate::mpd`] so it unit-tests on
//! every platform without a running daemon (mirrors `smtc_decode`/
//! `applescript_parse`). No I/O, no tokio.

use std::time::Duration;

use crate::model::{
    LoopMode, MAX_FIELD_BYTES, MediaKind, MediaState, PlaybackState, Playlist, QueueItem,
};

/// The `key: value` rows of one MPD response, stored in a single text buffer
/// with one offset record per row, so collecting a reply costs no per-row
/// string allocations (a tag-heavy `currentsong` used to pay three).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pairs {
    text: String,
    rows: Vec<Row>,
}

/// One row in a [`Pairs`] buffer: the key is `text[start..mid]`, the value
/// `text[mid..end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    start: usize,
    mid: usize,
    end: usize,
}

impl Pairs {
    /// Append one row, copying both halves into the shared buffer.
    pub fn push(&mut self, key: &str, value: &str) {
        let start = self.text.len();
        self.text.push_str(key);
        let mid = self.text.len();
        self.text.push_str(value);
        let end = self.text.len();
        self.rows.push(Row { start, mid, end });
    }

    /// Number of rows collected.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// The rows in wire order, borrowed from the shared buffer.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.rows
            .iter()
            .map(|row| (&self.text[row.start..row.mid], &self.text[row.mid..row.end]))
    }
}

/// Split one MPD response line into a borrowed `(key, value)` pair on the
/// first `:`. Returns `None` for status lines (`OK`, `ACK …`) or anything
/// without a colon. Nothing is allocated: both halves point into `line`.
pub fn parse_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line == "OK" || line.starts_with("OK ") || line.starts_with("ACK") {
        return None;
    }
    let (k, v) = line.split_once(':')?;
    Some((k.trim(), v.trim_start()))
}

/// The value for `key` (exact match; MPD keys have fixed casing), if present.
pub fn field<'a>(pairs: &'a Pairs, key: &str) -> Option<&'a str> {
    pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
}

/// MPD `state` (`play`/`pause`/`stop`) → [`PlaybackState`].
pub fn parse_state(s: &str) -> PlaybackState {
    match s.trim().to_ascii_lowercase().as_str() {
        "play" => PlaybackState::Playing,
        "pause" => PlaybackState::Paused,
        _ => PlaybackState::Stopped,
    }
}

/// MPD repeat/single flags → [`LoopMode`]: `repeat` with `single` means
/// repeat-one, `repeat` alone means repeat-all; `single` without `repeat`
/// stops after one song and is not a repeat mode.
pub fn parse_loop(repeat: bool, single: bool) -> LoopMode {
    match (repeat, single) {
        (true, true) => LoopMode::Track,
        (true, false) => LoopMode::Playlist,
        _ => LoopMode::None,
    }
}

/// Parse an MPD boolean flag (`"0"`/`"1"`).
fn parse_flag(value: &str) -> Option<bool> {
    match value.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Parse a float-seconds value (`elapsed`, `duration`) into a `Duration`.
fn parse_secs(value: &str) -> Option<Duration> {
    let s: f64 = value.trim().parse().ok()?;
    if s.is_finite() && s >= 0.0 {
        Duration::try_from_secs_f64(s).ok()
    } else {
        None
    }
}

/// Copy a display field, truncating to `MAX_FIELD_BYTES` at a UTF-8 boundary.
fn bounded_field(value: &str) -> String {
    if value.len() <= MAX_FIELD_BYTES {
        return value.to_string();
    }
    let mut boundary = MAX_FIELD_BYTES;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value[..boundary].to_string()
}

/// Fold an MPD `status` + `currentsong` response into a [`MediaState`]. Pure so
/// the wire format is fully unit-tested without a daemon.
pub fn to_state(status: &Pairs, song: &Pairs) -> MediaState {
    // Collect each needed status field in one first-wins pass.
    let mut state_raw = None;
    let mut status_duration = None;
    let mut elapsed = None;
    let mut volume_raw = None;
    let mut random = None;
    let mut repeat = None;
    let mut single = None;
    let mut songid = None;
    for (k, v) in status.iter() {
        let slot = match k {
            "state" => &mut state_raw,
            "duration" => &mut status_duration,
            "elapsed" => &mut elapsed,
            "volume" => &mut volume_raw,
            "random" => &mut random,
            "repeat" => &mut repeat,
            "single" => &mut single,
            "songid" => &mut songid,
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some(v);
        }
    }

    let state = parse_state(state_raw.unwrap_or("stop"));
    let position = elapsed.and_then(parse_secs);

    // MPD volume is `0..=100`, or `-1` when it has no mixer.
    let volume = volume_raw
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&v| v >= 0)
        .map(|v| v.clamp(0, 100) as u8);

    let shuffle = random.and_then(parse_flag);
    let loop_mode = match (repeat.and_then(parse_flag), single.and_then(parse_flag)) {
        (Some(repeat), Some(single)) => Some(parse_loop(repeat, single)),
        _ => None,
    };

    // Collect each needed song field in one first-wins pass.
    let mut title_raw = None;
    let mut artist_raw = None;
    let mut album_artist_raw = None;
    let mut album_raw = None;
    let mut file = None;
    let mut song_duration = None;
    let mut time_raw = None;
    for (k, v) in song.iter() {
        let slot = match k {
            "Title" => &mut title_raw,
            "Artist" => &mut artist_raw,
            "AlbumArtist" => &mut album_artist_raw,
            "Album" => &mut album_raw,
            "file" => &mut file,
            "duration" => &mut song_duration,
            "Time" => &mut time_raw,
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some(v);
        }
    }

    let title = bounded_field(title_raw.unwrap_or_default());
    let artist = bounded_field(artist_raw.or(album_artist_raw).unwrap_or_default());
    let album = bounded_field(album_raw.unwrap_or_default());

    // Length: prefer `status.duration` (float), fall back to the song's float
    // `duration`, then integer `Time`.
    let length = status_duration
        .and_then(parse_secs)
        .or_else(|| song_duration.and_then(parse_secs))
        .or_else(|| {
            time_raw
                .and_then(|t| t.trim().parse::<u64>().ok())
                .map(Duration::from_secs)
        });

    // MPD is audio in practice; classify off the file extension, defaulting audio.
    let kind = match MediaKind::from_hints("mpd", None, file) {
        MediaKind::Video => MediaKind::Video,
        _ => MediaKind::Audio,
    };

    MediaState {
        player: "mpd".to_string(),
        title,
        artist,
        album,
        state,
        position,
        length,
        shuffle,
        loop_mode,
        volume,
        can_go_next: true,
        can_go_previous: true,
        art_url: None, // readpicture/albumart deferred
        kind,
        can_seek: true,
        track_id: songid.map(str::to_string),
    }
}

/// The tags of one queued song that a queue row shows.
#[derive(Default)]
struct Song<'a> {
    file: &'a str,
    id: Option<&'a str>,
    title: Option<&'a str>,
    name: Option<&'a str>,
    artist: Option<&'a str>,
    album_artist: Option<&'a str>,
    duration: Option<Duration>,
}

impl Song<'_> {
    /// A row needs a numeric song id to be playable; without one it is dropped.
    fn into_row(self, current: Option<&str>) -> Option<QueueItem> {
        let id = self.id?;
        id.parse::<u32>().ok()?;
        let title = self
            .title
            .or(self.name)
            .unwrap_or_else(|| self.file.rsplit('/').next().unwrap_or(self.file));
        Some(QueueItem {
            id: id.to_string(),
            title: bounded_field(title),
            artist: bounded_field(self.artist.or(self.album_artist).unwrap_or_default()),
            duration: self.duration,
            is_current: current == Some(id),
        })
    }
}

/// Decode a `playlistinfo` reply. Each song starts at its `file` row; repeated
/// tags keep the first value. `current` is the playing song's id.
pub fn queue_rows(pairs: &Pairs, current: Option<&str>) -> Vec<QueueItem> {
    let mut rows = Vec::new();
    let mut song: Option<Song<'_>> = None;
    for (key, value) in pairs.iter() {
        if key == "file" {
            rows.extend(song.take().and_then(|song| song.into_row(current)));
            song = Some(Song {
                file: value,
                ..Song::default()
            });
            continue;
        }
        let Some(song) = song.as_mut() else { continue };
        let slot = match key {
            "Id" => &mut song.id,
            "Title" => &mut song.title,
            "Name" => &mut song.name,
            "Artist" => &mut song.artist,
            "AlbumArtist" => &mut song.album_artist,
            // `duration` is the precise form of the integer `Time`.
            "duration" => {
                song.duration = parse_secs(value).or(song.duration);
                continue;
            }
            "Time" => {
                song.duration = song.duration.or_else(|| parse_secs(value));
                continue;
            }
            _ => continue,
        };
        slot.get_or_insert(value);
    }
    rows.extend(song.and_then(|song| song.into_row(current)));
    rows
}

/// Decode a `listplaylists` reply; a stored playlist's name is also its id.
pub fn playlist_rows(pairs: &Pairs) -> Vec<Playlist> {
    pairs
        .iter()
        .filter(|(key, _)| *key == "playlist")
        .map(|(_, name)| Playlist {
            id: name.to_string(),
            name: bounded_field(name),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(lines: &[&str]) -> Pairs {
        let mut out = Pairs::default();
        for (key, value) in lines.iter().filter_map(|l| parse_line(l)) {
            out.push(key, value);
        }
        out
    }

    #[test]
    fn queue_rows_split_songs_and_fall_back_for_missing_tags() {
        let rows = queue_rows(
            &pairs(&[
                "file: a/one.flac",
                "Artist: First",
                "Artist: Second",
                "Title: One",
                "Time: 61",
                "duration: 60.5",
                "Id: 7",
                "file: b/two.mp3",
                "AlbumArtist: Band",
                "Time: 30",
                "Id: 8",
                "file: http://radio.example/live",
                "Name: Radio",
                "Id: 9",
                "file: no-id.mp3",
                "file: bad-id.mp3",
                "Id: 1 2",
            ]),
            Some("8"),
        );
        let view: Vec<_> = rows
            .iter()
            .map(|r| (&*r.id, &*r.title, &*r.artist, r.duration, r.is_current))
            .collect();
        assert_eq!(
            view,
            [
                (
                    "7",
                    "One",
                    "First",
                    Some(Duration::from_millis(60_500)),
                    false
                ),
                ("8", "two.mp3", "Band", Some(Duration::from_secs(30)), true),
                ("9", "Radio", "", None, false),
            ]
        );
        assert!(queue_rows(&Pairs::default(), None).is_empty());
    }

    #[test]
    fn parse_line_splits_and_skips_status() {
        assert_eq!(
            parse_line("Title: Ezio's Family"),
            Some(("Title", "Ezio's Family"))
        );
        // Values may themselves contain colons (file paths, URLs).
        assert_eq!(
            parse_line("file: http://host:8000/stream"),
            Some(("file", "http://host:8000/stream"))
        );
        assert_eq!(parse_line("OK"), None);
        assert_eq!(parse_line("OK MPD 0.24.0"), None);
        assert_eq!(parse_line("ACK [50@0] {play} No such song"), None);
    }

    #[test]
    fn parse_line_borrows_both_halves_from_the_line() {
        // THE-3844: the parse must not copy; both halves are slices of the
        // caller's line buffer (trimmed the same way as before).
        let line = String::from(" Title :  Ezio's Family\r\n");
        let (key, value) = parse_line(&line).unwrap();
        assert_eq!((key, value), ("Title", "Ezio's Family"));
        let span = line.as_bytes().as_ptr_range();
        for part in [key, value] {
            let part = part.as_bytes().as_ptr_range();
            assert!(span.start <= part.start && part.end <= span.end);
        }
        // An empty value is still a row, as before.
        assert_eq!(parse_line("Comment:"), Some(("Comment", "")));
    }

    #[test]
    fn pairs_keep_every_row_in_one_shared_buffer() {
        // THE-3844: rows are offsets into one text buffer, not a key and a
        // value `String` each.
        let mut rows = Pairs::default();
        rows.push("Title", "a: b");
        rows.push("Comment", "");
        rows.push("Title", "second");
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows.iter().collect::<Vec<_>>(),
            [("Title", "a: b"), ("Comment", ""), ("Title", "second")]
        );
        // First match wins, exactly like the old slice scan.
        assert_eq!(field(&rows, "Title"), Some("a: b"));
        assert_eq!(field(&rows, "Comment"), Some(""));
        assert_eq!(field(&rows, "title"), None);
        let span = rows.text.as_bytes().as_ptr_range();
        for (key, value) in rows.iter() {
            for part in [key, value] {
                let part = part.as_bytes().as_ptr_range();
                assert!(span.start <= part.start && part.end <= span.end);
            }
        }
        assert_eq!(rows.text, "Titlea: bCommentTitlesecond");
    }

    #[test]
    fn folds_status_and_song() {
        let status = pairs(&[
            "volume: 80",
            "repeat: 0",
            "random: 1",
            "single: 0",
            "state: play",
            "songid: 12",
            "elapsed: 12.500",
            "duration: 248.000",
        ]);
        let song = pairs(&[
            "file: music/ezio.flac",
            "Title: Ezio's Family",
            "Artist: Jesper Kyd",
            "Album: Assassin's Creed 2",
            "Time: 248",
        ]);
        let s = to_state(&status, &song);
        assert_eq!(s.player, "mpd");
        assert_eq!(s.title, "Ezio's Family");
        assert_eq!(s.artist, "Jesper Kyd");
        assert_eq!(s.album, "Assassin's Creed 2");
        assert_eq!(s.state, PlaybackState::Playing);
        assert_eq!(s.position, Some(Duration::from_secs_f64(12.5)));
        assert_eq!(s.length, Some(Duration::from_secs_f64(248.0)));
        assert_eq!(s.volume, Some(80));
        assert_eq!(s.shuffle, Some(true));
        assert_eq!(s.loop_mode, Some(LoopMode::None));
        assert_eq!(s.kind, MediaKind::Audio);
        assert!(s.can_seek);
    }

    #[test]
    fn no_mixer_volume_is_none_and_stopped() {
        let status = pairs(&["volume: -1", "state: stop", "repeat: 1", "single: 1"]);
        let s = to_state(&status, &Pairs::default());
        assert_eq!(s.volume, None);
        assert_eq!(s.state, PlaybackState::Stopped);
        // repeat with single → repeat-one.
        assert_eq!(s.loop_mode, Some(LoopMode::Track));
        assert!(!s.state.is_active());
    }

    #[test]
    fn time_fallback_when_no_float_duration() {
        let status = pairs(&["state: pause"]);
        let song = pairs(&["Title: X", "Time: 200"]);
        let s = to_state(&status, &song);
        assert_eq!(s.length, Some(Duration::from_secs(200)));
        assert_eq!(s.state, PlaybackState::Paused);
    }

    #[test]
    fn oversized_finite_times_are_unknown_without_panicking() {
        let status = pairs(&["elapsed: 1e30", "duration: 1e300"]);
        let s = to_state(&status, &Pairs::default());
        assert_eq!(s.position, None);
        assert_eq!(s.length, None);
    }

    #[test]
    fn malformed_or_missing_flags_remain_unknown() {
        let missing = to_state(&pairs(&["state: play"]), &Pairs::default());
        assert_eq!(missing.loop_mode, None);

        let oneshot = to_state(&pairs(&["repeat: 1", "single: oneshot"]), &Pairs::default());
        assert_eq!(oneshot.loop_mode, None);

        let random = to_state(&pairs(&["random: x"]), &Pairs::default());
        assert_eq!(random.shuffle, None);
    }

    #[test]
    fn repeat_one_requires_repeat_enabled() {
        assert_eq!(parse_loop(false, false), LoopMode::None);
        assert_eq!(parse_loop(false, true), LoopMode::None);
        assert_eq!(parse_loop(true, false), LoopMode::Playlist);
        assert_eq!(parse_loop(true, true), LoopMode::Track);

        let status = pairs(&["state: play", "repeat: 0", "single: 1"]);
        assert_eq!(
            to_state(&status, &Pairs::default()).loop_mode,
            Some(LoopMode::None)
        );

        let cases = [
            ("repeat: 0", "single: 0", LoopMode::None),
            ("repeat: 0", "single: 1", LoopMode::None),
            ("repeat: 1", "single: 0", LoopMode::Playlist),
            ("repeat: 1", "single: 1", LoopMode::Track),
        ];
        for (repeat, single, expected) in cases {
            let status = pairs(&["state: play", repeat, single]);
            assert_eq!(to_state(&status, &Pairs::default()).loop_mode, Some(expected));
        }
    }

    #[test]
    fn decode_budget_oversized_fields_admit_within_the_state_ceiling() {
        use crate::budget::{MAX_STATE_BYTES, state_bytes};
        use crate::model::MAX_FIELD_BYTES;

        let big = "a".repeat(MAX_FIELD_BYTES * 3);
        let lines = [
            format!("Title: {big}"),
            format!("Artist: {big}"),
            format!("Album: {big}"),
            "file: http://host/clip.mp4".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let song = pairs(&refs);
        let status = pairs(&["state: play", "songid: 42"]);
        let admitted = to_state(&status, &song).admitted();

        assert_eq!(admitted.title.len(), MAX_FIELD_BYTES);
        assert_eq!(admitted.artist.len(), MAX_FIELD_BYTES);
        assert_eq!(admitted.album.len(), MAX_FIELD_BYTES);
        assert_eq!(admitted.player, "mpd");
        assert_eq!(admitted.track_id.as_deref(), Some("42"));
        assert!(state_bytes(&admitted) <= MAX_STATE_BYTES);
    }

    #[test]
    fn to_state_bounds_display_fields_without_admission() {
        use crate::model::MAX_FIELD_BYTES;

        let crossing = format!(
            "{}é{}",
            "t".repeat(MAX_FIELD_BYTES - 1),
            "x".repeat(MAX_FIELD_BYTES)
        );
        let big = "a".repeat(MAX_FIELD_BYTES * 3);
        let lines = [
            format!("Title: {crossing}"),
            format!("Artist: {big}"),
            format!("Album: {big}"),
            "file: http://host/clip.mp4".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let song = pairs(&refs);
        let status = pairs(&["state: play"]);
        let state = to_state(&status, &song);

        assert_eq!(state.title, "t".repeat(MAX_FIELD_BYTES - 1));
        assert_eq!(state.artist.len(), MAX_FIELD_BYTES);
        assert_eq!(state.album.len(), MAX_FIELD_BYTES);
    }

    #[test]
    fn to_state_first_wins_and_fallbacks_match_single_pass_extraction() {
        let status = pairs(&[
            "state: stop",
            "state: play",
            "volume: 40",
            "volume: 80",
            "random: x",
            "random: 1",
            "repeat: 0",
            "repeat: 1",
            "single: 0",
            "duration: nope",
            "duration: 999",
            "elapsed: 1.5",
            "elapsed: 9",
            "songid: 7",
            "songid: 8",
        ]);
        let song = pairs(&[
            "title: wrong",
            "Title: first",
            "Title: second",
            "Artist: ",
            "Artist: second artist",
            "AlbumArtist: fallback artist",
            "Album: first album",
            "Album: second album",
            "duration: 20",
            "duration: 30",
            "Time: 99",
        ]);
        let state = to_state(&status, &song);

        assert_eq!(state.state, PlaybackState::Stopped);
        assert_eq!(state.volume, Some(40));
        assert_eq!(state.shuffle, None);
        assert_eq!(state.loop_mode, Some(LoopMode::None));
        assert_eq!(state.position, Some(Duration::from_secs_f64(1.5)));
        assert_eq!(state.length, Some(Duration::from_secs(20)));
        assert_eq!(state.title, "first");
        assert_eq!(state.artist, "");
        assert_eq!(state.album, "first album");
        assert_eq!(state.track_id.as_deref(), Some("7"));

        let fallback_song = pairs(&[
            "Title: X",
            "AlbumArtist: Album Artist",
            "duration: nope",
            "duration: 30",
            "Time: 99",
        ]);
        let fallback = to_state(&pairs(&["state: play"]), &fallback_song);
        assert_eq!(fallback.artist, "Album Artist");
        // The first song duration is invalid, so the fallback is integer Time.
        assert_eq!(fallback.length, Some(Duration::from_secs(99)));

        let status_duration = pairs(&["duration: 10.5"]);
        let song_duration = pairs(&["duration: 20", "Time: 99"]);
        let preferred = to_state(&status_duration, &song_duration);
        assert_eq!(preferred.length, Some(Duration::from_secs_f64(10.5)));
    }

    #[test]
    fn decode_budget_oversized_songid_is_dropped_never_truncated() {
        use crate::model::MAX_ID_BYTES;

        let exact_id = "9".repeat(MAX_ID_BYTES);
        let exact_line = format!("songid: {exact_id}");
        let exact_refs = [exact_line.as_str()];
        let exact_status = pairs(&exact_refs);
        let exact = to_state(&exact_status, &Pairs::default()).admitted();
        assert_eq!(exact.track_id.as_deref().map(str::len), Some(MAX_ID_BYTES));
        assert_eq!(exact.track_id.as_deref(), Some(exact_id.as_str()));

        let too_long_id = "9".repeat(MAX_ID_BYTES + 1);
        let too_long_line = format!("songid: {too_long_id}");
        let too_long_refs = [too_long_line.as_str()];
        let too_long_status = pairs(&too_long_refs);
        let too_long = to_state(&too_long_status, &Pairs::default()).admitted();
        assert!(too_long.track_id.is_none());
    }
}
