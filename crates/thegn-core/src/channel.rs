//! Release-channel capability registry — the single source of truth for which
//! subsystems are shippable in the **stable** pre-alpha and which are gated to
//! the **dev** channel.
//!
//! thegn ships as one binary; the [`Channel`] it runs in is resolved once at
//! startup by [`ChannelInputs::resolve`] (the installed instance, its `channel`
//! config key, `THEGN_CHANNEL`, the `dev` Cargo feature default) and installed
//! into a lock-free holder by the host. This module stays substrate-free and
//! pure so it can be reused everywhere and exhaustively unit-tested (it feeds
//! the core's 95% coverage gate):
//!
//! - [`Feature`] enumerates the cross-cutting subsystems that are gated.
//! - [`Feature::stability`] classifies each as [`Stability::Stable`] or
//!   [`Stability::Experimental`] — the experimental set is the one thing that
//!   changes as a subsystem graduates.
//! - [`Feature::allowed_in`] answers "may this run in that channel?"
//!   (experimental ⇒ dev-only; stable ⇒ everywhere).
//!
//! Enforcement lives at the edges — [`crate::config::Config::clamp_to_channel`]
//! neutralises disallowed toggles at config load, and the host hides the
//! matching UI/CLI surfaces — never by compiling code out (that would fight the
//! "additive / always-fallback" architecture).

use std::fmt;

use crate::config::{config_enum, config_warn};
use crate::instance::LocalInstance;

/// The release channel a running thegn is operating in.
///
/// `Stable` is the default for the regular pre-alpha build; `Dev` unlocks the
/// experimental subsystems. Resolution (env / Cargo feature) is a host concern;
/// this enum is just the resolved value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Channel {
    /// The regular pre-alpha shell: experimental features are inert + hidden.
    #[default]
    Stable,
    /// The dev build: every feature is available.
    Dev,
}

impl Channel {
    /// The channel's canonical lowercase name (`"stable"` / `"dev"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Dev => "dev",
        }
    }

    /// Parse a channel name case-insensitively. Accepts `stable`/`dev` (and the
    /// common alias `experimental` for `dev`); anything else is `None` so the
    /// caller can fall back to its default rather than silently guess.
    pub fn parse(s: &str) -> Option<Channel> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stable" | "release" => Some(Channel::Stable),
            "dev" | "experimental" => Some(Channel::Dev),
            _ => None,
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

config_enum! {
    /// `channel` in an instance's own `config.toml`: the release channel that
    /// instance runs in, instead of its default.
    pub enum ReleaseChannel: "channel" {
        Stable = "stable" | "release",
        Dev = "dev" | "experimental",
    } default = Stable;
}

impl From<ReleaseChannel> for Channel {
    fn from(value: ReleaseChannel) -> Self {
        match value {
            ReleaseChannel::Stable => Channel::Stable,
            ReleaseChannel::Dev => Channel::Dev,
        }
    }
}

/// The `channel` key of a `config.toml` body. `None` when the key is absent or
/// is not a known channel, or the body does not parse: config admission reports
/// those, and an unreadable opt-in must never unlock the dev channel.
pub fn configured_channel(body: &str) -> Option<Channel> {
    let table: toml::Table = body.parse().ok()?;
    ReleaseChannel::from_str_any(table.get("channel")?.as_str()?).map(Channel::from)
}

/// Everything the release channel is resolved from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelInputs {
    /// The installed instance whose state this process uses; `None` for
    /// throwaway roots (tests, `just start-dev`, `XDG_STATE_HOME=/tmp/x`).
    pub instance: Option<LocalInstance>,
    /// `channel` from that instance's own `config.toml`.
    pub config: Option<Channel>,
    /// `THEGN_CHANNEL`, when it names a channel.
    pub env: Option<Channel>,
    /// The channel this binary was compiled for.
    pub compiled: Channel,
}

/// The outcome of [`ChannelInputs::resolve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelResolution {
    pub channel: Channel,
    /// The instance that fixed the channel; `None` when `THEGN_CHANNEL` was
    /// free to choose it.
    pub pinned_by: Option<LocalInstance>,
    /// A `THEGN_CHANNEL` value that contradicted the instance and was ignored.
    pub ignored_env: Option<Channel>,
}

