//! Native MPRIS backend over D-Bus (`zbus`). Implements [`MediaBackend`] against
//! the `org.mpris.MediaPlayer2{,.Player,.Playlists}` interfaces every compliant
//! player exposes, plus a push [`MprisWatch`] built from D-Bus signals so the
//! host updates on change without polling.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::task::Poll;
use std::time::Duration;

use futures::StreamExt;
use futures::future::BoxFuture;
use zbus::message::Type as MsgType;
use zbus::names::InterfaceName;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

use crate::model::{
    LoopMode, MAX_FIELD_BYTES, MAX_PLAYLISTS, MAX_QUEUE_ITEMS, MediaKind, MediaState,
    PlaybackState, Playlist, PlaylistPage, QueueItem, QueuePage,
};
use crate::{MediaBackend, MediaCaps, MediaError, MediaSnapshot, MediaWatch};

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const PLAYLISTS_IFACE: &str = "org.mpris.MediaPlayer2.Playlists";
const TRACKLIST_IFACE: &str = "org.mpris.MediaPlayer2.TrackList";
const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";
static MPRIS_QUEUE_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

type PlayerPropertyRead = (String, Result<HashMap<String, OwnedValue>, MediaError>);

fn first_playlist_failure(seen: &std::sync::Mutex<HashSet<String>>, bus: &str) -> bool {
    let Ok(mut set) = seen.lock() else {
        return false;
    };
    if set.len() >= 64 {
        set.clear();
    }
    set.insert(bus.to_string())
}

/// Playlists is an optional capability: a failed probe hides the playlist
/// affordance but must not fail the whole snapshot.
fn playlists_capability(
    probe: Result<bool, MediaError>,
    warned: &std::sync::Mutex<HashSet<String>>,
    bus: &str,
) -> bool {
    match probe {
        Ok(available) => available,
        Err(error) => {
            if first_playlist_failure(warned, bus) {
                tracing::debug!(target: "thegn::media", bus = %bus, %error, "MPRIS playlist capability probe failed");
            }
            false
        }
    }
}

trait PlaylistTransport: Sync {
    fn get_playlists<'a>(
        &'a self,
        destination: &'a str,
    ) -> BoxFuture<'a, Result<Vec<(String, String)>, MediaError>>;

    fn playlist_count<'a>(
        &'a self,
        destination: &'a str,
    ) -> BoxFuture<'a, Result<Option<u32>, MediaError>>;
}

async fn playlist_page_with_transport<T: PlaylistTransport>(
    transport: &T,
    selection: &(String, String),
) -> Result<PlaylistPage, MediaError> {
    let destination = selection.1.as_str();
    let rows = transport.get_playlists(destination).await?;
    let reported = transport.playlist_count(destination).await?;
    Ok(playlist_page_from(rows, reported))
}

/// The reads that follow player selection in a capability snapshot.
trait SnapshotTransport: Sync {
    fn owner_of<'a>(&'a self, bus: &'a str) -> BoxFuture<'a, Result<String, MediaError>>;

    fn root_props<'a>(
        &'a self,
        owner: &'a str,
    ) -> BoxFuture<'a, Result<HashMap<String, OwnedValue>, MediaError>>;

    fn has_playlists<'a>(&'a self, owner: &'a str) -> BoxFuture<'a, Result<bool, MediaError>>;

    fn has_tracklist<'a>(&'a self, owner: &'a str) -> BoxFuture<'a, Result<bool, MediaError>>;

    fn introspection<'a>(&'a self, owner: &'a str) -> BoxFuture<'a, Result<String, MediaError>>;
}

/// Read the selected player's capabilities and publish the snapshot. An owner
/// change fails it; a failed capability probe only hides that capability.
async fn snapshot_selected_player<T: SnapshotTransport>(
    transport: &T,
    bus: &str,
    owner: String,
    player: &HashMap<String, OwnedValue>,
    playlist_warned: &std::sync::Mutex<HashSet<String>>,
    observed: &std::sync::Mutex<Option<(String, String)>>,
) -> Result<Option<MediaSnapshot>, MediaError> {
    let (root, playlists, tracklist, introspection) = futures::join!(
        transport.root_props(&owner),
        transport.has_playlists(&owner),
        transport.has_tracklist(&owner),
        transport.introspection(&owner)
    );
    if transport.owner_of(bus).await? != owner {
        return Err(MediaError::Stale(
            "selected player owner changed while reading capabilities".into(),
        ));
    }
    let root = match root {
        Ok(props) => Some(props),
        Err(error) => {
            tracing::debug!(target: "thegn::media", bus = %bus, %error, "MPRIS root capabilities unavailable");
            None
        }
    };
    let playlists = playlists_capability(playlists, playlist_warned, bus);
    let introspection = match introspection {
        Ok(xml) => Some(xml),
        Err(error) => {
            tracing::debug!(target: "thegn::media", bus = %bus, %error, "MPRIS property access metadata unavailable");
            None
        }
    };
    let mut state = parse_state(tail(bus), player);
    state.track_id = state
        .track_id
        .take()
        .map(|track_id| bound_track_id(&owner, &track_id));
    let caps = caps_from_props(
        player,
        root.as_ref(),
        playlists,
        tracklist.unwrap_or(false),
        introspection.as_deref(),
    );
    if let Ok(mut observed) = observed.lock() {
        *observed = Some((bus.to_string(), owner));
    }
    tracing::debug!(
        target: "thegn::media",
        bus = %bus, state = ?state.state, title = %state.title, artist = %state.artist,
        "MPRIS snapshot with capabilities",
    );
    Ok(Some(MediaSnapshot { state, caps }))
}

/// A connected MPRIS controller. Holds one session-bus connection; the active
/// player is re-resolved per call so launching/quitting a player is picked up.
pub struct MprisZbus {
    conn: Connection,
    /// Preferred player tails (e.g. `"spotify"`); first match wins.
    priority: Vec<String>,
    /// The bus name we last resolved as active. When two players are on the bus
    /// at once (e.g. mpv + mpd), we *stick* to this one while it stays
    /// playing/paused so the badge doesn't flicker between them on every D-Bus
    /// signal. Interior-mutable because `snapshot`/controls take `&self`.
    last: std::sync::Mutex<Option<String>>,
    /// The owner selected by the most recent successful snapshot. Controls
    /// fail stale if selection or owner changed since that observation.
    observed: std::sync::Mutex<Option<(String, String)>>,
    playlist_warned: std::sync::Mutex<HashSet<String>>,
}

impl MprisZbus {
    /// Accepted for parity with the other backends' opt-in snapshot pinning.
    /// This backend already pins every control to the owner its last snapshot
    /// observed and fails stale when the selection moved (see
    /// `selected_owner`), so there is nothing further to switch on.
    #[must_use]
    pub fn with_pinned_controls(self, _pin: bool) -> Self {
        self
    }

    /// Open the D-Bus **session** bus. `Err` ⇒ the caller falls back to
    /// `playerctl` (or shows nothing).
    pub async fn connect(priority: Vec<String>) -> Result<Self, MediaError> {
        let conn = Connection::session()
            .await
            .map_err(|e| MediaError::Unavailable(format!("session bus: {e}")))?;
        Ok(Self {
            conn,
            priority,
            last: std::sync::Mutex::new(None),
            observed: std::sync::Mutex::new(None),
            playlist_warned: std::sync::Mutex::new(HashSet::new()),
        })
    }

    /// All `org.mpris.MediaPlayer2.*` bus names currently on the bus.
    async fn player_bus_names(&self) -> Result<Vec<String>, MediaError> {
        let dbus = zbus::fdo::DBusProxy::new(&self.conn)
            .await
            .map_err(|e| MediaError::Unavailable(e.to_string()))?;
        let names = dbus
            .list_names()
            .await
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        let mut buses: Vec<String> = names
            .into_iter()
            .map(|n| n.as_str().to_string())
            .filter(|n| n.starts_with(MPRIS_PREFIX))
            .collect();
        // `list_names()` order is arbitrary; sort for a deterministic pick so
        // selection (and the picker list) doesn't drift between calls.
        buses.sort();
        Ok(buses)
    }

    /// The controllable players' short tails (for the picker UI).
    pub async fn list_players(&self) -> Result<Vec<String>, MediaError> {
        Ok(self
            .player_bus_names()
            .await?
            .iter()
            .map(|n| tail(n).to_string())
            .collect())
    }

