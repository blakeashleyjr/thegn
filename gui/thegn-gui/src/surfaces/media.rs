//! The seat-local native now-playing surface.
//!
//! `thegn-media` is a native-only dependency (OS player integration has no
//! meaning in a browser), so the types the app, the views and the shell's
//! events share are the GUI's own plain data. The native shell converts
//! `thegn_media`'s snapshot into them at the edge (`From` below); the
//! browser build never names the crate.

use std::time::Duration;

/// What the playing backend can do, as far as the panel lists it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaCapabilities {
    pub shuffle: bool,
    pub loop_mode: bool,
    pub volume: bool,
    pub seek: bool,
    pub chapters: bool,
    pub fullscreen: bool,
}

impl MediaCapabilities {
    /// The names of the controls the backend offers, in panel order.
    pub fn labels(self) -> Vec<&'static str> {
        [
            ("shuffle", self.shuffle),
            ("repeat", self.loop_mode),
            ("volume", self.volume),
            ("seek", self.seek),
            ("chapters", self.chapters),
            ("fullscreen", self.fullscreen),
        ]
        .into_iter()
        .filter_map(|(name, enabled)| enabled.then_some(name))
        .collect()
    }
}

/// One player's now-playing facts, ready to draw.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaSnapshot {
    /// Which player this is (a bus-name tail such as "spotify").
    pub player: String,
    /// "Artist — Title" (falls back to the title, artist or player).
    pub now_playing: String,
    pub album: String,
    /// The playback state's name ("Playing", "Paused", "Stopped").
    pub state: String,
    pub position: Option<Duration>,
    pub length: Option<Duration>,
    pub caps: MediaCapabilities,
}

#[cfg(not(target_arch = "wasm32"))]
impl From<&thegn_media::MediaSnapshot> for MediaSnapshot {
    fn from(snapshot: &thegn_media::MediaSnapshot) -> Self {
        let (state, caps) = (&snapshot.state, snapshot.caps);
        Self {
            player: state.player.clone(),
            now_playing: state.now_playing(),
            album: state.album.clone(),
            state: format!("{:?}", state.state),
            position: state.position,
            length: state.length,
            caps: MediaCapabilities {
                shuffle: caps.shuffle,
                loop_mode: caps.loop_mode,
                volume: caps.volume,
                seek: caps.seek,
                chapters: caps.chapters,
                fullscreen: caps.fullscreen,
            },
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MediaPanelState {
    pub snapshot: Option<MediaSnapshot>,
    pub error: Option<String>,
    pub loading: bool,
}