impl ChannelInputs {
    /// Resolve the channel. An installed instance decides its own: its
    /// `channel` key, else its default (stable → stable, dev → dev). An
    /// inherited `THEGN_CHANNEL` cannot change it, so a variable leaked from a
    /// dev pane never enables dev features on stable data.
    ///
    /// Without an installed instance the order is `THEGN_CHANNEL`, the
    /// `channel` key, the compiled default. The compiled default never
    /// overrides an installed instance: a dev-feature binary on stable data
    /// still runs stable unless that instance's config opts in.
    pub fn resolve(self) -> ChannelResolution {
        let Some(instance) = self.instance else {
            return ChannelResolution {
                channel: self.env.or(self.config).unwrap_or(self.compiled),
                pinned_by: None,
                ignored_env: None,
            };
        };
        let channel = self.config.unwrap_or_else(|| instance.default_channel());
        ChannelResolution {
            channel,
            pinned_by: Some(instance),
            // Any disagreement is reported, including a variable that matches
            // the instance default but not its configured channel.
            ignored_env: self.env.filter(|env| *env != channel),
        }
    }
}

/// A feature's release maturity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stability {
    /// Shippable in the regular pre-alpha.
    Stable,
    /// Dev-channel only — WIP surfaces, incomplete backends, or strictly
    /// additive AI that the shell must never hard-depend on.
    Experimental,
}

/// The cross-cutting subsystems whose availability the release channel governs.
///
/// Only subsystems that need gating appear here — the AI-free workspace shell
/// (git, panes, sidebar, sessions, panel, CLI merge/land/integrate, built-in sandbox
/// backends, …) is unconditionally [`Stable`](Stability::Stable) and is not
/// enumerated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Feature {
    /// The remote surface: remote worktrees over SSH/mosh (`[sandbox.remote]`,
    /// `[env.*] placement = "ssh"`), Kubernetes placements
    /// (`[env.*] placement = "k8s"`) and the direct-iroh control listener
    /// (`serve --iroh-direct`, `serve --iroh-relay`, `pair direct`). Graduated to
    /// [`Stable`](Stability::Stable) with remote offload (THE-2633): the clamp
    /// keeps all of it. Direct mode and pairing run on stable; relay mode has
    /// an additional dev-only gate until M-POL-15. The gate stays so the verbs
    /// remain intent-tagged and doctor can report it.
    Remote,
    /// Cloud execution providers (Sprites / Vercel / Fly / DO / VPS / Machine0 /
    /// Daytona / custom) and the managed host pool (`[host.*]`, `thegn host`).
    /// Graduated to [`Stable`](Stability::Stable) with remote offload
    /// (THE-2633): the config clamp keeps every provider env and `[host.*]`.
    /// The env wizard and `thegn fleet` still offer only the kinds
    /// `EnvProviderKind::stable_channel` names (Sprites and Vercel) on stable;
    /// that is their own guard, not this gate.
    Providers,
    /// The multi-host placement / host-as-resource engine (`[placement]`,
    /// `thegn placement`). Stable since remote offload graduated (THE-2633).
    Placement,
    /// Voice dictation (`[voice]`): stable, opt-in by config.
    Voice,
    /// Resident plugin app tabs (`AppTab` contributions, plugin ids in `[apps]`).
    PluginApps,
    /// The Lead meta agent (`[lead]`): a hosted agent CLI in a global tab.
    Lead,
    /// Config-defined, shipped and recipe sandbox backends; live fork.
    /// Added by WS00-P1-01; gating owned by WS02-P4-01 (and WS07-P5-03 for fork).
    SandboxBackends,
    /// Landlock + seccomp confinement helper on bwrap/systemd/landlock.
    /// Added by WS00-P1-01; gating owned by WS03-P2-03b.
    LinuxConfine,
    /// `network = "allowlist"`, presets, approvals, brokering, external proxies.
    /// Added by WS00-P1-01; gating owned by WS04-P1-09.
    EgressProxy,
    /// macOS Seatbelt backend. Added by WS00-P1-01; gating owned by WS05-P2-06.
    Seatbelt,
    /// Windows MXC isolation backend. Added by WS00-P1-01; gating owned by
    /// WS06-P4-05.
    WinIsolation,
    /// Sandbox-backend plugins. Added by WS00-P1-01; gating owned by WS10-P8-04.
    PluginBackends,
    /// Per-agent presets applied at launch. Added by WS00-P1-01; gating owned by
    /// WS11-P1-07.
    AgentPresets,
    /// Private-copy workspaces (`workspace.mode = "private-copy"`). Added by
    /// WS00-P1-01; gating owned by WS11 (THE-791 gate 2).
    PrivateCopy,
    /// In-pane escalation requests. Added by WS00-P1-01; gating owned by WS11.
    Escalation,
    /// Agent-only cloud workers; stable only after the Claude Cloud worker
    /// adapter and live release proofs are complete (THE-2868).
    CloudWorkers,
}

