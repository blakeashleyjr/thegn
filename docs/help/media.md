---
id: media
title: Media
order: 12
contexts: [panel:media]
actions:
  [
    media-play-pause,
    media-next,
    media-previous,
    media-shuffle-toggle,
    media-loop-cycle,
    media-volume-up,
    media-volume-down,
    media-seek-forward,
    media-seek-back,
    media-open-panel,
    media-chapter-next,
    media-chapter-prev,
    media-fullscreen,
    media-select-playlist,
    media-select-player,
  ]
---

# Media

The optional `[media]` feature: now-playing and transport control for a
local player, without leaving the compositor. Hidden unless
`[media] enabled = true`.

- The status bar shows a now-playing badge; the [[panel]]'s **system →
  media** section is the canonical docked view. `Alt-m`, `media-open-panel`,
  or a media-badge click focuses it. Normal shows the current track and
  transport; Half adds the player/source list and detail; Full adds the queue
  and optional artwork. `j`/`k` select rows, `↵` selects a source or queue
  item, and painted transport controls use the same operations as the
  keyboard actions.
- In the section, `space` toggles play/pause, `n`/`p` skip, `s` shuffles, and
  `L` cycles repeat. `+`/`-` adjust volume, `[`/`]` skip chapters, `←`/`→`
  seek, and `f` toggles fullscreen. Existing `media-*` actions remain
  palette-runnable and bindable; no new action IDs were added.
- Transport actions cover the usual surface — play/pause, next/previous,
  chapter skip, seek, volume, shuffle, loop, fullscreen — plus playlist
  and player pickers. All are palette-runnable, bindable in `[keybinds]`,
  and live under the `Alt-m` chord prefix by default.
- A corner video pin (`mpv --vo=tct`) pairs well with this — see
  [[drawer-and-corner]].
- If listing playlists or players fails, the picker reports the error in the
  status line; an empty list means there is nothing to pick.
- A player with more than 100 playlists opens the picker with the first 100,
  and the status line says how many more were not shown.
- With more than 64 players the player picker lists the first 64, and the
  status line says more were not shown; the Media section shows
  "+more sources not shown".
- A control or playlist pick is skipped with “Media operation skipped because
  the player changed” if the selected player went away, another process took
  over its MPRIS name, or (for a playlist) a different player is current than
  the one the picker listed. Changing media configuration or player selection
  cancels waiting controls from before the change.
- If the player's state cannot be read before a control, the control is not
  sent and the status line says “Media operation needs the player's current
  state”. A read that does not answer within two seconds reports “Media
  operation timed out”. A control that was sent is not reported as timed out
  because a read after it was slow.
- Under `backend = "auto"`, MPD is used only when you configured an endpoint
  (`[media.mpd] socket` or `MPD_HOST`); the default `127.0.0.1:6600` is not
  probed. Set `backend = "mpd"` to use it.
- With MPD, a control whose command is missing from the set advertised when
  the backend connected is not sent, and reports “This player does not support
  that control”. A control that is sent and then rejected by the server (for
  example, by a permission ACK on a fresh connection) reports “Media operation
  failed”.
- If the native MPRIS route cannot connect or read a player, the playerctl
  command-line backend is used when available. It offers shuffle, repeat and
  volume only when reported by the player, and seek only with a reported track
  length; an unsupported control reports “This player does not support that
  control”.
- MPRIS advertises controls from the selected player's reported properties.
  Missing or unreadable state is never guessed for a relative-volume or
  fullscreen toggle. A missing TrackList is unsupported; an empty TrackList is
  shown as an empty queue, and a failed queue read is reported as unavailable.
- When reading the player fails, the last track stays visible with a dim
  `stale` marker for up to three poll periods or ten seconds, whichever is
  longer; the status-bar badge turns amber and says `stale` for the same period.
  After that the section shows “provider unavailable” instead of “no player”.
- If the up-next queue cannot be read, the Media section shows “queue
  unavailable” rather than an empty queue at full panel width when the provider
  supports a queue. At half or full panel width, if listing players fails, the
  section keeps the last player list and adds “sources may be stale” (or
  “sources unavailable” when it had none); the next successful listing clears
  it.

## Backends by platform

`backend = "auto"` picks per operating system:

