//! The seat-local native now-playing surface.

#[derive(Clone, Debug, Default)]
pub struct MediaPanelState {
    pub snapshot: Option<thegn_media::MediaSnapshot>,
    pub error: Option<String>,
    pub loading: bool,
}
