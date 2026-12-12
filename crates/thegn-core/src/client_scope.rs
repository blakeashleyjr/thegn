//! Pure client/server placement resolution for client-visible surfaces.

use crate::config::{ClientScopeConfig, Scope};

/// A surface whose work may run on the client host, server host, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    PerfMonitor,
    Media,
    Notifications,
    Clipboard,
    Open,
    Appearance,
    Voice,
    Presence,
}

/// Whether the client and server are known to share a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRelation {
    Same,
    Different,
    Unknown,
}

/// Determine whether a control connection reaches the client's own host.
///
/// Unix sockets are necessarily local to the client process, so their
/// relation is `Same` even when either side has no host identity. Network
/// transports compare the opaque IDs supplied by each host; a missing ID
/// (including one from an older daemon) leaves the relation `Unknown`.
pub fn host_relation(
    unix_socket: bool,
    client_host_id: Option<&str>,
    server_host_id: Option<&str>,
) -> HostRelation {
    if unix_socket {
        return HostRelation::Same;
    }

    match (client_host_id, server_host_id) {
        (Some(client), Some(server)) if client == server => HostRelation::Same,
        (Some(_), Some(_)) => HostRelation::Different,
        _ => HostRelation::Unknown,
    }
}

/// The host or hosts selected for a surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Local,
    Remote,
    Both,
}

/// Resolve a configured surface scope relative to the client.
///
/// `both` is meaningful only for the performance monitor. When the hosts are
/// the same or their relation is unknown, it resolves to the local host so a
/// single operation is always selected.
pub fn resolve(surface: Surface, scopes: &ClientScopeConfig, relation: HostRelation) -> Target {
    let scope = match surface {
        Surface::PerfMonitor => scopes.perf_monitor,
        Surface::Media => scopes.media,
        Surface::Notifications => scopes.notifications,
        Surface::Clipboard => scopes.clipboard,
        Surface::Open => scopes.open,
        Surface::Appearance => scopes.appearance,
        Surface::Voice => scopes.voice,
        Surface::Presence => scopes.presence,
    };

    match scope {
        Scope::Client => Target::Local,
        Scope::Server => Target::Remote,
        Scope::Both if surface == Surface::PerfMonitor && relation == HostRelation::Different => {
            Target::Both
        }
        Scope::Both => Target::Local,
    }
}

#[cfg(test)]
mod tests {
    use super::{HostRelation, Surface, Target, host_relation, resolve};
    use crate::config::{ClientConfig, ClientScopeConfig, Scope};

    #[test]
    fn client_config_defaults_and_round_trips_through_toml() {
        let defaults = ClientConfig::default();
        assert_eq!(defaults.host_label, "");
        assert!(defaults.report_presence);
        assert_eq!(defaults.consent.clipboard.as_str(), "ask");
        assert_eq!(defaults.consent.notify.as_str(), "ask");
        assert_eq!(defaults.consent.open.as_str(), "ask");
        assert!(defaults.consent.open_roots.is_empty());
        assert_eq!(defaults.scope.perf_monitor.as_str(), "server");
        assert_eq!(defaults.scope.media.as_str(), "server");
        assert_eq!(defaults.scope.notifications.as_str(), "server");
        assert_eq!(defaults.scope.clipboard.as_str(), "server");
        assert_eq!(defaults.scope.open.as_str(), "server");
        assert_eq!(defaults.scope.appearance.as_str(), "server");
        assert_eq!(defaults.scope.voice.as_str(), "server");
        assert_eq!(defaults.scope.presence.as_str(), "server");

        let source = r#"
host_label = "laptop"
report_presence = false

[consent]
clipboard = "allow"
notify = "deny"
open = "ask"
open_roots = ["/home/example/docs"]

[scope]
perf_monitor = "both"
media = "client"
"#;
        let parsed: ClientConfig = toml::from_str(source).expect("valid client config");
        let encoded = toml::to_string(&parsed).expect("serialize client config");
        let round_tripped: ClientConfig =
            toml::from_str(&encoded).expect("parse serialized client config");
        assert_eq!(round_tripped, parsed);
    }

    #[test]
    fn both_perf_monitor_only_fans_out_when_hosts_are_different() {
        let scopes = ClientScopeConfig {
            perf_monitor: Scope::Both,
            ..ClientScopeConfig::default()
        };
        assert_eq!(
            resolve(Surface::PerfMonitor, &scopes, HostRelation::Different),
            Target::Both
        );
        assert_eq!(
            resolve(Surface::PerfMonitor, &scopes, HostRelation::Same),
            Target::Local
        );
        assert_eq!(
            resolve(Surface::PerfMonitor, &scopes, HostRelation::Unknown),
            Target::Local
        );
    }