    /// A `Properties` proxy for one player.
    async fn props_proxy(&self, bus: &str) -> Result<zbus::fdo::PropertiesProxy<'_>, MediaError> {
        zbus::fdo::PropertiesProxy::builder(&self.conn)
            .destination(bus.to_string())
            .map_err(|e| MediaError::Backend(e.to_string()))?
            .path(MPRIS_PATH)
            .map_err(|e| MediaError::Backend(e.to_string()))?
            .build()
            .await
            .map_err(|e| MediaError::Backend(e.to_string()))
    }

    /// All `Player` properties for one player, in one round-trip.
    async fn player_props(&self, bus: &str) -> Result<HashMap<String, OwnedValue>, MediaError> {
        let proxy = self.props_proxy(bus).await?;
        let iface = InterfaceName::try_from(PLAYER_IFACE)
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        proxy
            .get_all(iface)
            .await
            .map_err(|e| MediaError::Backend(e.to_string()))
    }

    /// Read player properties for a mutation, retaining owner-loss errors as stale.
    async fn player_props_for_mutation(
        &self,
        bus: &str,
    ) -> Result<HashMap<String, OwnedValue>, MediaError> {
        let proxy = self.props_proxy(bus).await?;
        let iface = InterfaceName::try_from(PLAYER_IFACE)
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        proxy.get_all(iface).await.map_err(map_mutation_fdo_error)
    }

    /// Resolve and read the selected player once for either snapshot API.
    async fn active_snapshot_data(
        &self,
    ) -> Result<Option<(String, String, HashMap<String, OwnedValue>)>, MediaError> {
        let Some(bus) = self.active_player().await? else {
            tracing::debug!(target: "thegn::media", "MPRIS: no active player on the bus");
            return Ok(None);
        };
        let owner = self.owner_of(&bus).await?;
        let props = self.player_props(&owner).await?;
        if playback_state(&props).is_none() {
            return Err(MediaError::Backend(
                "selected MPRIS player has missing or malformed PlaybackStatus".into(),
            ));
        }
        if self.owner_of(&bus).await? != owner {
            return Err(MediaError::Stale(
                "selected player owner changed while reading its snapshot".into(),
            ));
        }
        Ok(Some((bus, owner, props)))
    }

    async fn root_props(&self, bus: &str) -> Result<HashMap<String, OwnedValue>, MediaError> {
        let proxy = self.props_proxy(bus).await?;
        let iface =
            InterfaceName::try_from(ROOT_IFACE).map_err(|e| MediaError::Backend(e.to_string()))?;
        proxy
            .get_all(iface)
            .await
            .map_err(|e| MediaError::Backend(e.to_string()))
    }

    async fn introspection(&self, bus: &str) -> Result<String, MediaError> {
        let reply = self
            .conn
            .call_method(
                Some(bus),
                MPRIS_PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .map_err(|error| MediaError::Backend(error.to_string()))?;
        reply
            .body()
            .deserialize::<String>()
            .map_err(|error| MediaError::Backend(error.to_string()))
    }

    async fn has_playlists(&self, bus: &str) -> Result<bool, MediaError> {
        let proxy = self.props_proxy(bus).await?;
        let iface = InterfaceName::try_from(PLAYLISTS_IFACE)
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        match proxy.get(iface, "PlaylistCount").await {
            Ok(count) => Ok(u32::try_from(count).is_ok()),
            Err(error) => playlists_probe_error(error),
        }
    }

    async fn has_tracklist(&self, bus: &str) -> Result<bool, MediaError> {
        let proxy = self.props_proxy(bus).await?;
        let iface = InterfaceName::try_from(TRACKLIST_IFACE)
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        proxy
            .get(iface, "Tracks")
            .await
            .map(|tracks| is_tracklist_tracks_value(&tracks))
            .map_err(|error| {
                if is_missing_tracklist_error(&error) {
                    MediaError::Unsupported("TrackList interface is unavailable".into())
                } else {
                    MediaError::Backend(error.to_string())
                }
            })
    }

    /// Resolve which player to control. Reads each present player's state once,
    /// then delegates the choice to the pure `choose_player` function (priority →
    /// sticky-if-active → first-playing → sticky-if-present → first-present) and
    /// records the winner so the next call can stick to it.
    async fn active_player(&self) -> Result<Option<String>, MediaError> {
        let names = self.player_bus_names().await?;
        if names.is_empty() {
            // best-effort: clear the sticky pick; the mutex is only poisoned if a
            // holder panicked, which can't happen (no panic path under the lock).
            if let Ok(mut last) = self.last.lock() {
                *last = None;
            }
            return Ok(None);
        }
        let mut reads = Vec::with_capacity(names.len());
        for n in names {
            let read = match self.owner_of(&n).await {
                Ok(owner) => {
                    let properties = self.player_props(&owner).await;
                    match self.owner_of(&n).await {
                        Ok(current) if current == owner => properties,
                        Ok(_) => Err(MediaError::Stale(
                            "selected player owner changed while reading its state".into(),
                        )),
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };
            reads.push((n, read));
        }
        let candidates = readable_candidates(reads)?;
        let sticky = self.last.lock().ok().and_then(|g| g.clone());
        let chosen = choose_player(&candidates, &self.priority, sticky.as_deref());
        if let Ok(mut last) = self.last.lock() {
            *last = chosen.clone();
        }
        Ok(chosen)
    }

    /// Resolve a well-known MPRIS name to the process that currently owns it.
    async fn owner_of(&self, bus: &str) -> Result<String, MediaError> {
        let name =
            zbus::names::BusName::try_from(bus).map_err(|e| MediaError::Backend(e.to_string()))?;
        let dbus = zbus::fdo::DBusProxy::new(&self.conn)
            .await
            .map_err(|e| MediaError::Unavailable(e.to_string()))?;
        dbus.get_name_owner(name)
            .await
            .map(|owner| owner.as_str().to_string())
            .map_err(|error| {
                if is_owner_gone_fdo_error(&error) {
                    MediaError::Stale(format!("{bus} has no current owner"))
                } else {
                    MediaError::Unavailable(error.to_string())
                }
            })
    }

    /// Select a well-known player and pin this call to its current unique owner.
    async fn selected_owner(&self) -> Result<(String, String), MediaError> {
        let bus = self.active_player().await?.ok_or(MediaError::NoPlayer)?;
        let owner = self.owner_of(&bus).await?;
        if let Some((observed_bus, observed_owner)) =
            self.observed.lock().ok().and_then(|seen| seen.clone())
            && (observed_bus != bus || observed_owner != owner)
        {
            return Err(MediaError::Stale(
                "selected MPRIS player changed since the last snapshot".into(),
            ));
        }
        Ok((bus, owner))
    }

    /// Invoke a no-argument `Player` method (PlayPause / Next / Previous).
    async fn player_call(&self, bus: &str, member: &str) -> Result<(), MediaError> {
        let props = self.player_props_for_mutation(bus).await?;
        if bool_of(&props, "CanControl") != Some(true) {
            return Err(MediaError::Unsupported(
                "player does not permit transport control".into(),
            ));
        }
        let permitted = match member {
            "PlayPause" => match playback_state(&props) {
                Some(PlaybackState::Playing) => bool_of(&props, "CanPause") == Some(true),
                Some(PlaybackState::Paused | PlaybackState::Stopped) => {
                    bool_of(&props, "CanPlay") == Some(true)
                }
                None => {
                    return Err(MediaError::Backend(
                        "PlaybackStatus missing or malformed before PlayPause".into(),
                    ));
                }
            },
            "Next" => bool_of(&props, "CanGoNext") == Some(true),
            "Previous" => bool_of(&props, "CanGoPrevious") == Some(true),
            _ => false,
        };
        if !permitted {
            return Err(MediaError::Unsupported(format!(
                "player does not permit {member}"
            )));
        }
        dispatch_fenced_write(
            self.conn
                .call_method(Some(bus), MPRIS_PATH, Some(PLAYER_IFACE), member, &()),
            map_mutation_method_error,
        )
        .await
        .map(|_| ())
    }

    /// Set a `Player` property.
    async fn player_set(&self, bus: &str, prop: &str, value: Value<'_>) -> Result<(), MediaError> {
        let properties = self.player_props_for_mutation(bus).await?;
        if bool_of(&properties, "CanControl") != Some(true) {
            return Err(MediaError::Unsupported(
                "player does not permit control".into(),
            ));
        }
        let xml = self.introspection(bus).await?;
        if !writable_property(&xml, prop) {
            return Err(MediaError::Unsupported(format!(
                "Player.{prop} is not writable"
            )));
        }
        let proxy = self.props_proxy(bus).await?;
        let iface = InterfaceName::try_from(PLAYER_IFACE)
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        dispatch_fenced_write(
            proxy.set(iface, prop, value),
            map_mutation_fdo_error,
        )
        .await
    }

    /// Build a push watcher over MPRIS-relevant D-Bus signals.
    pub async fn watch(&self) -> Result<MprisWatch, MediaError> {
        // Scope the properties rule to the MPRIS object path — the spec fixes
        // every player at `/org/mpris/MediaPlayer2`. Without it this matches
        // EVERY `PropertiesChanged` on the session bus (e.g. `systemd --user`
        // broadcasting podman unit churn caused by our own container polling),
        // waking the watcher ~20×/5s for a full aggregate re-snapshot each time.
        let props_rule = MatchRule::builder()
            .msg_type(MsgType::Signal)
            .path(MPRIS_PATH)
            .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
            .and_then(|b| b.member("PropertiesChanged"))
            .map_err(|e| MediaError::Backend(e.to_string()))?
            .build();
        let names_rule = MatchRule::builder()
            .msg_type(MsgType::Signal)
            .interface("org.freedesktop.DBus")
            .and_then(|b| b.member("NameOwnerChanged"))
            .and_then(|b| b.arg0ns("org.mpris.MediaPlayer2"))
            .map_err(|e| MediaError::Backend(e.to_string()))?
            .build();
        let tracklist_rule = MatchRule::builder()
            .msg_type(MsgType::Signal)
            .path(MPRIS_PATH)
            .and_then(|builder| builder.interface(TRACKLIST_IFACE))
            .map_err(|error| MediaError::Backend(error.to_string()))?
            .build();
        let props = MessageStream::for_match_rule(props_rule, &self.conn, Some(64))
            .await
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        let names = MessageStream::for_match_rule(names_rule, &self.conn, Some(16))
            .await
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        let tracklist = MessageStream::for_match_rule(tracklist_rule, &self.conn, Some(32))
            .await
            .map_err(|e| MediaError::Backend(e.to_string()))?;
        Ok(MprisWatch {
            props,
            names,
            tracklist,
        })
    }
}

// Inherent methods take precedence over trait methods, so these delegate.
impl SnapshotTransport for MprisZbus {
    fn owner_of<'a>(&'a self, bus: &'a str) -> BoxFuture<'a, Result<String, MediaError>> {
        Box::pin(MprisZbus::owner_of(self, bus))
    }

    fn root_props<'a>(
        &'a self,
        owner: &'a str,
    ) -> BoxFuture<'a, Result<HashMap<String, OwnedValue>, MediaError>> {
        Box::pin(MprisZbus::root_props(self, owner))
    }

    fn has_playlists<'a>(&'a self, owner: &'a str) -> BoxFuture<'a, Result<bool, MediaError>> {
        Box::pin(MprisZbus::has_playlists(self, owner))
    }

    fn has_tracklist<'a>(&'a self, owner: &'a str) -> BoxFuture<'a, Result<bool, MediaError>> {
        Box::pin(MprisZbus::has_tracklist(self, owner))
    }

    fn introspection<'a>(&'a self, owner: &'a str) -> BoxFuture<'a, Result<String, MediaError>> {
        Box::pin(MprisZbus::introspection(self, owner))
    }
}

impl PlaylistTransport for MprisZbus {
    fn get_playlists<'a>(
        &'a self,
        destination: &'a str,
    ) -> BoxFuture<'a, Result<Vec<(String, String)>, MediaError>> {
        Box::pin(async move {
            // GetPlaylists(index, max, order, reverse) -> a(oss)
            let reply = self
                .conn
                .call_method(
                    Some(destination),
                    MPRIS_PATH,
                    Some(PLAYLISTS_IFACE),
                    "GetPlaylists",
                    &(
                        0u32,
                        u32::try_from(MAX_PLAYLISTS + 1).unwrap_or(u32::MAX),
                        "Alphabetical",
                        false,
                    ),
                )
                .await
                .map_err(|e| MediaError::Backend(e.to_string()))?;
            let lists: Vec<(OwnedObjectPath, String, String)> = reply
                .body()
                .deserialize()
                .map_err(|e| MediaError::Backend(e.to_string()))?;
            Ok(lists
                .into_iter()
                .map(|(path, name, _icon)| (bound_playlist_id(destination, path.as_str()), name))
                .collect())
        })
    }

    fn playlist_count<'a>(
        &'a self,
        destination: &'a str,
    ) -> BoxFuture<'a, Result<Option<u32>, MediaError>> {
        Box::pin(async move {
            let reported = match self.props_proxy(destination).await {
                Ok(proxy) => match InterfaceName::try_from(PLAYLISTS_IFACE) {
                    Ok(iface) => match proxy.get(iface, "PlaylistCount").await {
                        Ok(value) => match u32::try_from(value) {
                            Ok(count) => Some(count),
                            Err(error) => {
                                tracing::debug!(target: "thegn::media", %error, "MPRIS PlaylistCount was not a u32");
                                None
                            }
                        },
                        Err(error) => {
                            tracing::debug!(target: "thegn::media", %error, "MPRIS PlaylistCount read failed");
                            None
                        }
                    },
                    Err(error) => {
                        tracing::debug!(target: "thegn::media", %error, "MPRIS Playlists interface name was invalid");
                        None
                    }
                },
                Err(error) => {
                    tracing::debug!(target: "thegn::media", %error, "MPRIS properties proxy unavailable for PlaylistCount");
                    None
                }
            };
            Ok(reported)
        })
    }
}