- **Linux** combines every source it can reach and shows the one that is
  playing: MPRIS (or `playerctl`), MPD when an endpoint is configured and
  answers, and mpv when its socket exists.
- **Windows** uses SMTC.
- **macOS** uses the MediaRemote adapter when it is installed
  (`mediaremote-adapter` on `PATH`, or `$THEGN_MEDIAREMOTE_ADAPTER`), otherwise
  AppleScript.

Every backend has play/pause, next and previous. The last two columns list what
else it offers and which `[media]` keys it reads.

| Backend       | Runs on           | Used by `auto`                         | Other controls                                                            | Keys it reads                                    |
| ------------- | ----------------- | -------------------------------------- | ------------------------------------------------------------------------- | ------------------------------------------------ |
| `mpris`       | Linux             | always                                 | shuffle, repeat, volume, seek, fullscreen, queue, playlists (as reported) | `players_priority`                               |
| `playerctl`   | Linux             | when native MPRIS cannot read a player | shuffle, repeat, volume, seek (as reported)                               | `players_priority`, `poll_interval_secs`         |
| `mpd`         | all               | Linux, with a configured endpoint      | shuffle, repeat, volume, seek, queue, playlists (as the server permits)   | `mpd.socket`, `mpd.password`                     |
| `mpv`         | Linux, macOS      | Linux, when the socket exists          | repeat, volume, seek, queue, chapters, fullscreen                         | `mpv.socket`; `poll_interval_secs` until it runs |
| `smtc`        | Windows           | always                                 | shuffle, repeat, seek (as the app enables them)                           | `players_priority`                               |
| MediaRemote   | macOS, via `auto` | when the adapter is installed          | none                                                                      | none                                             |
| `applescript` | macOS             | without the MediaRemote adapter        | shuffle, repeat, volume, seek                                             | `poll_interval_secs`                             |

`playerctl` and MediaRemote are not `backend` values: `mpris` and `auto` choose
them. When `auto` combines several Linux sources, `players_priority` also
chooses between them (`mpd` and `mpv` are the names of those two).

- **mpv must be running first under `auto`.** `auto` adds mpv only if
  `[media.mpv] socket` exists at the moment the backend is resolved. An mpv
  started later is noticed at the next resolve: a `[media]` change, a player
  pick, or a restart. Start mpv with `--input-ipc-server=<socket>` before thegn,
  or set `backend = "mpv"`, which waits for the socket.
- A backend that reports changes itself (everything except `playerctl` and
  AppleScript) is not polled while a track is shown. The position in the Media
  section then updates on a change such as a pause, seek or new track, and
  otherwise about every 30 seconds.
- Picking an MPD playlist adds its songs to the end of the queue and plays the
  first of them; the songs already queued stay.
- On Windows the player picker lists every app with an open media session.
  `players_priority` matches app ids without regard to case, so `spotify`
  matches `Spotify.exe`; with no match, the app that owns the system media
  session is used.

Spotify remains a reserved backend kind: the supported desktop route is the
existing MPRIS integration (or SMTC/AppleScript on their platforms), with no
OAuth, credentials, network client, or interactive Spotify-player adapter.
On macOS, Spotify through AppleScript does not support single-track repeat;
that mode is refused as unsupported rather than repeating the playlist. Music
supports all three repeat modes.
Visualization is intentionally absent because providers do not expose level
samples; a synthetic meter would be misleading and add idle wake/process cost.

Provider data limits are the same for every backend and apply as data
arrives, before anything is stored or drawn:

- Each text field (title, artist, album, player name) keeps at most 4096 bytes,
  cut between characters. A longer artwork URL, or one with a control
  character, is dropped.
- A label shows at most 256 characters and ends in `...` when visible text
  was cut. At most 30 combining accent marks are kept after one character.
  Invisible formatting characters (zero-width, bidi, tag characters) are
  removed; when that leaves the title and artist empty, the badge shows the
  player name instead.
- An MPD tag with bytes that are not valid UTF-8 shows those bytes as `�`
  instead of failing the whole update.
- A track, queue or playlist id over 1024 bytes, or one with a control
  character, is rejected rather than shortened; a queue or playlist row
  with such an id is left out.
- The queue keeps at most 500 queue rows, the playlist picker 100 playlists
  and the player list 64 players; each says when more were not shown.

See the [[config-reference]] `[media]` section for player selection and
options.
