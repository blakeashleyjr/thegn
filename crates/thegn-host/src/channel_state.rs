//! Host-side release-channel holder.
//!
//! [`thegn_core::channel`] defines the pure registry (which features are
//! experimental, which channels allow them); this is the host's process-global
//! cell holding the *resolved* [`Channel`] the running binary operates in. It
//! follows the same sanctioned pattern as `crate::caps` — an atomic written
//! once at startup and read lock-free everywhere (masthead, palette, panel,
//! CLI guards).
//!
//! An installed instance (the stable or dev roots of `instance-layout.txt`)
//! runs in its own channel: the `channel` key of its `config.toml`, else
//! stable → stable and dev → dev. A `THEGN_CHANNEL` that disagrees is ignored
//! with a warning, so a variable leaked from a dev pane cannot turn on dev
//! features on stable data (THE-4039). Any other state root (tests, throwaway
//! instances) and a `dev`-feature build on the stable roots still honour
//! `THEGN_CHANNEL`, then the key, then the compiled default. The rule itself is
//! [`ChannelInputs::resolve`].

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

use thegn_core::channel::{Channel, ChannelInputs, ChannelResolution, Feature, configured_channel};
use thegn_core::config::{Config, EnvSource};
use thegn_core::instance::LocalInstance;

/// Largest `config.toml` the startup channel read accepts.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

// 0 = Stable (also the safe pre-install default), 1 = Dev.
static CHANNEL: AtomicU8 = AtomicU8::new(0);
// One bit per feature in `Feature::ALL`. Clamp results are cumulative for the
// lifetime of this process because later config refreshes must not erase the
// explanation for the config generation already in use.
static CLAMPED: AtomicU32 = AtomicU32::new(0);
// The config generation whose clamp was last logged; `u64::MAX` = none yet.
static WARNED_GENERATION: AtomicU64 = AtomicU64::new(u64::MAX);
// How the installed channel was chosen; `None` until startup resolves it.
static RESOLUTION: Mutex<Option<ChannelResolution>> = Mutex::new(None);

// `u32` since WS00-P1-01: the sixteen features no longer fit a `u8`.
const fn feature_bit(feature: Feature) -> u32 {
    match feature {
        Feature::Remote => 1 << 0,
        Feature::Providers => 1 << 1,
        Feature::Placement => 1 << 2,
        Feature::Voice => 1 << 3,
        Feature::PluginApps => 1 << 4,
        Feature::Lead => 1 << 5,
        Feature::SandboxBackends => 1 << 6,
        Feature::LinuxConfine => 1 << 7,
        Feature::EgressProxy => 1 << 8,
        Feature::Seatbelt => 1 << 9,
        Feature::WinIsolation => 1 << 10,
        Feature::PluginBackends => 1 << 11,
        Feature::AgentPresets => 1 << 12,
        Feature::PrivateCopy => 1 << 13,
        Feature::Escalation => 1 << 14,
        Feature::CloudWorkers => 1 << 15,
    }
}

fn record_into(cell: &AtomicU32, features: &[Feature]) {
    let bits = features
        .iter()
        .fold(0, |bits, feature| bits | feature_bit(*feature));
    cell.fetch_or(bits, Ordering::Relaxed);
}

/// Record the features neutralised by a config clamp. The process-wide set is
/// cumulative so a daemon refresh cannot hide a clamp observed at startup.
pub fn record_clamped(features: &[Feature]) {
    record_into(&CLAMPED, features);
}

/// Whether this process has clamped `feature` in any loaded config generation.
pub fn clamped(feature: Feature) -> bool {
    CLAMPED.load(Ordering::Relaxed) & feature_bit(feature) != 0
}

/// The process-wide set of features that any loaded config generation had to
/// neutralise. Used by generic config inspection diagnostics.
pub fn clamped_features() -> Vec<Feature> {
    Feature::ALL
        .into_iter()
        .filter(|feature| clamped(*feature))
        .collect()
}

/// Clamp a config and retain the result for later refusal/config diagnostics.
pub fn clamp_and_record(cfg: &mut thegn_core::config::Config, channel: Channel) -> Vec<Feature> {
    let features = cfg.clamp_to_channel(channel);
    record_clamped(&features);
    features
}