impl Feature {
    /// Every gated feature, for exhaustive iteration (e.g. the `doctor` table
    /// and the config clamp). Order is stable and display-friendly.
    pub const ALL: [Feature; 16] = [
        Feature::Remote,
        Feature::Providers,
        Feature::Placement,
        Feature::Voice,
        Feature::PluginApps,
        Feature::Lead,
        Feature::SandboxBackends,
        Feature::LinuxConfine,
        Feature::EgressProxy,
        Feature::Seatbelt,
        Feature::WinIsolation,
        Feature::PluginBackends,
        Feature::AgentPresets,
        Feature::PrivateCopy,
        Feature::Escalation,
        Feature::CloudWorkers,
    ];

    /// The sandbox + remote programme features added together by WS00-P1-01.
    /// Each stays [`Stability::Experimental`] until its owner item graduates it;
    /// until then the clamp neutralises nothing for them and doctor reports them
    /// as not yet implemented.
    pub const PROGRAMME: [Feature; 9] = [
        Feature::SandboxBackends,
        Feature::LinuxConfine,
        Feature::EgressProxy,
        Feature::Seatbelt,
        Feature::WinIsolation,
        Feature::PluginBackends,
        Feature::AgentPresets,
        Feature::PrivateCopy,
        Feature::Escalation,
    ];

    /// The feature's stable identifier (matches the docs / doctor output).
    pub const fn id(self) -> &'static str {
        match self {
            Feature::Remote => "remote",
            Feature::Providers => "providers",
            Feature::Placement => "placement",
            Feature::Voice => "voice",
            Feature::PluginApps => "plugin_apps",
            Feature::Lead => "lead",
            Feature::SandboxBackends => "sandbox_backends",
            Feature::LinuxConfine => "linux_confine",
            Feature::EgressProxy => "egress_proxy",
            Feature::Seatbelt => "seatbelt",
            Feature::WinIsolation => "win_isolation",
            Feature::PluginBackends => "plugin_backends",
            Feature::AgentPresets => "agent_presets",
            Feature::PrivateCopy => "private_copy",
            Feature::Escalation => "escalation",
            Feature::CloudWorkers => "cloud_workers",
        }
    }

    /// The feature's release maturity. Changing this line is how a subsystem
    /// graduates from dev-only to shippable.
    pub const fn stability(self) -> Stability {
        match self {
            // Remote offload graduated (THE-2633): the whole remote surface
            // (SSH, k8s, direct iroh), every provider env plus `[host.*]`, and
            // placement ship on stable. Nothing for them is clamped or refused.
            Feature::Remote | Feature::Providers | Feature::Placement => Stability::Stable,
            // The confirmed experimental set for the pre-alpha.
            Feature::Lead => Stability::Experimental,
            // The sandbox + remote programme (WS00-P1-01): experimental until each
            // owner item graduates its feature.
            Feature::SandboxBackends
            | Feature::LinuxConfine
            | Feature::EgressProxy
            | Feature::Seatbelt
            | Feature::WinIsolation
            | Feature::PluginBackends
            | Feature::AgentPresets
            | Feature::PrivateCopy
            | Feature::Escalation => Stability::Experimental,
            Feature::CloudWorkers => Stability::Experimental,
            // Voice graduated (2026-11-25): shippable on stable, still opt-in
            // via `[voice] enabled = true` and a model pull.
            Feature::PluginApps | Feature::Voice => Stability::Stable,
        }
    }

    /// Whether this feature may run in `channel`. Experimental features are
    /// dev-only; stable features run everywhere.
    pub const fn allowed_in(self, channel: Channel) -> bool {
        match self.stability() {
            Stability::Stable => true,
            Stability::Experimental => matches!(channel, Channel::Dev),
        }
    }
}