impl MediaBackend for MprisZbus {
    fn snapshot(&self) -> BoxFuture<'_, Result<Option<MediaState>, MediaError>> {
        Box::pin(async move {
            let Some((bus, owner, props)) = self.active_snapshot_data().await? else {
                return Ok(None);
            };
            let mut state = parse_state(tail(&bus), &props);
            state.track_id = state
                .track_id
                .take()
                .map(|track_id| bound_track_id(&owner, &track_id));
            if self.owner_of(&bus).await? != owner {
                return Err(MediaError::Stale(
                    "selected player owner changed before snapshot publication".into(),
                ));
            }
            if let Ok(mut observed) = self.observed.lock() {
                *observed = Some((bus.clone(), owner));
            }
            tracing::debug!(
                target: "thegn::media",
                bus = %bus, state = ?state.state, title = %state.title, artist = %state.artist,
                "MPRIS snapshot",
            );
            Ok(Some(state))
        })
    }

    fn snapshot_with_caps(&self) -> BoxFuture<'_, Result<Option<MediaSnapshot>, MediaError>> {
        Box::pin(async move {
            let Some((bus, owner, player)) = self.active_snapshot_data().await? else {
                return Ok(None);
            };
            snapshot_selected_player(
                self,
                &bus,
                owner,
                &player,
                &self.playlist_warned,
                &self.observed,
            )
            .await
        })
    }

    fn play_pause(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (_, owner) = self.selected_owner().await?;
            self.player_call(&owner, "PlayPause").await
        })
    }
    fn next(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (_, owner) = self.selected_owner().await?;
            self.player_call(&owner, "Next").await
        })
    }
    fn previous(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (_, owner) = self.selected_owner().await?;
            self.player_call(&owner, "Previous").await
        })
    }
    fn set_shuffle(&self, on: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (_, owner) = self.selected_owner().await?;
            self.player_set(&owner, "Shuffle", Value::Bool(on)).await
        })
    }
    fn set_loop(&self, mode: LoopMode) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (_, owner) = self.selected_owner().await?;
            self.player_set(&owner, "LoopStatus", Value::from(mode.as_mpris()))
                .await
        })
    }
    fn volume_step(&self, delta: f64) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (bus, owner) = self.selected_owner().await?;
            let props = self.player_props_for_mutation(&owner).await?;
            // A missing Volume must not be replaced by a guess and written back.
            let next = volume_step_from_props(&props, delta)?;
            write_if_same_owner(&owner, self.owner_of(&bus).await, || async {
                self.player_set(&owner, "Volume", Value::F64(next)).await
            })
            .await
        })
    }

    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, MediaError>> {
        Box::pin(async move { self.playlist_page().await.map(|page| page.items) })
    }

    fn playlist_page(&self) -> BoxFuture<'_, Result<PlaylistPage, MediaError>> {
        Box::pin(async move {
            let selection = self.selected_owner().await?;
            playlist_page_with_transport(self, &selection).await
        })
    }

    fn activate_playlist<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            let (_, owner) = self.selected_owner().await?;
            let props = self.player_props_for_mutation(&owner).await?;
            if bool_of(&props, "CanControl") != Some(true) {
                return Err(MediaError::Unsupported(
                    "player does not permit playlist activation".into(),
                ));
            }
            if !self.has_playlists(&owner).await? {
                return Err(MediaError::Unsupported(
                    "Playlists interface is unavailable".into(),
                ));
            }
            let (listed_owner, path) = parse_bound_playlist_id(id)?;
            if listed_owner != owner_token(&owner) {
                return Err(MediaError::Stale(
                    "playlist belongs to a different MPRIS owner".into(),
                ));
            }
            let path =
                OwnedObjectPath::try_from(path).map_err(|e| MediaError::Backend(e.to_string()))?;
            let args = (path,);
            let mut call = std::pin::pin!(self.conn.call_method(
                Some(owner.as_str()),
                MPRIS_PATH,
                Some(PLAYLISTS_IFACE),
                "ActivatePlaylist",
                &args,
            ));
            std::future::poll_fn(|cx| {
                match crate::mpv::dispatch_mutation(|| call.as_mut().poll(cx)) {
                    Ok(poll) => poll.map_err(map_mutation_method_error),
                    Err(error) => Poll::Ready(Err(error)),
                }
            })
            .await
            .map(|_| ())
        })
    }

    fn seek(&self, offset: Duration, forward: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (_, owner) = self.selected_owner().await?;
            let props = self.player_props_for_mutation(&owner).await?;
            if bool_of(&props, "CanControl") != Some(true)
                || bool_of(&props, "CanSeek") != Some(true)
            {
                return Err(MediaError::Unsupported(
                    "player does not permit seeking".into(),
                ));
            }
            let micros = offset.as_micros().min(i64::MAX as u128) as i64;
            let signed = if forward { micros } else { -micros };
            // Player.Seek(Offset: x)
            dispatch_fenced_write(
                self.conn.call_method(
                    Some(owner.as_str()),
                    MPRIS_PATH,
                    Some(PLAYER_IFACE),
                    "Seek",
                    &(signed,),
                ),
                map_mutation_method_error,
            )
            .await
            .map(|_| ())
        })
    }

    fn set_position<'a>(
        &'a self,
        pos: Duration,
        track_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            let (bus, owner) = self.selected_owner().await?;
            let props = self.player_props_for_mutation(&owner).await?;
            if bool_of(&props, "CanControl") != Some(true)
                || bool_of(&props, "CanSeek") != Some(true)
            {
                return Err(MediaError::Unsupported(
                    "player does not permit absolute seeking".into(),
                ));
            }
            let current = trackid_from_props(&props)?.ok_or_else(|| {
                MediaError::Unsupported("SetPosition requires a current track".into())
            })?;
            let requested = track_id.ok_or_else(|| {
                MediaError::Stale("SetPosition requires a snapshot-bound track ID".into())
            })?;
            let requested = parse_bound_track_id(requested, &owner)?;
            let tid = position_track_id(Some(&requested), current)?;
            if self.owner_of(&bus).await? != owner {
                return Err(MediaError::Stale(
                    "selected player owner changed before SetPosition".into(),
                ));
            }
            let path = OwnedObjectPath::try_from(tid.as_str())
                .map_err(|e| MediaError::Backend(e.to_string()))?;
            let micros = pos.as_micros().min(i64::MAX as u128) as i64;
            // Player.SetPosition(TrackId: o, Position: x)
            dispatch_fenced_write(
                self.conn.call_method(
                    Some(owner.as_str()),
                    MPRIS_PATH,
                    Some(PLAYER_IFACE),
                    "SetPosition",
                    &(path, micros),
                ),
                map_mutation_method_error,
            )
            .await
            .map(|_| ())
        })
    }

    fn set_volume(&self, level: u8) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (_, owner) = self.selected_owner().await?;
            let v = (level.min(100) as f64) / 100.0;
            self.player_set(&owner, "Volume", Value::F64(v)).await
        })
    }

    fn queue(&self) -> BoxFuture<'_, Result<Vec<QueueItem>, MediaError>> {
        Box::pin(async move { self.queue_page().await.map(|page| page.items) })
    }

    fn queue_page(&self) -> BoxFuture<'_, Result<QueuePage, MediaError>> {
        Box::pin(async move {
            let (bus, owner) = self.selected_owner().await?;
            // TrackList.Tracks is `ao`; distinguish unsupported from a real
            // rejection or malformed response so callers can report failures.
            let proxy = self.props_proxy(&owner).await?;
            let iface = InterfaceName::try_from(TRACKLIST_IFACE)
                .map_err(|e| MediaError::Backend(e.to_string()))?;
            let revision = MPRIS_QUEUE_REVISION.load(std::sync::atomic::Ordering::Acquire);
            let tracks_val = proxy
                .get(iface, "Tracks")
                .await
                .map_err(map_tracklist_error)?;
            if !is_tracklist_tracks_value(&tracks_val) {
                return Err(MediaError::Backend(
                    "TrackList Tracks property did not have signature ao".into(),
                ));
            }
            let paths: Vec<OwnedObjectPath> =
                Vec::try_from(tracks_val).map_err(|e| MediaError::Backend(e.to_string()))?;
            if paths.is_empty() {
                if self.owner_of(&bus).await? != owner {
                    return Err(MediaError::Stale(
                        "selected player owner changed while reading its queue".into(),
                    ));
                }
                if MPRIS_QUEUE_REVISION.load(std::sync::atomic::Ordering::Acquire) != revision {
                    return Err(MediaError::Stale(
                        "TrackList changed while its queue page was assembled".into(),
                    ));
                }
                return Ok(QueuePage::default());
            }
            let total = paths.len();
            // GetTracksMetadata(ao) -> aa{sv}
            let reply = match self
                .conn
                .call_method(
                    Some(owner.as_str()),
                    MPRIS_PATH,
                    Some(TRACKLIST_IFACE),
                    "GetTracksMetadata",
                    &(queue_metadata_window(&paths).to_vec(),),
                )
                .await
            {
                Ok(r) => r,
                Err(error) => return Err(MediaError::Backend(error.to_string())),
            };
            let metas: Vec<HashMap<String, OwnedValue>> = match reply.body().deserialize() {
                Ok(m) => m,
                Err(error) => return Err(MediaError::Backend(error.to_string())),
            };
            let window = queue_metadata_window(&paths);
            let ids = queue_metadata_ids(window, &metas)?;
            // The current track, so we can mark it in the list.
            let props = self.player_props_for_mutation(&owner).await?;
            let current = trackid_from_props(&props)?;
            if self.owner_of(&bus).await? != owner {
                return Err(MediaError::Stale(
                    "selected player owner changed while reading its queue".into(),
                ));
            }
            let generation = MPRIS_QUEUE_REVISION.load(std::sync::atomic::Ordering::Acquire);
            if generation != revision {
                return Err(MediaError::Stale(
                    "TrackList changed while its queue page was assembled".into(),
                ));
            }
            let items = metas
                .into_iter()
                .zip(ids)
                .enumerate()
                .map(|(index, (meta, id))| {
                    let is_current = current.as_deref() == Some(id.as_str());
                    QueueItem {
                        id: format!("mpris|{owner}|{generation:016x}|{index}"),
                        title: str_of(&meta, "xesam:title").unwrap_or_default(),
                        artist: artists_of(&meta),
                        duration: meta
                            .get("mpris:length")
                            .and_then(|v| micros_of(v))
                            .filter(|n| *n > 0)
                            .map(|us| Duration::from_micros(us as u64)),
                        is_current,
                    }
                })
                .collect();
            Ok(QueuePage { items, total })
        })
    }

    fn play_queue_item<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            let (listed_owner, listed_generation, listed_index) = parse_queue_item_id(id)?;
            let (bus, owner) = self.selected_owner().await?;
            let player = self.player_props_for_mutation(&owner).await?;
            if bool_of(&player, "CanControl") != Some(true) {
                return Err(MediaError::Unsupported(
                    "player does not permit queue navigation".into(),
                ));
            }
            if owner != listed_owner {
                return Err(MediaError::Stale(
                    "queue item belongs to a different MPRIS owner".into(),
                ));
            }
            let proxy = self.props_proxy(&owner).await?;
            let iface = InterfaceName::try_from(TRACKLIST_IFACE)
                .map_err(|e| MediaError::Backend(e.to_string()))?;
            let tracks_value = proxy
                .get(iface, "Tracks")
                .await
                .map_err(map_mutation_fdo_error)?;
            if !is_tracklist_tracks_value(&tracks_value) {
                return Err(MediaError::Backend(
                    "TrackList Tracks property did not have signature ao".into(),
                ));
            }
            let tracks: Vec<OwnedObjectPath> =
                Vec::try_from(tracks_value).map_err(|e| MediaError::Backend(e.to_string()))?;
            if MPRIS_QUEUE_REVISION.load(std::sync::atomic::Ordering::Acquire) != listed_generation
            {
                return Err(MediaError::Stale(
                    "queue changed since this item was listed".into(),
                ));
            }
            let index = listed_index.parse::<usize>().map_err(|error| {
                MediaError::Backend(format!("invalid queue item index: {error}"))
            })?;
            let path = tracks.get(index).cloned().ok_or_else(|| {
                MediaError::Stale("queue item is not in the current player's track list".into())
            })?;
            if !queue_item_is_in_tracklist(&tracks, &path) {
                return Err(MediaError::Stale(
                    "queue item is not in the current player's track list".into(),
                ));
            }
            if self.owner_of(&bus).await? != owner {
                return Err(MediaError::Stale(
                    "selected player owner changed before queue navigation".into(),
                ));
            }
            if MPRIS_QUEUE_REVISION.load(std::sync::atomic::Ordering::Acquire) != listed_generation
            {
                return Err(MediaError::Stale(
                    "TrackList changed before queue navigation".into(),
                ));
            }
            // TrackList.GoTo(TrackId: o)
            dispatch_fenced_write(
                self.conn.call_method(
                    Some(owner.as_str()),
                    MPRIS_PATH,
                    Some(TRACKLIST_IFACE),
                    "GoTo",
                    &(path,),
                ),
                map_mutation_method_error,
            )
            .await
            .map(|_| ())
        })
    }

    fn toggle_fullscreen(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            let (bus, owner) = self.selected_owner().await?;
            // Root MediaPlayer2.Fullscreen (writable when CanSetFullscreen); read the
            // current value and set its inverse so the op is a self-contained toggle.
            let proxy = self.props_proxy(&owner).await?;
            let iface = InterfaceName::try_from(ROOT_IFACE)
                .map_err(|e| MediaError::Backend(e.to_string()))?;
            let root = self.root_props(&owner).await?;
            if bool_of(&root, "CanSetFullscreen") != Some(true) {
                return Err(MediaError::Unsupported(
                    "player does not permit fullscreen changes".into(),
                ));
            }
            if !writable_property(&self.introspection(&owner).await?, "Fullscreen") {
                return Err(MediaError::Unsupported(
                    "MediaPlayer2.Fullscreen is not writable".into(),
                ));
            }
            // A failed or unparseable read must not be turned into `false` and
            // written back as `true`.
            let read = proxy.get(iface.clone(), "Fullscreen").await.map_err(|e| {
                if is_owner_gone_fdo_error(&e) {
                    return map_mutation_fdo_error(e);
                }
                let message = format!("read Fullscreen: {e}");
                if is_missing_property_error(&e) {
                    MediaError::Unsupported(message)
                } else {
                    MediaError::Backend(message)
                }
            })?;
            let cur = Result::ok(bool::try_from(read));
            let next = toggled_fullscreen(cur)?;
            let proxy = &proxy;
            write_fullscreen_if_same_owner(
                &owner,
                self.owner_of(&bus).await,
                iface,
                next,
                |iface, value| async move {
                    dispatch_fenced_write(
                        proxy.set(iface, "Fullscreen", Value::Bool(value)),
                        map_mutation_fdo_error,
                    )
                    .await
                },
            )
            .await
        })
    }

    /// Native MPRIS lists players straight off the bus.
    fn players(&self) -> BoxFuture<'_, Result<Vec<String>, MediaError>> {
        Box::pin(async move { self.list_players().await })
    }

    /// The D-Bus signal watcher — the native push path (no polling).
    fn watch(&self) -> BoxFuture<'_, Result<Option<Box<dyn MediaWatch + Send>>, MediaError>> {
        Box::pin(async move {
            MprisZbus::watch(self)
                .await
                .map(|w| Some(Box::new(w) as Box<dyn MediaWatch + Send>))
        })
    }

    fn caps(&self) -> MediaCaps {
        // Before a player snapshot is available, only the backend's signal
        // transport is known. snapshot_with_caps supplies selected-player caps.
        MediaCaps {
            signals: true,
            ..MediaCaps::default()
        }
    }
}

