//! Private browser-preview forwards for remote (ssh) placements.
//!
//! A dev app listening on the workspace host's loopback is not reachable from
//! the client's browser, so open/copy used to refuse every remote placement.
//! This supervisor owns the point-to-point `ssh -N -L` children that make the
//! selected discovered service reachable on the *client's* loopback, bound to
//! the placement generation it was started for.
//!
//! Contract:
//! - one forward per `(worktree, remote_port)`, stopped when its worktree is
//!   left or the app quits; user-owned forwards live in
//!   `crate::forward` and are never touched here;
//! - the forward carries raw TCP only, so HTTP, WebSocket upgrades and HMR pass
//!   through unmodified and no control credential enters app traffic;
//! - a lookup succeeds only while the child is alive, the worktree matches and
//!   the placement generation is unchanged; anything else is a miss and the
//!   stale child is dropped (killed) on the spot;
//! - children are killed when dropped, so stop, worktree teardown and quit all
//!   clean up preview-owned resources.
//!
//! Dev servers see `Host: 127.0.0.1:<local_port>`. The local port prefers the
//! remote port so Vite/webpack HMR clients that derive their socket from the
//! page URL keep matching the server's configured origin; when the number is
//! taken locally the dev server's own public-host setting (for example Vite
//! `server.allowedHosts`/`server.hmr.clientPort`) must allow the remapped port.

use std::process::Stdio;

use thegn_core::placement::Placement;

/// One live preview forward.
struct Entry {
    worktree: String,
    remote_port: u16,
    generation: String,
    local_port: u16,
    child: tokio::process::Child,
}

impl Entry {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_port)
    }
}

/// A resolved, live preview forward handed to open/copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreviewForward {
    pub url: String,
    pub local_port: u16,
}

/// Event-loop local; mirrors `crate::forward::ForwardSupervisor`.
#[derive(Default)]
pub(crate) struct PreviewForwards {
    entries: Vec<Entry>,
}

impl PreviewForwards {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The live forward for `(worktree, remote_port)` at `generation`, if any.
    /// A dead child, a different generation or another worktree is a miss; a
    /// dead or stale entry for the same service is dropped.
    pub(crate) fn lookup(
        &mut self,
        worktree: &str,
        remote_port: u16,
        generation: &str,
    ) -> Option<PreviewForward> {
        self.entries.retain_mut(|e| {
            if e.worktree == worktree && e.remote_port == remote_port {
                e.generation == generation && e.alive()
            } else {
                true
            }
        });
        self.entries
            .iter()
            .find(|e| e.worktree == worktree && e.remote_port == remote_port)
            .map(|e| PreviewForward {
                url: e.url(),
                local_port: e.local_port,
            })
    }

    /// Ensure a forward to `remote_port` over `placement`'s ssh transport.
    /// Reuses a live forward for the same generation; replaces a dead or stale
    /// one. Unsupported placements return the reason, never a loopback URL.
    ///
    /// Must run inside the tokio runtime (children are tokio processes).
    pub(crate) fn ensure(
        &mut self,
        worktree: &str,
        placement: &Placement,
        remote_port: u16,
    ) -> Result<PreviewForward, String> {
        let ssh = placement.preview_transport()?;
        let generation = ssh.generation_key();
        self.ensure_with(worktree, &generation, remote_port, |local| {
            ssh.preview_forward_argv(local, remote_port)
        })
    }

    fn ensure_with(
        &mut self,
        worktree: &str,
        generation: &str,
        remote_port: u16,
        argv_for: impl FnOnce(u16) -> Vec<String>,
    ) -> Result<PreviewForward, String> {
        if let Some(live) = self.lookup(worktree, remote_port, generation) {
            return Ok(live);
        }
        let local_port = pick_local_port(remote_port)
            .map_err(|e| format!("no free local port for preview: {e}"))?;
        let argv = argv_for(local_port);
        let (cmd, rest) = argv.split_first().ok_or("empty forward command")?;
        let child = tokio::process::Command::new(cmd)
            .args(rest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("preview forward failed to start: {e}"))?;
        let entry = Entry {
            worktree: worktree.to_string(),
            remote_port,
            generation: generation.to_string(),
            local_port,
            child,
        };
        let out = PreviewForward {
            url: entry.url(),
            local_port,
        };
        self.entries.push(entry);
        Ok(out)
    }