/// Log the clamp WARN, at most once per admitted config generation (a process
/// without admission counts as one generation). Returns whether it logged.
pub fn warn_clamped_once(channel: Channel, clamped: &[Feature]) -> bool {
    let generation =
        crate::config_startup::display().map_or(0, |admitted| admitted.revision().generation);
    warn_clamped_into(&WARNED_GENERATION, generation, channel, clamped)
}

fn warn_clamped_into(
    warned: &AtomicU64,
    generation: u64,
    channel: Channel,
    clamped: &[Feature],
) -> bool {
    if clamped.is_empty() || warned.swap(generation, Ordering::Relaxed) == generation {
        return false;
    }
    let feats = feature_list(clamped);
    let remedy = clamp_remedy(clamped);
    tracing::warn!(
        target: "thegn::startup",
        channel = channel.as_str(),
        clamped = %feats,
        "release channel disabled configured experimental features ({feats}); {remedy}"
    );
    true
}

/// How to get the clamped features back: the Lead also runs on stable as a
/// preview, everything else needs the dev channel.
fn clamp_remedy(clamped: &[Feature]) -> String {
    let hint = enable_hint();
    if clamped.contains(&Feature::Lead) {
        format!("{hint} to enable, or for the Lead [lead] preview = true (Alt i)")
    } else {
        format!("{hint} to enable")
    }
}

/// The runtime config of a generation the config watcher delivered: clamped
/// like `runtime_config`, with the clamp WARN logged once for the generation.
pub(crate) fn reloaded_config(
    admitted: &thegn_core::config_admission::AdmittedConfig,
    channel: Channel,
) -> thegn_core::config::Config {
    reloaded_into(&WARNED_GENERATION, admitted, channel).0
}

/// `reloaded_config` over an explicit cell; also returns whether it logged.
fn reloaded_into(
    warned: &AtomicU64,
    admitted: &thegn_core::config_admission::AdmittedConfig,
    channel: Channel,
) -> (thegn_core::config::Config, bool) {
    let mut cfg = admitted.config().clone();
    let clamped = clamp_and_record(&mut cfg, channel);
    // The delivered generation, not `display()`: that may already be newer.
    let generation = admitted.revision().generation;
    let logged = warn_clamped_into(warned, generation, channel, &clamped);
    (cfg, logged)
}