/// A live D-Bus signal watcher: resolves whenever a player's playback properties
/// change or a player appears/disappears. The host re-snapshots on each tick and
/// only marks the chrome dirty when the [`MediaState`] actually changed — so no
/// polling timer is needed (the ~0%-idle contract holds).
pub struct MprisWatch {
    props: MessageStream,
    names: MessageStream,
    tracklist: MessageStream,
}

impl MediaWatch for MprisWatch {
    fn changed(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            tokio::select! {
                m = self.props.next() => m.is_some(),
                m = self.names.next() => m.is_some(),
                m = self.tracklist.next() => {
                    if m.is_some() {
                        MPRIS_QUEUE_REVISION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        true
                    } else {
                        false
                    }
                },
            }
        })
    }
}

// === pure decoders =========================================================

/// The tail after the `org.mpris.MediaPlayer2.` prefix (the player's short name).
fn tail(bus: &str) -> &str {
    bus.strip_prefix(MPRIS_PREFIX).unwrap_or(bus)
}

/// Next volume for a relative step. A missing or non-finite read is an error:
/// never synthesize a base value and write it.
fn stepped_volume(current: Option<f64>, delta: f64) -> Result<f64, MediaError> {
    let cur = current.filter(|value| value.is_finite()).ok_or_else(|| {
        MediaError::Unsupported("player did not report a finite Volume".to_string())
    })?;
    let next = cur + delta;
    if !next.is_finite() {
        return Err(MediaError::Unsupported(
            "volume step produced a non-finite value".into(),
        ));
    }
    Ok(next.clamp(0.0, 1.0))
}

fn volume_step_from_props(
    props: &HashMap<String, OwnedValue>,
    delta: f64,
) -> Result<f64, MediaError> {
    stepped_volume(f64_of(props, "Volume"), delta)
}

/// Inverse of the current fullscreen state; an unreadable state is an error
/// rather than an assumed `false`.
fn toggled_fullscreen(current: Option<bool>) -> Result<bool, MediaError> {
    current
        .map(|c| !c)
        .ok_or_else(|| MediaError::Backend("Fullscreen state unreadable".to_string()))
}

fn queue_item_is_in_tracklist(tracks: &[OwnedObjectPath], path: &OwnedObjectPath) -> bool {
    tracks.iter().any(|track| track == path)
}

fn is_tracklist_tracks_value(value: &OwnedValue) -> bool {
    value.value_signature().to_string() == "ao"
}

fn position_track_id(requested: Option<&str>, current: String) -> Result<String, MediaError> {
    match requested {
        Some(track_id) if track_id == current.as_str() => Ok(track_id.to_string()),
        Some(_) => Err(MediaError::Stale(
            "current track changed before SetPosition".into(),
        )),
        None => Ok(current),
    }
}

fn owner_token(owner: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    owner.hash(&mut hasher);
    hasher.finish()
}

fn bound_track_id(owner: &str, track_id: &str) -> String {
    format!("mpris-track|{:016x}|{track_id}", owner_token(owner))
}

fn parse_bound_track_id(id: &str, current_owner: &str) -> Result<String, MediaError> {
    let (prefix, rest) = id.split_once('|').ok_or_else(|| {
        MediaError::Stale("SetPosition track ID has no observed owner identity".into())
    })?;
    let (token, path) = rest.split_once('|').ok_or_else(|| {
        MediaError::Backend("SetPosition track ID has invalid owner binding".into())
    })?;
    let token =
        u64::from_str_radix(token, 16).map_err(|error| MediaError::Backend(error.to_string()))?;
    if prefix != "mpris-track" || token != owner_token(current_owner) {
        return Err(MediaError::Stale(
            "SetPosition track ID belongs to a different MPRIS owner".into(),
        ));
    }
    OwnedObjectPath::try_from(path).map_err(|error| MediaError::Backend(error.to_string()))?;
    Ok(path.to_string())
}

fn bound_playlist_id(owner: &str, playlist_path: &str) -> String {
    format!("mpris-playlist|{:016x}|{playlist_path}", owner_token(owner))
}

fn parse_bound_playlist_id(id: &str) -> Result<(u64, &str), MediaError> {
    let (prefix, rest) = id
        .split_once('|')
        .ok_or_else(|| MediaError::Backend("playlist ID has no MPRIS owner binding".into()))?;
    let (token, path) = rest
        .split_once('|')
        .ok_or_else(|| MediaError::Backend("playlist ID has invalid MPRIS owner binding".into()))?;
    if prefix != "mpris-playlist" {
        return Err(MediaError::Backend("invalid MPRIS playlist ID".into()));
    }
    let token =
        u64::from_str_radix(token, 16).map_err(|error| MediaError::Backend(error.to_string()))?;
    OwnedObjectPath::try_from(path).map_err(|error| MediaError::Backend(error.to_string()))?;
    Ok((token, path))
}

fn parse_queue_item_id(id: &str) -> Result<(String, u64, &str), MediaError> {
    let mut parts = id.splitn(4, '|');
    let prefix = parts.next();
    let owner = parts.next();
    let generation = parts.next();
    let track_id = parts.next();
    match (prefix, owner, generation, track_id) {
        (Some("mpris"), Some(owner), Some(generation), Some(track_id))
            if !owner.is_empty() && !track_id.is_empty() =>
        {
            let generation = u64::from_str_radix(generation, 16)
                .map_err(|error| MediaError::Backend(error.to_string()))?;
            Ok((owner.to_string(), generation, track_id))
        }
        _ => Err(MediaError::Backend(
            "queue item ID is not bound to an MPRIS queue generation".into(),
        )),
    }
}

async fn write_fullscreen_if_same_owner<W, Fut>(
    observed: &str,
    current: Result<String, MediaError>,
    iface: InterfaceName<'static>,
    value: bool,
    write: W,
) -> Result<(), MediaError>
where
    W: FnOnce(InterfaceName<'static>, bool) -> Fut,
    Fut: Future<Output = Result<(), MediaError>>,
{
    write_if_same_owner(observed, current, || write(iface, value)).await
}

async fn write_if_same_owner<W, Fut>(
    observed: &str,
    current: Result<String, MediaError>,
    write: W,
) -> Result<(), MediaError>
where
    W: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), MediaError>>,
{
    let current = current?;
    if current != observed {
        return Err(MediaError::Stale(
            "changed owner between read and write; nothing was written".into(),
        ));
    }
    write().await
}

/// Poll one provider mutation through the host generation fence so a stale
/// dispatch cannot write after its operation was invalidated.
async fn dispatch_fenced_write<F, T, E>(
    future: F,
    mut map_error: impl FnMut(E) -> MediaError,
) -> Result<T, MediaError>
where
    F: Future<Output = Result<T, E>>,
{
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        match crate::mpv::dispatch_mutation(|| future.as_mut().poll(cx)) {
            Ok(Poll::Ready(result)) => Poll::Ready(result.map_err(&mut map_error)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(error) => Poll::Ready(Err(error)),
        }
    })
    .await
}

fn is_owner_gone_name(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner"
    )
}

fn map_mutation_method_error(error: zbus::Error) -> MediaError {
    if is_owner_gone_method_error(&error) {
        MediaError::Stale(format!("selected player owner disappeared: {error}"))
    } else {
        MediaError::Backend(error.to_string())
    }
}

fn is_owner_gone_method_error(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::MethodError(name, _, _) => is_owner_gone_name(name.as_str()),
        _ => false,
    }
}

fn map_mutation_fdo_error(error: zbus::fdo::Error) -> MediaError {
    if is_owner_gone_fdo_error(&error) {
        MediaError::Stale(format!("selected player owner disappeared: {error}"))
    } else {
        MediaError::Backend(error.to_string())
    }
}