    #[test]
    fn client_and_server_scopes_select_one_target_for_every_relation() {
        let relations = [
            HostRelation::Same,
            HostRelation::Different,
            HostRelation::Unknown,
        ];
        for relation in relations {
            assert_eq!(
                resolve(
                    Surface::Media,
                    &ClientScopeConfig {
                        media: Scope::Client,
                        ..ClientScopeConfig::default()
                    },
                    relation
                ),
                Target::Local
            );
            assert_eq!(
                resolve(Surface::Media, &ClientScopeConfig::default(), relation),
                Target::Remote
            );
        }
    }

    #[test]
    fn non_perf_surfaces_never_return_both() {
        let surfaces = [
            Surface::Media,
            Surface::Notifications,
            Surface::Clipboard,
            Surface::Open,
            Surface::Appearance,
            Surface::Voice,
            Surface::Presence,
        ];
        let scopes = ClientScopeConfig {
            media: Scope::Both,
            notifications: Scope::Both,
            clipboard: Scope::Both,
            open: Scope::Both,
            appearance: Scope::Both,
            voice: Scope::Both,
            presence: Scope::Both,
            ..ClientScopeConfig::default()
        };
        for surface in surfaces {
            for relation in [
                HostRelation::Same,
                HostRelation::Different,
                HostRelation::Unknown,
            ] {
                assert_ne!(resolve(surface, &scopes, relation), Target::Both);
            }
        }
    }

    #[test]
    fn resolver_truth_table_covers_each_surface_scope_and_host_relation() {
        let surfaces = [
            Surface::PerfMonitor,
            Surface::Media,
            Surface::Notifications,
            Surface::Clipboard,
            Surface::Open,
            Surface::Appearance,
            Surface::Voice,
            Surface::Presence,
        ];
        let relations = [
            HostRelation::Same,
            HostRelation::Different,
            HostRelation::Unknown,
        ];
        for surface in surfaces {
            for scope in [Scope::Client, Scope::Server, Scope::Both] {
                let scopes = ClientScopeConfig {
                    perf_monitor: if surface == Surface::PerfMonitor {
                        scope
                    } else {
                        Scope::Server
                    },
                    media: if surface == Surface::Media {
                        scope
                    } else {
                        Scope::Server
                    },
                    notifications: if surface == Surface::Notifications {
                        scope
                    } else {
                        Scope::Server
                    },
                    clipboard: if surface == Surface::Clipboard {
                        scope
                    } else {
                        Scope::Server
                    },
                    open: if surface == Surface::Open {
                        scope
                    } else {
                        Scope::Server
                    },
                    appearance: if surface == Surface::Appearance {
                        scope
                    } else {
                        Scope::Server
                    },
                    voice: if surface == Surface::Voice {
                        scope
                    } else {
                        Scope::Server
                    },
                    presence: if surface == Surface::Presence {
                        scope
                    } else {
                        Scope::Server
                    },
                };
                for relation in relations {
                    let expected = match scope {
                        Scope::Client => Target::Local,
                        Scope::Server => Target::Remote,
                        Scope::Both
                            if surface == Surface::PerfMonitor
                                && relation == HostRelation::Different =>
                        {
                            Target::Both
                        }
                        Scope::Both => Target::Local,
                    };
                    assert_eq!(resolve(surface, &scopes, relation), expected);
                }
            }
        }
    }

    #[test]
    fn host_relation_uses_socket_locality_and_network_host_ids() {
        assert_eq!(host_relation(true, None, None), HostRelation::Same);
        assert_eq!(
            host_relation(true, Some("client"), Some("other")),
            HostRelation::Same
        );
        assert_eq!(
            host_relation(false, Some("host-a"), Some("host-a")),
            HostRelation::Same
        );
        assert_eq!(
            host_relation(false, Some("host-a"), Some("host-b")),
            HostRelation::Different
        );
        assert_eq!(
            host_relation(false, Some("host-a"), None),
            HostRelation::Unknown
        );
        assert_eq!(
            host_relation(false, None, Some("host-a")),
            HostRelation::Unknown
        );
        assert_eq!(host_relation(false, None, None), HostRelation::Unknown);
    }
}