fn feature_list(features: &[Feature]) -> String {
    features
        .iter()
        .map(|f| f.id())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Return a runtime copy with the release-channel restrictions applied.
/// Admitted generations retain their source config for inspection, so callers
/// that feed background consumers must clamp the copy they hand off.
pub(crate) fn runtime_config(
    mut cfg: thegn_core::config::Config,
    channel: Channel,
) -> thegn_core::config::Config {
    clamp_and_record(&mut cfg, channel);
    cfg
}

const fn to_u8(c: Channel) -> u8 {
    match c {
        Channel::Stable => 0,
        Channel::Dev => 1,
    }
}

const fn from_u8(v: u8) -> Channel {
    match v {
        1 => Channel::Dev,
        _ => Channel::Stable,
    }
}

/// The channel a build defaults to when nothing overrides it: `Dev` iff
/// `dev_feature` (the `dev` Cargo feature) is set, else `Stable`.
const fn default_channel_for(dev_feature: bool) -> Channel {
    if dev_feature {
        Channel::Dev
    } else {
        Channel::Stable
    }
}

/// The channel this build defaults to when nothing overrides it: `Dev` iff the
/// `dev` Cargo feature is compiled in, else `Stable`.
pub const fn default_channel() -> Channel {
    default_channel_for(cfg!(feature = "dev"))
}

/// Resolve the channel for `instance` from its `config.toml` body and an
/// environment source. Pure so it is unit-testable.
pub fn resolve(
    instance: Option<LocalInstance>,
    config_body: Option<&str>,
    env: &dyn EnvSource,
) -> ChannelResolution {
    ChannelInputs {
        instance,
        config: config_body.and_then(configured_channel),
        env: env.get("THEGN_CHANNEL").and_then(|v| Channel::parse(&v)),
        compiled: default_channel(),
    }
    .resolve()
}

/// The installed instance whose state root this process uses. Compares against
/// the state home from before any profile reroot, so every profile of an
/// instance counts as that instance.
fn identify_instance(
    state_home: &std::path::Path,
    home: &std::path::Path,
) -> Option<LocalInstance> {
    let real =
        |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    LocalInstance::owning_state_home(state_home, home)
        .or_else(|| LocalInstance::owning_state_home_by(state_home, home, real))
}

/// The installed instance whose state root this process uses, with the
/// `config.toml` that instance owns. The opt-in is read from that file, never
/// from the ambient config directory, so another instance's config cannot
/// change this instance's channel.
fn current_instance() -> Option<(LocalInstance, std::path::PathBuf)> {
    let home = crate::platform::account_home().filter(|home| home.is_absolute())?;
    let instance = identify_instance(&thegn_core::profile::default_state_home(), &home)?;
    let config = instance.config_dir(&home)?.join("config.toml");
    Some((instance, config))
}

/// Resolve from the real process environment and install the result. Returns
/// the resolved channel. Call once at startup, before config clamping; it
/// usually runs before the log subscriber exists, so follow it with
/// [`warn_ignored_env`] once logging is installed.
pub fn resolve_and_install() -> Channel {
    let (instance, config_path) = match current_instance() {
        Some((instance, path)) => (Some(instance), path),
        None => (None, Config::path()),
    };
    let body = thegn_core::fsperm::read_regular_text_bounded(&config_path, MAX_CONFIG_BYTES);
    let resolution = resolve(
        instance,
        body.ok().as_deref(),
        &thegn_core::config::ProcessEnv,
    );
    *RESOLUTION.lock().unwrap_or_else(|e| e.into_inner()) = Some(resolution);
    install(resolution.channel);
    resolution.channel
}

fn resolution() -> Option<ChannelResolution> {
    *RESOLUTION.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why `THEGN_CHANNEL` had no effect, when it was ignored.
fn ignored_env_message(resolution: &ChannelResolution) -> Option<String> {
    let env = resolution.ignored_env?;
    let instance = resolution.pinned_by?.as_str();
    Some(format!(
        "ignoring THEGN_CHANNEL={env}: the {instance} instance runs in the {} channel; to change it, {}",
        resolution.channel, CONFIG_HINT
    ))
}

fn warn_if_ignored(resolution: &ChannelResolution) {
    if let Some(message) = ignored_env_message(resolution) {
        tracing::warn!(target: "thegn::startup", "{message}");
    }
}

/// Log that `THEGN_CHANNEL` was ignored, if it was.
pub fn warn_ignored_env() {
    if let Some(resolution) = resolution() {
        warn_if_ignored(&resolution);
    }
}

/// `doctor`'s note for an ignored `THEGN_CHANNEL`.
pub fn ignored_env_note() -> Option<String> {
    ignored_env_message(&resolution()?)
}

const CONFIG_HINT: &str = "set the root key `channel` in this instance's config.toml";

/// How to turn the dev channel on for this process: the environment variable,
/// or the config key where the instance ignores that variable.
pub fn enable_hint() -> &'static str {
    enable_hint_for(resolution().and_then(|r| r.pinned_by))
}

const fn enable_hint_for(pinned_by: Option<LocalInstance>) -> &'static str {
    match pinned_by {
        Some(_) => "set channel = \"dev\" in this instance's config.toml",
        None => "set THEGN_CHANNEL=dev",
    }
}

/// Install the resolved channel into the process-global holder.
pub fn install(channel: Channel) {
    CHANNEL.store(to_u8(channel), Ordering::Relaxed);
}