/// Whether the Lead may run: always on dev; on stable only when the effective
/// config carries the in-app setup's explicit `[lead] preview = true` opt-in.
/// The single predicate behind the config clamp, the sidebar readiness reason
/// and (through the clamp) `thegn lead login`.
pub fn lead_enabled(cfg: &crate::config::Config, channel: Channel) -> bool {
    Feature::Lead.allowed_in(channel) || cfg.lead.as_ref().is_some_and(|lead| lead.preview)
}

impl fmt::Display for Feature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(
        instance: Option<LocalInstance>,
        config: Option<Channel>,
        env: Option<Channel>,
        compiled: Channel,
    ) -> ChannelResolution {
        ChannelInputs {
            instance,
            config,
            env,
            compiled,
        }
        .resolve()
    }

    #[test]
    fn installed_instance_decides_its_channel_over_the_environment() {
        use Channel::{Dev, Stable};
        let stable = Some(LocalInstance::Stable);
        let dev = Some(LocalInstance::Dev);
        // (instance, config, env) -> (channel, ignored env)
        for (instance, config, env, channel, ignored) in [
            (stable, None, None, Stable, None),
            (stable, None, Some(Stable), Stable, None),
            (stable, None, Some(Dev), Stable, Some(Dev)),
            (stable, Some(Dev), None, Dev, None),
            (stable, Some(Dev), Some(Dev), Dev, None),
            (stable, Some(Stable), Some(Dev), Stable, Some(Dev)),
            (dev, None, None, Dev, None),
            (dev, None, Some(Dev), Dev, None),
            (dev, None, Some(Stable), Dev, Some(Stable)),
            (dev, Some(Stable), Some(Dev), Stable, Some(Dev)),
            (stable, Some(Dev), Some(Stable), Dev, Some(Stable)),
        ] {
            for compiled in [Stable, Dev] {
                let got = inputs(instance, config, env, compiled);
                assert_eq!(
                    (got.channel, got.ignored_env, got.pinned_by),
                    (channel, ignored, instance),
                    "{instance:?} config={config:?} env={env:?} compiled={compiled:?}"
                );
            }
        }
    }

    #[test]
    fn unnamed_roots_keep_the_environment_override() {
        use Channel::{Dev, Stable};
        for (instance, compiled) in [(None, Stable), (None, Dev)] {
            for env in [Stable, Dev] {
                let got = inputs(instance, None, Some(env), compiled);
                assert_eq!((got.channel, got.pinned_by), (env, None));
                assert_eq!(got.ignored_env, None);
            }
            assert_eq!(inputs(instance, None, None, compiled).channel, compiled);
            assert_eq!(inputs(instance, Some(Dev), None, compiled).channel, Dev);
        }
    }

    #[test]
    fn configured_channel_reads_only_a_valid_root_key() {
        assert_eq!(configured_channel("channel = \"dev\""), Some(Channel::Dev));
        assert_eq!(
            configured_channel("channel = 'release'\n[ui]\n"),
            Some(Channel::Stable)
        );
        for body in [
            "",
            "channel = \"nightly\"",
            "channel = true",
            "[update]\nchannel = \"dev\"",
            "channel = \"dev\"\nbroken = ",
        ] {
            assert_eq!(configured_channel(body), None, "{body:?}");
        }
    }

    #[test]
    fn channel_roundtrips_and_aliases() {
        assert_eq!(Channel::default(), Channel::Stable);
        assert_eq!(Channel::parse("stable"), Some(Channel::Stable));
        assert_eq!(Channel::parse("RELEASE"), Some(Channel::Stable));
        assert_eq!(Channel::parse(" Dev "), Some(Channel::Dev));
        assert_eq!(Channel::parse("experimental"), Some(Channel::Dev));
        assert_eq!(Channel::parse("nope"), None);
        assert_eq!(Channel::Stable.as_str(), "stable");
        assert_eq!(Channel::Dev.to_string(), "dev");
    }

    #[test]
    fn experimental_features_are_dev_only() {
        for f in Feature::ALL
            .into_iter()
            .filter(|f| f.stability() == Stability::Experimental)
        {
            assert!(
                !f.allowed_in(Channel::Stable),
                "{f} must be denied in stable"
            );
            assert!(f.allowed_in(Channel::Dev), "{f} must be allowed in dev");
        }
    }

    #[test]
    fn lead_enabled_table() {
        use crate::config::Config;
        use crate::config_lead::LeadConfig;

        let with = |preview: bool| Config {
            lead: Some(LeadConfig {
                preview,
                ..Default::default()
            }),
            ..Config::default()
        };
        let cases = [
            (Config::default(), true, false),
            (with(false), true, false),
            (with(true), true, true),
        ];
        for (cfg, dev, stable) in cases {
            assert_eq!(lead_enabled(&cfg, Channel::Dev), dev);
            assert_eq!(lead_enabled(&cfg, Channel::Stable), stable);
        }
    }

    #[test]
    fn voice_is_stable_but_opt_in() {
        assert_eq!(Feature::Voice.stability(), Stability::Stable);
        assert!(Feature::Voice.allowed_in(Channel::Stable));
        assert!(!crate::config::Config::default().voice.enabled);
    }

    #[test]
    fn all_is_exhaustive_and_ids_unique() {
        // ALL must cover every variant so the clamp/doctor never miss one.
        // (Compile-time exhaustiveness is enforced by `stability`'s match; this
        // guards ALL against drift.)
        assert_eq!(Feature::ALL.len(), 16);
        assert_eq!(Feature::Lead.id(), "lead");
        assert_eq!(Feature::Lead.stability(), Stability::Experimental);
        let mut ids: Vec<&str> = Feature::ALL.iter().map(|f| f.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), Feature::ALL.len(), "feature ids must be unique");
    }

    #[test]
    fn channel_availability_follows_feature_stability() {
        let denied = Feature::ALL
            .iter()
            .filter(|f| !f.allowed_in(Channel::Stable))
            .count();
        let experimental = Feature::ALL
            .iter()
            .filter(|f| f.stability() == Stability::Experimental)
            .count();
        assert_eq!(denied, experimental);
        for f in Feature::ALL {
            assert_eq!(
                f.allowed_in(Channel::Stable),
                f.stability() == Stability::Stable,
                "stable availability should follow {f}'s stability"
            );
        }
        let allowed = Feature::ALL
            .iter()
            .filter(|f| f.allowed_in(Channel::Dev))
            .count();
        assert_eq!(allowed, Feature::ALL.len());
    }

    #[test]
    fn new_programme_features_are_experimental() {
        let ids: Vec<&str> = Feature::PROGRAMME.iter().map(|f| f.id()).collect();
        assert_eq!(
            ids,
            [
                "sandbox_backends",
                "linux_confine",
                "egress_proxy",
                "seatbelt",
                "win_isolation",
                "plugin_backends",
                "agent_presets",
                "private_copy",
                "escalation",
            ]
        );
        for f in Feature::PROGRAMME {
            assert_eq!(f.stability(), Stability::Experimental, "{f}");
            assert!(
                !f.allowed_in(Channel::Stable),
                "{f} must be denied in stable"
            );
            assert!(f.allowed_in(Channel::Dev), "{f} must be allowed in dev");
            assert!(Feature::ALL.contains(&f), "{f} must be in ALL");
        }
        // The six pre-programme feature ids and their display order are part
        // of doctor JSON compatibility. The programme appends to that surface.
        let existing_ids: Vec<&str> = Feature::ALL[..6].iter().map(|f| f.id()).collect();
        assert_eq!(
            existing_ids,
            [
                "remote",
                "providers",
                "placement",
                "voice",
                "plugin_apps",
                "lead",
            ]
        );
        assert_eq!(&Feature::ALL[6..15], &Feature::PROGRAMME[..]);
        assert_eq!(Feature::ALL[15], Feature::CloudWorkers);
        assert_eq!(Feature::CloudWorkers.stability(), Stability::Experimental);
        assert!(!Feature::CloudWorkers.allowed_in(Channel::Stable));
        assert!(Feature::CloudWorkers.allowed_in(Channel::Dev));
    }
}