fn is_owner_gone_fdo_error(error: &zbus::fdo::Error) -> bool {
    match error {
        zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) => true,
        zbus::fdo::Error::ZBus(inner) => is_owner_gone_method_error(inner),
        _ => false,
    }
}

fn is_missing_property_error(error: &zbus::fdo::Error) -> bool {
    match error {
        zbus::fdo::Error::UnknownProperty(_) | zbus::fdo::Error::InvalidArgs(_) => true,
        zbus::fdo::Error::ZBus(zbus::Error::MethodError(name, _, _)) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.UnknownProperty" | "org.freedesktop.DBus.Error.InvalidArgs"
        ),
        _ => false,
    }
}

fn is_missing_tracklist_error(error: &zbus::fdo::Error) -> bool {
    match error {
        zbus::fdo::Error::UnknownInterface(_) | zbus::fdo::Error::UnknownProperty(_) => true,
        zbus::fdo::Error::ZBus(zbus::Error::MethodError(name, _, _)) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownProperty"
        ),
        _ => false,
    }
}

/// The Playlists interface is optional. GDBus answers `Properties.Get` on an
/// unregistered interface with `InvalidArgs`, other stacks with
/// `UnknownInterface`/`UnknownProperty`; all three mean "not implemented".
fn is_missing_playlists_error(error: &zbus::fdo::Error) -> bool {
    is_missing_tracklist_error(error) || is_missing_property_error(error)
}

fn playlists_probe_error(error: zbus::fdo::Error) -> Result<bool, MediaError> {
    if is_missing_playlists_error(&error) {
        Ok(false)
    } else {
        Err(MediaError::Backend(error.to_string()))
    }
}

fn map_tracklist_error(error: zbus::fdo::Error) -> MediaError {
    if is_missing_tracklist_error(&error) {
        MediaError::Unsupported("TrackList interface is unavailable".into())
    } else {
        MediaError::Backend(error.to_string())
    }
}

/// Pick which player to show from the present `candidates` (each a sorted
/// `(bus, state)` pair). Precedence:
///
/// 1. **priority** — the first candidate whose tail equals or contains a
///    configured `priority` entry (an explicit user pin always wins);
/// 2. **sticky** — the previously-chosen `sticky` player while it stays present
///    *and* active (playing/paused), so the badge doesn't flip between two
///    simultaneously-playing players on every D-Bus signal;
/// 3. **first playing** in sorted order;
/// 4. **sticky** if still present at all (even if momentarily stopped) — rides
///    out a brief inter-track gap without switching players;
/// 5. the first present candidate (deterministic since `candidates` is sorted).
///
/// Returns `None` only when `candidates` is empty.
fn choose_player(
    candidates: &[(String, PlaybackState)],
    priority: &[String],
    sticky: Option<&str>,
) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    // 1. Explicit priority pin.
    for p in priority.iter().filter(|p| !p.is_empty()) {
        if let Some((bus, _)) = candidates
            .iter()
            .find(|(bus, _)| tail(bus) == p || bus.contains(p.as_str()))
        {
            return Some(bus.clone());
        }
    }
    // 2. Keep the sticky player while it's still active.
    if let Some(last) = sticky
        && candidates
            .iter()
            .any(|(bus, st)| bus == last && st.is_active())
    {
        return Some(last.to_string());
    }
    // 3. Otherwise prefer whatever is actually playing.
    if let Some((bus, _)) = candidates
        .iter()
        .find(|(_, st)| matches!(st, PlaybackState::Playing))
    {
        return Some(bus.clone());
    }
    // 4. Nothing playing — keep the sticky player if it's still around.
    if let Some(last) = sticky
        && candidates.iter().any(|(bus, _)| bus == last)
    {
        return Some(last.to_string());
    }
    // 5. First present (candidates are sorted).
    candidates.first().map(|(bus, _)| bus.clone())
}

/// Peel any number of nested variant (`v`) layers down to the contained value.
fn peel<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
    match v {
        Value::Value(inner) => peel(inner),
        other => other,
    }
}

fn str_of(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    match peel(map.get(key)?) {
        Value::Str(s) => Some(s.as_str().to_string()),
        _ => None,
    }
}

/// Read an object-path value (e.g. `mpris:trackid`) as its string form.
fn objpath_of(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    match peel(map.get(key)?) {
        Value::ObjectPath(p) => Some(p.as_str().to_string()),
        _ => None,
    }
}

/// The current track's id (`mpris:trackid`) from a `Player` property map, whether
/// the player sends it as an object path or a bare string. Reads through the
/// nested `Metadata` dict.
fn trackid_from_props(props: &HashMap<String, OwnedValue>) -> Result<Option<String>, MediaError> {
    let metadata = props
        .get("Metadata")
        .ok_or_else(|| MediaError::Backend("current MPRIS metadata is unavailable".into()))?;
    let owned = peel(metadata)
        .try_to_owned()
        .map_err(|error| MediaError::Backend(error.to_string()))?;
    let meta: HashMap<String, OwnedValue> =
        HashMap::try_from(owned).map_err(|error| MediaError::Backend(error.to_string()))?;
    let Some(raw) = meta.get("mpris:trackid") else {
        return Err(MediaError::Backend(
            "current MPRIS metadata has no track id".into(),
        ));
    };
    let Value::ObjectPath(path) = peel(raw) else {
        return Err(MediaError::Backend(
            "current MPRIS track id is not an object path".into(),
        ));
    };
    let id = path.as_str().to_string();
    if id == NO_TRACK {
        Ok(None)
    } else {
        Ok(Some(id))
    }
}