/// Startup helper: resolve + install the channel, clamp `cfg`, and return a
/// one-line note (for `model.status`) when the stable channel disabled any
/// experimental subsystem the config asked for. Also logs the clamp to the
/// startup waterfall. Keeps the compositor's startup path (run.rs) to one call.
pub fn apply_startup_channel(cfg: &mut thegn_core::config::Config) -> Option<String> {
    let channel = resolve_and_install();
    warn_ignored_env();
    let clamped = clamp_and_record(cfg, channel);
    if clamped.is_empty() {
        return None;
    }
    warn_clamped_once(channel, &clamped);
    Some(format!(
        "stable channel: disabled {} ({})",
        feature_list(&clamped),
        clamp_remedy(&clamped)
    ))
}

/// The channel currently in effect (lock-free read).
pub fn current() -> Channel {
    from_u8(CHANNEL.load(Ordering::Relaxed))
}

/// Whether `feature` is allowed in the current channel — the call UI/CLI sites
/// use to decide whether to surface an experimental affordance.
#[cfg_attr(not(test), allow(dead_code))]
pub fn allows(feature: Feature) -> bool {
    feature.allowed_in(current())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Env(Option<&'static str>);
    impl EnvSource for Env {
        fn get(&self, key: &str) -> Option<String> {
            if key == "THEGN_CHANNEL" {
                self.0.map(str::to_string)
            } else {
                None
            }
        }
    }

    fn channel_for(instance: Option<LocalInstance>, env: Option<&'static str>) -> Channel {
        resolve(instance, None, &Env(env)).channel
    }

    #[test]
    fn env_overrides_default_outside_an_installed_instance() {
        assert_eq!(channel_for(None, Some("dev")), Channel::Dev);
        assert_eq!(channel_for(None, Some("stable")), Channel::Stable);
        assert_eq!(channel_for(None, Some("experimental")), Channel::Dev);
    }

    /// Run `f` and return the WARN lines it logged.
    fn captured_warnings(f: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Capture(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// THE-4039: a `THEGN_CHANNEL=dev` leaked into a stable process must not
    /// turn on dev features over stable data.
    #[test]
    fn dev_env_on_the_stable_instance_resolves_to_stable_and_warns() {
        let stable = Some(LocalInstance::Stable);
        let resolution = resolve(stable, None, &Env(Some("dev")));
        assert_eq!(resolution.channel, Channel::Stable);
        let log = captured_warnings(|| warn_if_ignored(&resolution));
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("ignoring THEGN_CHANNEL=dev"), "{log}");
        assert!(
            log.contains("the stable instance runs in the stable channel"),
            "{log}"
        );

        // Agreement, and the instance's own opt-in, are silent.
        for (body, env, channel) in [
            (None, Some("stable"), Channel::Stable),
            (None, None, Channel::Stable),
            (Some("channel = \"dev\""), None, Channel::Dev),
            (Some("channel = \"dev\""), Some("dev"), Channel::Dev),
        ] {
            let resolution = resolve(stable, body, &Env(env));
            assert_eq!(resolution.channel, channel, "{body:?} {env:?}");
            assert_eq!(captured_warnings(|| warn_if_ignored(&resolution)), "");
        }

        // A variable that matches the instance default but not its configured
        // channel still disagrees with the effective channel, in both directions.
        for (instance, body, env) in [
            (LocalInstance::Dev, "channel = \"stable\"", "dev"),
            (LocalInstance::Stable, "channel = \"dev\"", "stable"),
        ] {
            let resolution = resolve(Some(instance), Some(body), &Env(Some(env)));
            let log = captured_warnings(|| warn_if_ignored(&resolution));
            assert!(
                log.contains(&format!("ignoring THEGN_CHANNEL={env}")),
                "{log}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn instance_is_identified_through_symlinked_state_roots() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let alias = dir.path().join("alias");
        for key in ["stable_state", "dev_state"] {
            let path = home.join(thegn_core::instance::layout_path(key).unwrap());
            std::fs::create_dir_all(&path).unwrap();
        }
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        let real = |key| home.join(thegn_core::instance::layout_path(key).unwrap());
        let via_alias = |key| alias.join(thegn_core::instance::layout_path(key).unwrap());
        for (key, instance) in [
            ("stable_state", LocalInstance::Stable),
            ("dev_state", LocalInstance::Dev),
        ] {
            // Resolved state root with the account home reached by an alias,
            // and the reverse.
            assert_eq!(identify_instance(&real(key), &alias), Some(instance));
            assert_eq!(identify_instance(&via_alias(key), &home), Some(instance));
        }
        let independent = dir.path().join("elsewhere");
        std::fs::create_dir_all(&independent).unwrap();
        assert_eq!(identify_instance(&independent, &home), None);
    }

    #[test]
    fn each_instance_reads_only_its_own_config() {
        let home = std::path::Path::new("/home/example");
        let stable = LocalInstance::Stable.config_dir(home).unwrap();
        let dev = LocalInstance::Dev.config_dir(home).unwrap();
        assert_ne!(stable, dev);
        assert!(stable.starts_with(home) && dev.starts_with(home));
    }

    #[test]
    fn stable_env_on_the_dev_instance_is_ignored() {
        let resolution = resolve(Some(LocalInstance::Dev), None, &Env(Some("stable")));
        assert_eq!(resolution.channel, Channel::Dev);
        let message = ignored_env_message(&resolution).unwrap();
        assert!(message.contains("the dev instance"), "{message}");
    }

    #[test]
    fn enable_hint_never_names_a_variable_the_instance_ignores() {
        assert_eq!(enable_hint_for(None), "set THEGN_CHANNEL=dev");
        for instance in [LocalInstance::Stable, LocalInstance::Dev] {
            let hint = enable_hint_for(Some(instance));
            assert!(!hint.contains("THEGN_CHANNEL"), "{hint}");
            assert!(hint.contains("channel = \"dev\""), "{hint}");
        }
    }

    #[test]
    fn stable_env_keeps_replay_enabled_by_default() {
        let channel = channel_for(None, Some("stable"));
        let mut cfg = Config::default();

        assert!(cfg.clamp_to_channel(channel).is_empty());
        assert!(cfg.replay.enabled);
    }

    #[test]
    fn default_channel_for_selects_dev_only_with_the_feature() {
        assert_eq!(default_channel_for(true), Channel::Dev);
        assert_eq!(default_channel_for(false), Channel::Stable);
    }

    #[test]
    fn default_channel_follows_the_dev_feature() {
        assert_eq!(
            default_channel(),
            default_channel_for(cfg!(feature = "dev"))
        );
    }

    #[test]
    fn unset_or_bad_env_falls_back_to_default() {
        assert_eq!(channel_for(None, None), default_channel());
        assert_eq!(channel_for(None, Some("garbage")), default_channel());
    }

    #[test]
    fn feature_bits_are_distinct_and_fit() {
        let mut seen = 0u32;
        for feature in Feature::ALL {
            let bit = feature_bit(feature);
            assert_eq!(bit.count_ones(), 1, "{feature} must own exactly one bit");
            assert_eq!(seen & bit, 0, "{feature} shares a bit with another feature");
            seen |= bit;
        }
        assert_eq!(seen.count_ones() as usize, Feature::ALL.len());

        // These persisted-in-process flag positions predate the programme and
        // must remain stable when new features are appended.
        for (index, feature) in Feature::ALL[..6].iter().enumerate() {
            assert_eq!(feature_bit(*feature), 1u32 << index, "{feature}");
        }
        for (index, feature) in Feature::PROGRAMME.iter().enumerate() {
            assert_eq!(feature_bit(*feature), 1u32 << (index + 6), "{feature}");
        }
    }

    #[test]
    fn install_roundtrips() {
        install(Channel::Dev);
        assert_eq!(current(), Channel::Dev);
        assert!(allows(Feature::Lead));
        install(Channel::Stable);
        assert_eq!(current(), Channel::Stable);
        assert!(!allows(Feature::Lead));
        for feature in [Feature::Remote, Feature::Providers, Feature::Placement] {
            assert!(allows(feature), "{feature}");
        }
    }

    #[test]
    fn clamp_warn_fires_once_per_generation() {
        let warned = AtomicU64::new(u64::MAX);
        let logged = [3, 3, 3, 4, 4].map(|generation| {
            warn_clamped_into(&warned, generation, Channel::Stable, &[Feature::Lead])
        });
        assert_eq!(logged, [true, false, false, true, false]);
    }

    #[test]
    fn preview_lead_clamps_nothing_so_no_warn() {
        let mut cfg: thegn_core::config::Config =
            toml::from_str("[lead]\npreview = true\n").unwrap();
        let clamped = clamp_and_record(&mut cfg, Channel::Stable);
        assert!(clamped.is_empty());
        assert!(cfg.lead.is_some());
        let warned = AtomicU64::new(u64::MAX);
        assert!(!warn_clamped_into(&warned, 7, Channel::Stable, &clamped));
    }

    /// Regression: `[lead]` added to a running stable TUI was clamped on reload
    /// without a WARN, because only process startup logged one.
    #[test]
    fn a_reload_that_starts_clamping_warns_once_for_its_generation() {
        use thegn_core::config::{Config, PathExpansionContext};
        use thegn_core::config_admission::{AdmissionInputs, AdmittedConfig, SourceInput, admit};
        use thegn_core::config_admission_store::AdmissionStore;
        use thegn_core::host_definition_snapshot::HostDefinitionsSnapshot;

        fn candidate(lead: &str) -> AdmittedConfig {
            let body = format!("[[agents]]\nname = \"claude\"\ncommand = \"claude\"\n{lead}");
            let hosts = HostDefinitionsSnapshot::empty(thegn_core::db::SCHEMA_VERSION);
            let paths = PathExpansionContext::from_home("/home/test".into());
            admit(AdmissionInputs {
                defaults: Config::default(),
                base: SourceInput::bytes("base", false, body.as_bytes()),
                profile: None,
                env: &Env(None),
                overrides: &[],
                hosts: &hosts,
                paths: &paths,
            })
            .expect("valid candidate")
        }

        const NO_PREVIEW: &str = "[lead]\nagent = \"claude\"\n";
        const PREVIEW: &str = "[lead]\nagent = \"claude\"\npreview = true\n";
        let store = AdmissionStore::new();
        let warned = AtomicU64::new(u64::MAX);
        for (generation, (lead, kept, logs)) in (0u64..).zip([
            ("", false, false),
            (NO_PREVIEW, false, true),
            (NO_PREVIEW, false, true),
            (PREVIEW, true, false),
        ]) {
            let admitted = store
                .publish(candidate(lead), generation)
                .expect("next generation");
            let (cfg, logged) = reloaded_into(&warned, &admitted, Channel::Stable);
            assert_eq!(cfg.lead.is_some(), kept, "generation {generation}");
            assert_eq!(logged, logs, "generation {generation}");
            // Delivering the same generation again stays quiet.
            assert!(!reloaded_into(&warned, &admitted, Channel::Stable).1);
        }
    }

    #[test]
    fn clamp_remedy_offers_the_preview_only_for_the_lead() {
        let both = clamp_remedy(&[Feature::Lead, Feature::CloudWorkers]);
        assert!(both.contains("preview = true") && both.contains("THEGN_CHANNEL=dev"));
        assert!(!clamp_remedy(&[Feature::CloudWorkers]).contains("preview"));
    }

    #[test]
    fn stable_runtime_config_keeps_remote_envs_for_reaper_handoff() {
        let cfg: thegn_core::config::Config = toml::from_str(
            "[env.box]\nplacement = \"ssh\"\n[env.box.ssh]\nhost = \"box.example\"\n\
             [env.fly]\nplacement = \"provider\"\n[env.fly.provider]\nprovider = \"fly\"\n\
             [env.plain]\n[env.pod]\nplacement = \"k8s\"\n",
        )
        .unwrap();

        // This is the same runtime copy passed as app_cfg to both reaper ticks.
        // Remote offload is stable (THE-2633), so Stable clamps none of them.
        let reaper_input = runtime_config(cfg, Channel::Stable);
        assert_eq!(
            reaper_input
                .env
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["box", "fly", "plain", "pod"]
        );
        assert!(
            reaper_input
                .env
                .values()
                .any(|env| env.provider.provider == "fly")
        );
    }
}