    /// Stop every preview forward on `worktree` (placement stop or switch).
    pub(crate) fn stop_all_on(&mut self, worktree: &str) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.worktree != worktree);
        before - self.entries.len()
    }

    /// Keep only the selected preview forward for the active placement. This
    /// makes selection, placement changes and preview disablement lifecycle
    /// events; ordinary `[forward]` entries are owned by another supervisor.
    pub(crate) fn retain_selection(
        &mut self,
        worktree: Option<&str>,
        preview: Option<&crate::chrome::PreviewView>,
        ssh: Option<&thegn_core::placement::SshPlacement>,
    ) -> usize {
        let generation = ssh.map(thegn_core::placement::SshPlacement::generation_key);
        let before = self.entries.len();
        self.entries.retain(|entry| {
            worktree == Some(entry.worktree.as_str())
                && preview.is_some_and(|selected| {
                    selected.worktree == entry.worktree && selected.port == entry.remote_port
                })
                && generation.as_deref() == Some(entry.generation.as_str())
        });
        before - self.entries.len()
    }

    /// Drop everything (quit).
    pub(crate) fn shutdown_all(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// What open/copy should do for the selected preview target.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RemoteGate {
    /// Not a remote preview (or none selected): use the target's own URL.
    Local,
    /// A live private forward answered on the client's loopback: use this URL.
    Url(String),
    /// Do not open or copy anything; report this to the user.
    Message(String),
}

/// Decide open/copy for the selected preview. `kind` is the placement chip
/// kind (`Some` for any remote placement) and `ssh` its ssh transport, when it
/// has one. A remote target is never handed out as its host loopback URL.
///
/// Must run inside the tokio runtime when it has to start a forward.
pub(crate) fn gate(
    forwards: &mut PreviewForwards,
    preview: Option<&crate::chrome::PreviewView>,
    active_worktree: Option<&str>,
    placement_resolved: bool,
    kind: Option<&str>,
    ssh: Option<&thegn_core::placement::SshPlacement>,
) -> RemoteGate {
    let Some(preview) = preview else {
        return RemoteGate::Local;
    };
    if !placement_resolved {
        return RemoteGate::Message("Preview placement is still resolving".into());
    }
    if active_worktree != Some(preview.worktree.as_str()) {
        return RemoteGate::Message(
            "Selected preview does not belong to the active worktree".into(),
        );
    }
    let Some(kind) = kind else {
        return RemoteGate::Local;
    };
    let Some(ssh) = ssh else {
        return RemoteGate::Message(
            crate::preview::unavailable_action_message(true, Some(kind)).unwrap_or_default(),
        );
    };
    let placement = Placement::Ssh(ssh.clone());
    match forwards.ensure(&preview.worktree, &placement, preview.port) {
        Ok(fwd) if listening(fwd.local_port) => RemoteGate::Url(fwd.url),
        Ok(_) => RemoteGate::Message(
            "Preview forward starting; try again once the connection is up".into(),
        ),
        Err(error) => RemoteGate::Message(error),
    }
}

/// Whether something already accepts on the client loopback port. A refused
/// loopback connect returns immediately, so this never stalls the loop.
fn listening(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::time::Duration::from_millis(50),
    )
    .is_ok()
}