fn bool_of(map: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    match peel(map.get(key)?) {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn f64_of(map: &HashMap<String, OwnedValue>, key: &str) -> Option<f64> {
    match peel(map.get(key)?) {
        Value::F64(x) => Some(*x),
        _ => None,
    }
}

/// Read an integer-ish value as `i64`, tolerating the various widths a player
/// might use for `mpris:length` / `Position` (microseconds).
fn micros_of(v: &Value<'_>) -> Option<i64> {
    match peel(v) {
        Value::I64(n) => Some(*n),
        Value::U64(n) => i64::try_from(*n).ok(),
        Value::I32(n) => Some(*n as i64),
        Value::U32(n) => Some(*n as i64),
        Value::I16(n) => Some(*n as i64),
        Value::U16(n) => Some(*n as i64),
        _ => None,
    }
}

/// `xesam:artist` is normally `as` (a list); some players send a bare string.
fn artists_of(meta: &HashMap<String, OwnedValue>) -> String {
    let Some(v) = meta.get("xesam:artist") else {
        return String::new();
    };
    match peel(v) {
        Value::Array(arr) => {
            join_artists_bounded(arr.iter().filter_map(|element| match peel(element) {
                Value::Str(name) => Some(name.as_str()),
                _ => None,
            }))
        }
        Value::Str(s) => s.as_str().to_string(),
        _ => String::new(),
    }
}

fn playlist_page_from(rows: Vec<(String, String)>, reported: Option<u32>) -> PlaylistPage {
    let total = rows.len().max(reported.map_or(0, |count| count as usize));
    let items = rows
        .into_iter()
        .take(MAX_PLAYLISTS)
        .map(|(id, name)| Playlist { id, name })
        .collect();
    PlaylistPage { items, total }
}

fn queue_metadata_window(paths: &[OwnedObjectPath]) -> &[OwnedObjectPath] {
    &paths[..paths.len().min(MAX_QUEUE_ITEMS)]
}

/// Validate the one-to-one TrackList response before exposing a queue. MPRIS
/// requires `GetTracksMetadata` to return metadata in the requested order; a
/// short, long, or reordered response cannot safely identify queue actions.
fn queue_metadata_ids(
    paths: &[OwnedObjectPath],
    metadata: &[HashMap<String, OwnedValue>],
) -> Result<Vec<String>, MediaError> {
    if paths.len() != metadata.len() {
        return Err(MediaError::Backend(format!(
            "TrackList returned {} metadata rows for {} requested tracks",
            metadata.len(),
            paths.len()
        )));
    }
    // THE-494: GetTracksMetadata returns rows in request order and each row's
    // required track ID identifies the requested object path.
    let mut seen = HashSet::with_capacity(paths.len());
    paths
        .iter()
        .zip(metadata)
        .map(|(path, row)| {
            let id = objpath_of(row, "mpris:trackid").ok_or_else(|| {
                MediaError::Backend("TrackList metadata has no object-path track id".into())
            })?;
            if id != path.as_str() {
                return Err(MediaError::Backend(
                    "TrackList metadata track id does not match requested order".into(),
                ));
            }
            if !seen.insert(id.clone()) {
                return Err(MediaError::Backend(
                    "TrackList metadata contains duplicate track ids".into(),
                ));
            }
            Ok(id)
        })
        .collect()
}

fn join_artists_bounded<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for name in names {
        if out.len() >= MAX_FIELD_BYTES {
            break;
        }
        if !out.is_empty() {
            if out.len() + 2 >= MAX_FIELD_BYTES {
                break;
            }
            out.push_str(", ");
        }
        if crate::helper::push_bounded(&mut out, name, MAX_FIELD_BYTES) {
            break;
        }
    }
    out
}

fn playback_state(props: &HashMap<String, OwnedValue>) -> Option<PlaybackState> {
    match str_of(props, "PlaybackStatus")?.as_str() {
        "Playing" => Some(PlaybackState::Playing),
        "Paused" => Some(PlaybackState::Paused),
        "Stopped" => Some(PlaybackState::Stopped),
        _ => None,
    }
}

/// Keep only players whose property read succeeded. If every present player
/// failed its read, surface an error so the caller can fall back to playerctl.
fn readable_candidates(
    reads: Vec<PlayerPropertyRead>,
) -> Result<Vec<(String, PlaybackState)>, MediaError> {
    let had_players = !reads.is_empty();
    let mut candidates = Vec::with_capacity(reads.len());
    let mut failures = Vec::new();
    for (bus, read) in reads {
        match read {
            Ok(props) => match playback_state(&props) {
                Some(state) => candidates.push((bus, state)),
                None => {
                    let error =
                        MediaError::Backend("MPRIS PlaybackStatus missing or malformed".into());
                    tracing::debug!(target: "thegn::media", bus = %bus, %error, "skipping candidate");
                    failures.push(error);
                }
            },
            Err(error) => {
                tracing::debug!(
                    target: "thegn::media",
                    bus = %bus,
                    %error,
                    "MPRIS player properties unreadable; skipping candidate",
                );
                failures.push(error);
            }
        }
    }
    if had_players && candidates.is_empty() {
        return Err(failures
            .into_iter()
            .next()
            .unwrap_or_else(|| MediaError::Backend("no healthy MPRIS player".into())));
    }
    Ok(candidates)
}

/// Fold a `Player` property map into a normalized [`MediaState`].
fn parse_state(player: &str, props: &HashMap<String, OwnedValue>) -> MediaState {
    // `Metadata` arrives from `Properties.GetAll` inside a variant; peel any
    // variant layers (like every other decoder here) before the dict
    // conversion, else a variant-wrapped `a{sv}` silently fails `try_from` and
    // we lose title/artist. `peel` no-ops when the value is already a bare dict.
    let meta: HashMap<String, OwnedValue> = props
        .get("Metadata")
        .and_then(|v| peel(v).try_to_owned().ok())
        .and_then(|owned| HashMap::try_from(owned).ok())
        .unwrap_or_default();

    let length = meta
        .get("mpris:length")
        .and_then(|v| micros_of(v))
        .filter(|n| *n > 0)
        .map(|us| Duration::from_micros(us as u64));
    let position = props
        .get("Position")
        .and_then(|v| micros_of(v))
        .filter(|n| *n >= 0)
        .map(|us| Duration::from_micros(us as u64));

    let url = str_of(&meta, "xesam:url");
    let mime = str_of(&meta, "mpris:mime"); // rare, but honored when present
    MediaState {
        player: player.to_string(),
        title: str_of(&meta, "xesam:title").unwrap_or_default(),
        artist: artists_of(&meta),
        album: str_of(&meta, "xesam:album").unwrap_or_default(),
        state: playback_state(props).unwrap_or(PlaybackState::Stopped),
        position,
        length,
        shuffle: bool_of(props, "Shuffle"),
        loop_mode: str_of(props, "LoopStatus").and_then(|s| LoopMode::parse_mpris(&s)),
        volume: f64_of(props, "Volume")
            .filter(|value| value.is_finite())
            .map(|v| (v * 100.0).round().clamp(0.0, 100.0) as u8),
        can_go_next: bool_of(props, "CanGoNext").unwrap_or(false),
        can_go_previous: bool_of(props, "CanGoPrevious").unwrap_or(false),
        art_url: str_of(&meta, "mpris:artUrl").filter(|s| !s.is_empty()),
        kind: MediaKind::from_hints(player, mime.as_deref(), url.as_deref()),
        can_seek: bool_of(props, "CanSeek").unwrap_or(false),
        track_id: objpath_of(&meta, "mpris:trackid").filter(|id| id != NO_TRACK),
    }
}

fn caps_from_props(
    player: &HashMap<String, OwnedValue>,
    root: Option<&HashMap<String, OwnedValue>>,
    playlists: bool,
    tracklist: bool,
    introspection: Option<&str>,
) -> MediaCaps {
    let control = bool_of(player, "CanControl") == Some(true);
    let volume = control
        && f64_of(player, "Volume").is_some_and(f64::is_finite)
        && introspection.is_some_and(|xml| writable_property(xml, "Volume"));
    MediaCaps {
        shuffle: control
            && bool_of(player, "Shuffle").is_some()
            && introspection.is_some_and(|xml| writable_property(xml, "Shuffle")),
        loop_mode: control
            && str_of(player, "LoopStatus")
                .and_then(|s| LoopMode::parse_mpris(&s))
                .is_some()
            && introspection.is_some_and(|xml| writable_property(xml, "LoopStatus")),
        volume,
        playlists: control && playlists,
        signals: true,
        seek: control && bool_of(player, "CanSeek") == Some(true),
        art: true,
        queue: control
            && tracklist
            && root.and_then(|props| bool_of(props, "HasTrackList")) == Some(true),
        abs_volume: volume,
        chapters: false,
        // CanSetFullscreen lives on the root MediaPlayer2 interface; the
        // player's CanControl covers Player-interface controls only.
        fullscreen: root.and_then(|props| bool_of(props, "CanSetFullscreen")) == Some(true)
            && root
                .and_then(|props| bool_of(props, "Fullscreen"))
                .is_some()
            && introspection.is_some_and(|xml| writable_property(xml, "Fullscreen")),
    }
}

fn writable_property(xml: &str, name: &str) -> bool {
    xml.split("<property")
        .skip(1)
        .filter_map(|property| property.split_once('>').map(|(tag, _)| tag))
        .any(|tag| {
            let expected = format!("name=\"{name}\"");
            tag.contains(&expected) && tag.contains("access=\"readwrite\"")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PlaylistTransportFixture {
        current_owner: std::sync::Mutex<String>,
        destinations: std::sync::Mutex<Vec<String>>,
    }

    impl PlaylistTransport for PlaylistTransportFixture {
        fn get_playlists<'a>(
            &'a self,
            destination: &'a str,
        ) -> BoxFuture<'a, Result<Vec<(String, String)>, MediaError>> {
            Box::pin(async move {
                self.destinations
                    .lock()
                    .unwrap()
                    .push(destination.to_string());
                Ok(Vec::new())
            })
        }

        fn playlist_count<'a>(
            &'a self,
            destination: &'a str,
        ) -> BoxFuture<'a, Result<Option<u32>, MediaError>> {
            Box::pin(async move {
                self.destinations
                    .lock()
                    .unwrap()
                    .push(destination.to_string());
                Ok(Some(0))
            })
        }
    }

    #[tokio::test]
    async fn playlist_page_pins_both_requests_to_resolved_owner_after_name_swap() {
        let resolved_owner = ":1.42".to_string();
        let selection = (
            "org.mpris.MediaPlayer2.example".to_string(),
            resolved_owner.clone(),
        );
        // Resolution captured :1.42; the well-known name now belongs to :1.43.
        let fixture = PlaylistTransportFixture {
            current_owner: std::sync::Mutex::new(":1.43".to_string()),
            destinations: std::sync::Mutex::new(Vec::new()),
        };

        playlist_page_with_transport(&fixture, &selection)
            .await
            .unwrap();

        assert_eq!(fixture.current_owner.lock().unwrap().as_str(), ":1.43");
        let destinations = fixture.destinations.lock().unwrap().clone();
        assert_eq!(destinations, vec![resolved_owner.clone(), resolved_owner]);
    }

    #[test]
    fn empty_priority_entry_does_not_pin_a_player() {
        let candidates = [
            (
                "org.mpris.MediaPlayer2.a".to_string(),
                PlaybackState::Paused,
            ),
            (
                "org.mpris.MediaPlayer2.b".to_string(),
                PlaybackState::Playing,
            ),
        ];
        let priority = [String::new()];
        assert_eq!(
            choose_player(&candidates, &priority, None).as_deref(),
            Some("org.mpris.MediaPlayer2.b")
        );
    }

    #[test]
    fn playlist_unavailable_logs_once_per_bus() {
        let seen = std::sync::Mutex::new(HashSet::new());

        assert!(first_playlist_failure(&seen, "org.mpris.MediaPlayer2.mpd"));
        assert!(!first_playlist_failure(&seen, "org.mpris.MediaPlayer2.mpd"));
        assert!(first_playlist_failure(
            &seen,
            "org.mpris.MediaPlayer2.other"
        ));
        assert!(!first_playlist_failure(&seen, "org.mpris.MediaPlayer2.mpd"));
    }

    #[test]
    fn playlists_probe_treats_invalid_args_as_missing() {
        let reply = zbus::Message::method_call(MPRIS_PATH, "Get")
            .unwrap()
            .build(&())
            .unwrap();
        let method_error = zbus::fdo::Error::ZBus(zbus::Error::MethodError(
            zbus::names::ErrorName::try_from("org.freedesktop.DBus.Error.InvalidArgs")
                .unwrap()
                .into(),
            None,
            reply,
        ));
        for error in [
            method_error,
            zbus::fdo::Error::InvalidArgs("No such interface".into()),
            zbus::fdo::Error::UnknownInterface("x".into()),
            zbus::fdo::Error::UnknownProperty("x".into()),
        ] {
            assert_eq!(playlists_probe_error(error), Ok(false));
        }
    }

    #[test]
    fn playlists_probe_keeps_other_errors() {
        assert!(matches!(
            playlists_probe_error(zbus::fdo::Error::AccessDenied("denied".into())),
            Err(MediaError::Backend(_))
        ));
    }

    #[test]
    fn playlists_probe_failure_degrades_to_false() {
        let seen = std::sync::Mutex::new(HashSet::new());
        let bus = "org.mpris.MediaPlayer2.firefox";

        for _ in 0..2 {
            let probe = Err(MediaError::Backend("boom".into()));
            assert!(!playlists_capability(probe, &seen, bus));
            assert!(seen.lock().unwrap().contains(bus));
        }
        assert!(playlists_capability(Ok(true), &seen, bus));
        assert!(!playlists_capability(Ok(false), &seen, bus));
    }

    /// A player whose Playlists probe fails while its owner stays put.
    struct FailingPlaylistsFixture;

    impl SnapshotTransport for FailingPlaylistsFixture {
        fn owner_of<'a>(&'a self, _bus: &'a str) -> BoxFuture<'a, Result<String, MediaError>> {
            Box::pin(async { Ok(":1.42".to_string()) })
        }

        fn root_props<'a>(
            &'a self,
            _owner: &'a str,
        ) -> BoxFuture<'a, Result<HashMap<String, OwnedValue>, MediaError>> {
            Box::pin(async { Ok(HashMap::new()) })
        }

        fn has_playlists<'a>(&'a self, _owner: &'a str) -> BoxFuture<'a, Result<bool, MediaError>> {
            Box::pin(async { Err(MediaError::Backend("probe failed".into())) })
        }

        fn has_tracklist<'a>(&'a self, _owner: &'a str) -> BoxFuture<'a, Result<bool, MediaError>> {
            Box::pin(async { Ok(false) })
        }

        fn introspection<'a>(
            &'a self,
            _owner: &'a str,
        ) -> BoxFuture<'a, Result<String, MediaError>> {
            Box::pin(async { Ok(String::new()) })
        }
    }

    #[tokio::test]
    async fn snapshot_survives_a_failed_playlists_probe() {
        let player = props(&[
            ("PlaybackStatus", Value::from("Playing")),
            ("CanControl", Value::Bool(true)),
        ]);
        let warned = std::sync::Mutex::new(HashSet::new());
        let observed = std::sync::Mutex::new(None);

        let result = snapshot_selected_player(
            &FailingPlaylistsFixture,
            "org.mpris.MediaPlayer2.firefox",
            ":1.42".to_string(),
            &player,
            &warned,
            &observed,
        )
        .await;

        let Ok(Some(snapshot)) = result else {
            panic!("a failed Playlists probe must not fail the snapshot");
        };
        assert_eq!(snapshot.state.state, PlaybackState::Playing);
        assert!(!snapshot.caps.playlists);
    }

    #[test]
    fn playlist_unavailable_set_is_bounded() {
        let seen = std::sync::Mutex::new(HashSet::new());

        for index in 0..70 {
            assert!(first_playlist_failure(
                &seen,
                &format!("org.mpris.MediaPlayer2.player{index}")
            ));
            assert!(seen.lock().unwrap().len() <= 64);
        }

        assert!(first_playlist_failure(
            &seen,
            "org.mpris.MediaPlayer2.player0"
        ));
        assert!(first_playlist_failure(
            &seen,
            "org.mpris.MediaPlayer2.after-clear"
        ));
        assert!(seen.lock().unwrap().len() <= 64);
    }

    #[test]
    fn playlist_page_counts_reported_and_extra_rows() {
        let rows = (0..MAX_PLAYLISTS + 1)
            .map(|index| (format!("/playlist/{index}"), format!("Playlist {index}")))
            .collect();
        let page = playlist_page_from(rows, None);
        assert_eq!(page.items.len(), MAX_PLAYLISTS);
        assert_eq!(page.total, MAX_PLAYLISTS + 1);

        let rows = (0..3)
            .map(|index| (format!("/playlist/{index}"), format!("Playlist {index}")))
            .collect();
        let page = playlist_page_from(rows, Some(250));
        assert_eq!(page.items.len(), 3);
        assert_eq!(page.total, 250);

        let rows = (0..MAX_PLAYLISTS)
            .map(|index| (format!("/playlist/{index}"), format!("Playlist {index}")))
            .collect();
        let page = playlist_page_from(rows, Some(50));
        assert_eq!(page.total, MAX_PLAYLISTS);
    }

    #[test]
    fn queue_metadata_window_caps_at_max_queue_items() {
        let paths = (0..600)
            .map(|index| {
                OwnedObjectPath::try_from(format!("/org/mpris/MediaPlayer2/Track/{index}")).unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(queue_metadata_window(&paths).len(), MAX_QUEUE_ITEMS);

        let paths = paths[..3].to_vec();
        assert_eq!(queue_metadata_window(&paths).len(), 3);
    }

    #[test]
    fn artist_join_stops_at_the_field_budget() {
        let names = vec!["abcdefghij"; 10_000];
        let joined = join_artists_bounded(names.iter().copied());
        assert!(joined.len() <= MAX_FIELD_BYTES);
        assert!(joined.starts_with("abcdefghij, abcdefghij"));
        assert_eq!(join_artists_bounded(["a", "b"]), "a, b");
    }

    #[test]
    fn one_huge_artist_name_is_clipped_during_decode() {
        let huge = "a".repeat(MAX_FIELD_BYTES * 8);
        let joined = join_artists_bounded([huge.as_str()]);
        assert_eq!(joined.len(), MAX_FIELD_BYTES);
        assert!(joined.chars().all(|ch| ch == 'a'));
    }

    #[test]
    fn owner_change_between_read_and_write_refuses_without_writing() {
        let writes = std::sync::atomic::AtomicUsize::new(0);
        let result =
            futures::executor::block_on(write_if_same_owner(":1.7", Ok(":1.9".into()), || async {
                writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }));
        assert!(matches!(result, Err(MediaError::Stale(_))));
        assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn same_owner_writes_once() {
        let writes = std::sync::atomic::AtomicUsize::new(0);
        let result =
            futures::executor::block_on(write_if_same_owner(":1.7", Ok(":1.7".into()), || async {
                writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }));
        assert_eq!(result, Ok(()));
        assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn fenced_mutation_refuses_stale_dispatch_without_polling_write() {
        let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let polled = polls.clone();
        let stale = crate::mpv::with_mutation_fence(
            || false,
            dispatch_fenced_write(
                async move {
                    polled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok::<(), &'static str>(())
                },
                |error| MediaError::Backend(error.to_string()),
            ),
        )
        .await;
        assert!(matches!(stale, Err(MediaError::Stale(_))));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);

        let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let polled = polls.clone();
        let current = crate::mpv::with_mutation_fence(
            || true,
            dispatch_fenced_write(
                async move {
                    polled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok::<(), &'static str>(())
                },
                |error| MediaError::Backend(error.to_string()),
            ),
        )
        .await;
        assert!(matches!(current, Ok(())));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn owner_lookup_failure_refuses_without_writing() {
        for failure in [
            MediaError::Stale("owner gone".into()),
            MediaError::Unavailable("bus lookup failed".into()),
        ] {
            let writes = std::sync::atomic::AtomicUsize::new(0);
            let result = futures::executor::block_on(write_if_same_owner(
                ":1.7",
                Err(failure.clone()),
                || async {
                    writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            ));
            assert_eq!(result, Err(failure));
            assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn owner_gone_error_names_are_stale() {
        assert!(is_owner_gone_name(
            "org.freedesktop.DBus.Error.ServiceUnknown"
        ));
        assert!(is_owner_gone_name(
            "org.freedesktop.DBus.Error.NameHasNoOwner"
        ));
        assert!(!is_owner_gone_name(
            "org.freedesktop.DBus.Error.UnknownProperty"
        ));
        assert!(!is_owner_gone_name(
            "org.freedesktop.DBus.Error.AccessDenied"
        ));
        assert!(matches!(
            map_mutation_fdo_error(zbus::fdo::Error::NameHasNoOwner("x".into())),
            MediaError::Stale(_)
        ));
        assert!(matches!(
            map_mutation_fdo_error(zbus::fdo::Error::ServiceUnknown("x".into())),
            MediaError::Stale(_)
        ));
        assert!(matches!(
            map_mutation_fdo_error(zbus::fdo::Error::AccessDenied("x".into())),
            MediaError::Backend(_)
        ));
    }

    #[test]
    fn queue_item_membership_requires_exact_tracklist_path() {
        let present = OwnedObjectPath::try_from("/org/mpris/MediaPlayer2/Track/1").unwrap();
        let absent = OwnedObjectPath::try_from("/org/mpris/MediaPlayer2/Track/2").unwrap();
        let tracks = [present.clone()];

        for (path, expected) in [(&present, true), (&absent, false)] {
            assert_eq!(queue_item_is_in_tracklist(&tracks, path), expected);
        }
        assert!(!queue_item_is_in_tracklist(&[], &present));
    }

    #[test]
    fn queue_metadata_requires_matching_count_order_and_ids() {
        let first = OwnedObjectPath::try_from("/org/mpris/MediaPlayer2/Track/1").unwrap();
        let second = OwnedObjectPath::try_from("/org/mpris/MediaPlayer2/Track/2").unwrap();
        let paths = [first, second];
        let matching = vec![
            props(&[("mpris:trackid", Value::new(paths[0].clone()))]),
            props(&[("mpris:trackid", Value::new(paths[1].clone()))]),
        ];
        assert_eq!(
            queue_metadata_ids(&paths, &matching),
            Ok(paths.iter().map(|path| path.as_str().to_string()).collect())
        );
        assert!(queue_metadata_ids(&paths, &matching[..1]).is_err());
        assert!(queue_metadata_ids(&paths, &matching[..0]).is_err());
        assert!(queue_metadata_ids(&paths, &[matching[1].clone(), matching[0].clone()]).is_err());
        assert!(queue_metadata_ids(&paths, &[HashMap::new(), matching[1].clone()]).is_err());
        assert!(queue_metadata_ids(&paths, &[matching[0].clone(), matching[0].clone()]).is_err());
    }

    #[test]
    fn empty_tracks_require_the_object_path_array_signature() {
        let strings = Value::new(Vec::<String>::new()).try_to_owned().unwrap();
        let paths = Value::new(Vec::<OwnedObjectPath>::new())
            .try_to_owned()
            .unwrap();
        assert!(!is_tracklist_tracks_value(&strings));
        assert!(is_tracklist_tracks_value(&paths));
    }

    #[test]
    fn queue_item_ids_bind_owner_and_tracklist_generation() {
        let generation = 17;
        let id = format!("mpris|:1.7|{generation:016x}|0");
        assert_eq!(
            parse_queue_item_id(&id),
            Ok((":1.7".into(), generation, "0"))
        );
        assert_ne!(generation, 18);
        assert!(parse_queue_item_id("/org/mpris/MediaPlayer2/Track/1").is_err());
    }

    #[test]
    fn queue_item_ids_remain_bounded_for_long_track_paths() {
        let owner = ":1.123456789";
        let generation = u64::MAX;
        let id = format!("mpris|{owner}|{generation:016x}|{}", MAX_QUEUE_ITEMS - 1);
        assert!(crate::model::is_valid_opaque_id(&id));
        assert!(id.len() < 128);
    }

    #[test]
    fn position_and_playlist_ids_are_bound_to_the_unique_owner() {
        let path = "/org/mpris/MediaPlayer2/Track/1";
        let bound_track = bound_track_id(":1.7", path);
        assert_eq!(parse_bound_track_id(&bound_track, ":1.7"), Ok(path.into()));
        assert!(matches!(
            parse_bound_track_id(&bound_track, ":1.9"),
            Err(MediaError::Stale(_))
        ));

        let bound_playlist = bound_playlist_id(":1.7", "/playlist/1");
        let (token, playlist_path) = parse_bound_playlist_id(&bound_playlist).unwrap();
        assert_eq!(token, owner_token(":1.7"));
        assert_eq!(playlist_path, "/playlist/1");
        assert_ne!(token, owner_token(":1.9"));
    }

    #[test]
    fn playback_status_must_be_present_and_valid() {
        assert_eq!(playback_state(&HashMap::new()), None);
        assert_eq!(
            playback_state(&props(&[("PlaybackStatus", Value::Str("Broken".into()))])),
            None
        );
        assert_eq!(
            playback_state(&props(&[("PlaybackStatus", Value::Str("Stopped".into()))])),
            Some(PlaybackState::Stopped)
        );
    }

    #[test]
    fn writable_capability_requires_a_readwrite_property_tag() {
        assert!(writable_property(
            "<property name=\"Volume\" type=\"d\" access=\"readwrite\"/>",
            "Volume"
        ));
        assert!(!writable_property(
            "<property name=\"Volume\" type=\"d\" access=\"read\"/>",
            "Volume"
        ));
        assert!(!writable_property(
            "<property name=\"OtherVolume\" type=\"d\" access=\"readwrite\"/>",
            "Volume"
        ));
    }

    #[test]
    fn set_position_rejects_a_track_id_from_an_older_track() {
        assert_eq!(
            position_track_id(Some("/track/old"), "/track/new".into()),
            Err(MediaError::Stale(
                "current track changed before SetPosition".into()
            ))
        );
        assert_eq!(
            position_track_id(Some("/track/current"), "/track/current".into()),
            Ok("/track/current".into())
        );
        assert_eq!(
            position_track_id(None, "/track/current".into()),
            Ok("/track/current".into())
        );
    }

    #[test]
    fn fullscreen_property_uses_root_interface() {
        let seen_iface = std::cell::RefCell::new(None);
        let result = futures::executor::block_on(write_fullscreen_if_same_owner(
            ":1.7",
            Ok(":1.7".into()),
            InterfaceName::try_from(ROOT_IFACE).unwrap(),
            true,
            |iface, value| {
                *seen_iface.borrow_mut() = Some((iface.as_str().to_string(), value));
                async { Ok(()) }
            },
        ));
        assert_eq!(result, Ok(()));
        assert_eq!(
            seen_iface.into_inner(),
            Some((ROOT_IFACE.to_string(), true))
        );
    }

    #[test]
    fn media_error_stale_display() {
        assert_eq!(
            MediaError::Stale("x".into()).to_string(),
            "media player changed: x"
        );
    }

    #[test]
    fn unsigned_media_duration_cannot_wrap_negative() {
        assert_eq!(micros_of(&Value::U64(u64::MAX)), None);
        assert_eq!(micros_of(&Value::U64(i64::MAX as u64)), Some(i64::MAX));
        assert_eq!(micros_of(&Value::U64(30_000_000)), Some(30_000_000));
    }

    #[test]
    fn volume_step_requires_a_read_value() {
        assert!(stepped_volume(None, 0.1).is_err());
        assert!(stepped_volume(Some(f64::NAN), 0.1).is_err());
        assert!(stepped_volume(Some(f64::INFINITY), 0.1).is_err());
        assert!(stepped_volume(Some(0.5), f64::NAN).is_err());
        assert_eq!(stepped_volume(Some(0.5), 0.1).unwrap(), 0.6);
        assert_eq!(stepped_volume(Some(0.95), 0.1).unwrap(), 1.0);
        assert_eq!(stepped_volume(Some(0.05), -0.1).unwrap(), 0.0);
    }

    #[test]
    fn missing_or_malformed_volume_never_reaches_the_write() {
        for props in [
            HashMap::new(),
            props(&[("Volume", Value::Str("not a number".into()))]),
        ] {
            let writes = std::cell::Cell::new(0);
            let result = volume_step_from_props(&props, 0.1).inspect(|_| {
                writes.set(writes.get() + 1);
            });
            assert!(result.is_err());
            assert_eq!(writes.get(), 0);
        }
    }

    #[test]
    fn fullscreen_toggle_requires_a_read_value() {
        assert!(toggled_fullscreen(None).is_err());
        assert!(toggled_fullscreen(Some(false)).unwrap());
        assert!(!toggled_fullscreen(Some(true)).unwrap());
    }

    #[test]
    fn missing_or_malformed_fullscreen_never_reaches_the_write() {
        for props in [
            HashMap::new(),
            props(&[("Fullscreen", Value::Str("unknown".into()))]),
        ] {
            let writes = std::cell::Cell::new(0);
            let result = toggled_fullscreen(bool_of(&props, "Fullscreen")).inspect(|_| {
                writes.set(writes.get() + 1);
            });
            assert!(result.is_err());
            assert_eq!(writes.get(), 0);
        }
    }

    #[test]
    fn missing_capability_props_default_to_unsupported() {
        let s = parse_state("p", &HashMap::new());
        assert!(!s.can_go_next);
        assert!(!s.can_go_previous);
        assert!(!s.can_seek);
        let malformed = props(&[("CanGoNext", Value::Str("yes".into()))]);
        assert!(!parse_state("p", &malformed).can_go_next);
    }

    fn props(pairs: &[(&str, Value<'_>)]) -> HashMap<String, OwnedValue> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.try_to_owned().unwrap()))
            .collect()
    }

    #[test]
    fn capabilities_require_control_and_report_only_present_features() {
        let player = props(&[("Shuffle", Value::Bool(true)), ("Volume", Value::F64(0.5))]);
        let caps = caps_from_props(&player, None, false, false, None);
        assert!(!caps.shuffle);
        assert!(!caps.loop_mode);
        assert!(!caps.volume);
        assert!(!caps.abs_volume);
        assert!(!caps.seek);

        let player = props(&[
            ("CanControl", Value::Bool(true)),
            ("Shuffle", Value::Bool(true)),
            ("Volume", Value::F64(0.5)),
        ]);
        let caps = caps_from_props(
            &player,
            None,
            false,
            false,
            Some(
                "<property name=\"Shuffle\" access=\"readwrite\"/><property name=\"Volume\" access=\"readwrite\"/>",
            ),
        );
        assert!(caps.shuffle);
        assert!(!caps.loop_mode);
        assert!(caps.volume);
        assert!(caps.abs_volume);
    }

    #[test]
    fn root_capabilities_fail_closed_without_true_properties() {
        let player = HashMap::new();
        let root = props(&[
            ("HasTrackList", Value::Bool(false)),
            ("CanSetFullscreen", Value::Bool(true)),
            ("Fullscreen", Value::Bool(false)),
        ]);
        let caps = caps_from_props(
            &player,
            Some(&root),
            true,
            true,
            Some("<property name=\"Fullscreen\" access=\"readwrite\"/>"),
        );
        assert!(!caps.queue);
        assert!(caps.fullscreen);
        // THE-494: playlist activation also requires CanControl on the player.
        assert!(!caps.playlists);

        let caps = caps_from_props(&player, None, false, false, None);
        assert!(!caps.queue);
        assert!(!caps.fullscreen);
    }

    #[test]
    fn capabilities_require_present_interfaces_and_report_player_flags() {
        let player = props(&[
            ("CanControl", Value::Bool(true)),
            ("CanSeek", Value::Bool(true)),
            ("Volume", Value::F64(f64::INFINITY)),
        ]);
        let root = props(&[
            ("HasTrackList", Value::Bool(true)),
            ("CanSetFullscreen", Value::Bool(false)),
        ]);
        let caps = caps_from_props(&player, Some(&root), false, false, None);
        assert!(!caps.playlists);
        assert!(!caps.queue);
        assert!(!caps.volume);
        assert!(caps.seek);
        assert!(!caps.fullscreen);

        let caps = caps_from_props(&player, Some(&root), true, true, None);
        assert!(caps.playlists);
        assert!(caps.queue);
    }

    #[test]
    fn tracklist_errors_distinguish_missing_from_rejected() {
        assert!(matches!(
            map_tracklist_error(zbus::fdo::Error::UnknownInterface("TrackList".into())),
            MediaError::Unsupported(_)
        ));
        assert!(matches!(
            map_tracklist_error(zbus::fdo::Error::UnknownProperty("Tracks".into())),
            MediaError::Unsupported(_)
        ));
        assert!(matches!(
            map_tracklist_error(zbus::fdo::Error::AccessDenied("denied".into())),
            MediaError::Backend(_)
        ));
    }

    #[test]
    fn tail_strips_prefix() {
        assert_eq!(tail("org.mpris.MediaPlayer2.spotify"), "spotify");
        assert_eq!(
            tail("org.mpris.MediaPlayer2.mpv.instance123"),
            "mpv.instance123"
        );
        assert_eq!(tail("weird"), "weird");
    }

    fn cands(pairs: &[(&str, PlaybackState)]) -> Vec<(String, PlaybackState)> {
        pairs.iter().map(|(b, s)| (b.to_string(), *s)).collect()
    }

    const MPV: &str = "org.mpris.MediaPlayer2.mpv.instance42";
    const MPD: &str = "org.mpris.MediaPlayer2.mpd";

    #[test]
    fn choose_priority_beats_a_playing_non_priority_player() {
        // mpd is playing, but the user pinned mpv → mpv wins even though it's paused.
        let c = cands(&[(MPD, PlaybackState::Playing), (MPV, PlaybackState::Paused)]);
        let got = choose_player(&c, &["mpv".to_string()], None);
        assert_eq!(got.as_deref(), Some(MPV));
    }

    #[test]
    fn choose_sticky_retained_while_active_over_another_playing() {
        // Both playing; we were already showing mpv → stay on mpv (no flicker).
        let c = cands(&[(MPD, PlaybackState::Playing), (MPV, PlaybackState::Playing)]);
        let got = choose_player(&c, &[], Some(MPV));
        assert_eq!(got.as_deref(), Some(MPV));
        // Paused counts as active too.
        let c = cands(&[(MPD, PlaybackState::Playing), (MPV, PlaybackState::Paused)]);
        let got = choose_player(&c, &[], Some(MPV));
        assert_eq!(got.as_deref(), Some(MPV));
    }

    #[test]
    fn choose_sticky_dropped_when_stopped_falls_through_to_playing() {
        // Sticky mpv went Stopped; mpd is playing → hand off to mpd.
        let c = cands(&[(MPD, PlaybackState::Playing), (MPV, PlaybackState::Stopped)]);
        let got = choose_player(&c, &[], Some(MPV));
        assert_eq!(got.as_deref(), Some(MPD));
    }

    #[test]
    fn choose_sticky_kept_when_present_but_nothing_playing() {
        // Nothing playing, but sticky mpd is still present → keep it (rule 4),
        // don't jump to the sorted-first mpd/mpv.
        let c = cands(&[(MPD, PlaybackState::Stopped), (MPV, PlaybackState::Paused)]);
        let got = choose_player(&c, &[], Some(MPV));
        assert_eq!(got.as_deref(), Some(MPV));
    }

    #[test]
    fn choose_first_present_when_idle_and_no_sticky() {
        // Deterministic: candidates are sorted, so the first is stable.
        let c = cands(&[(MPD, PlaybackState::Stopped), (MPV, PlaybackState::Stopped)]);
        let got = choose_player(&c, &[], None);
        assert_eq!(got.as_deref(), Some(MPD));
    }

    #[test]
    fn choose_empty_is_none() {
        assert_eq!(choose_player(&[], &["mpv".to_string()], Some(MPV)), None);
    }

    #[test]
    fn unreadable_priority_candidate_is_excluded() {
        let reads = vec![
            (
                MPV.to_string(),
                Err(MediaError::Backend("unreadable".into())),
            ),
            (
                MPD.to_string(),
                Ok(HashMap::from([(
                    "PlaybackStatus".into(),
                    Value::new("Playing").try_to_owned().unwrap(),
                )])),
            ),
        ];
        let candidates = readable_candidates(reads).unwrap();
        assert_eq!(
            choose_player(&candidates, &["mpv".to_string()], None).as_deref(),
            Some(MPD)
        );
    }

    #[test]
    fn all_unreadable_players_return_an_error() {
        let reads = vec![(
            MPV.to_string(),
            Err(MediaError::Backend("unreadable".into())),
        )];
        assert!(matches!(
            readable_candidates(reads),
            Err(MediaError::Backend(_))
        ));
    }

    #[test]
    fn no_mpris_players_remains_an_empty_candidate_list() {
        assert!(readable_candidates(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn parse_state_from_props() {
        // Build a Metadata dict the way MPRIS sends it (variant-wrapped values).
        let mut meta: HashMap<String, OwnedValue> = HashMap::new();
        meta.insert(
            "xesam:title".into(),
            Value::new("Get Lucky").try_to_owned().unwrap(),
        );
        meta.insert(
            "xesam:artist".into(),
            Value::new(vec!["Daft Punk".to_string()])
                .try_to_owned()
                .unwrap(),
        );
        meta.insert(
            "mpris:length".into(),
            Value::new(248_000_000i64).try_to_owned().unwrap(),
        );

        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        props.insert(
            "PlaybackStatus".into(),
            Value::new("Playing").try_to_owned().unwrap(),
        );
        props.insert("Metadata".into(), Value::new(meta).try_to_owned().unwrap());
        props.insert("Shuffle".into(), Value::new(true).try_to_owned().unwrap());
        props.insert("Volume".into(), Value::new(0.8f64).try_to_owned().unwrap());

        let s = parse_state("spotify", &props);
        assert_eq!(s.player, "spotify");
        assert_eq!(s.title, "Get Lucky");
        assert_eq!(s.artist, "Daft Punk");
        assert_eq!(s.state, PlaybackState::Playing);
        assert_eq!(s.length, Some(Duration::from_secs(248)));
        assert_eq!(s.shuffle, Some(true));
        assert_eq!(s.volume, Some(80));
        assert_eq!(s.now_playing(), "Daft Punk \u{2014} Get Lucky");
    }

    #[test]
    fn parse_state_peels_variant_wrapped_metadata() {
        // `Properties.GetAll` nests each value in a variant, so `Metadata` can
        // arrive as `v(a{sv})` rather than a bare `a{sv}`. `parse_state` must
        // peel that extra layer, else title/artist come back empty even though
        // the player is happily playing (the real-world "music not detected" bug).
        let mut meta: HashMap<String, OwnedValue> = HashMap::new();
        meta.insert(
            "xesam:title".into(),
            Value::new("The Rebel Path").try_to_owned().unwrap(),
        );
        meta.insert(
            "xesam:artist".into(),
            Value::new(vec!["P.T. Adamczyk".to_string()])
                .try_to_owned()
                .unwrap(),
        );
        // Wrap the metadata dict in an extra variant layer.
        let wrapped = Value::Value(Box::new(Value::new(meta)));

        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        props.insert(
            "PlaybackStatus".into(),
            Value::new("Playing").try_to_owned().unwrap(),
        );
        props.insert("Metadata".into(), wrapped.try_to_owned().unwrap());

        let s = parse_state("mpd", &props);
        assert_eq!(s.title, "The Rebel Path");
        assert_eq!(s.artist, "P.T. Adamczyk");
        assert_eq!(s.state, PlaybackState::Playing);
    }
}