/// Prefer the remote port number locally, else an OS-assigned loopback port.
/// The bind is released before ssh binds it; `ExitOnForwardFailure=yes` turns a
/// lost race into a dead child, which `lookup` reports as a miss.
fn pick_local_port(preferred: u16) -> std::io::Result<u16> {
    if preferred != 0 && std::net::TcpListener::bind(("127.0.0.1", preferred)).is_ok() {
        return Ok(preferred);
    }
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(l.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleeper(_: u16) -> Vec<String> {
        vec!["sleep".into(), "30".into()]
    }

    fn exits(_: u16) -> Vec<String> {
        vec!["true".into()]
    }

    #[tokio::test]
    async fn live_forward_resolves_to_client_loopback_and_reuses() {
        let mut f = PreviewForwards::new();
        let a = f.ensure_with("/wt", "g1", 5173, sleeper).unwrap();
        assert!(a.url.starts_with("http://127.0.0.1:"), "{}", a.url);
        let b = f.ensure_with("/wt", "g1", 5173, sleeper).unwrap();
        assert_eq!(a, b, "same generation reuses the live child");
        assert_eq!(f.len(), 1);
    }

    #[tokio::test]
    async fn missing_wrong_workspace_and_stale_generation_are_misses() {
        let mut f = PreviewForwards::new();
        assert!(f.lookup("/wt", 5173, "g1").is_none(), "missing forward");
        f.ensure_with("/wt", "g1", 5173, sleeper).unwrap();
        assert!(f.lookup("/other", 5173, "g1").is_none(), "wrong workspace");
        assert!(f.lookup("/wt", 3000, "g1").is_none(), "wrong service");
        assert!(f.lookup("/wt", 5173, "g2").is_none(), "stale generation");
        assert_eq!(f.len(), 0, "stale child is dropped, not kept");
    }

    #[tokio::test]
    async fn restart_of_the_forward_child_is_a_miss_then_reconnects() {
        let mut f = PreviewForwards::new();
        f.ensure_with("/wt", "g1", 5173, exits).unwrap();
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if f.entries[0].child.try_wait().ok().flatten().is_some() {
                break;
            }
        }
        assert!(
            f.lookup("/wt", 5173, "g1").is_none(),
            "dead child is a miss"
        );
        let again = f.ensure_with("/wt", "g1", 5173, sleeper).unwrap();
        assert_eq!(f.lookup("/wt", 5173, "g1"), Some(again));
    }

    #[tokio::test]
    async fn stop_and_teardown_remove_only_preview_owned_entries() {
        let mut f = PreviewForwards::new();
        f.ensure_with("/a", "g", 1000, sleeper).unwrap();
        f.ensure_with("/a", "g", 1001, sleeper).unwrap();
        f.ensure_with("/b", "g", 1000, sleeper).unwrap();
        assert_eq!(f.stop_all_on("/a"), 2);
        assert_eq!(f.stop_all_on("/a"), 0);
        assert_eq!(f.len(), 1);
        assert!(
            f.lookup("/b", 1000, "g").is_some(),
            "other workspace untouched"
        );
        f.shutdown_all();
        assert_eq!(f.len(), 0);
    }

    #[tokio::test]
    async fn selection_change_and_placement_change_drop_preview_children() {
        let mut f = PreviewForwards::new();
        let selected = crate::chrome::PreviewView {
            worktree: "/a".into(),
            port: 5173,
            url: "http://localhost:5173".into(),
            source: thegn_core::preview::PortHintSource::PaneOutput,
            status: thegn_core::preview::PreviewStatus::Up,
        };
        let ssh = thegn_core::placement::SshPlacement::plain(
            "build-host-1".into(),
            22,
            false,
            thegn_core::placement::TransportKind::Ssh,
        );
        let generation = ssh.generation_key();
        f.ensure_with("/a", &generation, 5173, sleeper).unwrap();
        f.ensure_with("/a", &generation, 3000, sleeper).unwrap();
        assert_eq!(
            f.retain_selection(Some("/a"), Some(&selected), Some(&ssh)),
            1
        );
        assert_eq!(f.len(), 1, "only the selected service remains active");

        let changed_ssh = thegn_core::placement::SshPlacement::plain(
            "build-host-2".into(),
            22,
            false,
            thegn_core::placement::TransportKind::Ssh,
        );
        assert_eq!(
            f.retain_selection(Some("/a"), Some(&selected), Some(&changed_ssh)),
            1
        );
        assert_eq!(f.len(), 0, "a changed placement generation is torn down");

        f.ensure_with("/a", &generation, 5173, sleeper).unwrap();
        assert_eq!(f.retain_selection(Some("/a"), None, Some(&ssh)), 1);
        assert_eq!(f.len(), 0, "a deselected preview is torn down");
    }

    #[tokio::test]
    async fn unsupported_placements_report_instead_of_forwarding() {
        let mut f = PreviewForwards::new();
        let err = f.ensure("/wt", &Placement::Local, 5173).unwrap_err();
        assert!(err.contains("local placement"), "{err}");
        assert_eq!(f.len(), 0);
    }

    #[tokio::test]
    async fn gate_never_returns_the_host_loopback_url() {
        let mut f = PreviewForwards::new();
        let view = crate::chrome::PreviewView {
            worktree: "/wt".into(),
            port: 5173,
            url: "http://localhost:5173".into(),
            source: thegn_core::preview::PortHintSource::PaneOutput,
            status: thegn_core::preview::PreviewStatus::Up,
        };
        assert_eq!(
            gate(&mut f, Some(&view), Some("/wt"), true, None, None),
            RemoteGate::Local
        );
        assert_eq!(
            gate(&mut f, None, Some("/wt"), true, Some("ssh"), None),
            RemoteGate::Local
        );
        match gate(&mut f, Some(&view), Some("/wt"), true, Some("sprite"), None) {
            RemoteGate::Message(m) => assert!(m.contains("sprite placement"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(f.len(), 0, "unsupported provider starts nothing");
    }

    #[test]
    fn unresolved_or_mismatched_placement_never_returns_a_preview_url() {
        let mut f = PreviewForwards::new();
        let view = crate::chrome::PreviewView {
            worktree: "/destination".into(),
            port: 5173,
            url: "http://localhost:5173".into(),
            source: thegn_core::preview::PortHintSource::PaneOutput,
            status: thegn_core::preview::PreviewStatus::Up,
        };
        assert!(matches!(
            gate(&mut f, Some(&view), Some("/destination"), false, None, None),
            RemoteGate::Message(_)
        ));
        assert!(matches!(
            gate(&mut f, Some(&view), Some("/other"), true, Some("ssh"), None),
            RemoteGate::Message(_)
        ));
        assert_eq!(f.len(), 0);
    }

    #[test]
    fn local_port_prefers_the_remote_number_then_falls_back() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let taken = held.local_addr().unwrap().port();
        let got = pick_local_port(taken).unwrap();
        assert_ne!(got, taken);
        drop(held);
        assert_eq!(pick_local_port(taken).unwrap(), taken);
    }
}
