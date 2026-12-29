//! Plugin discovery + validation: `[[plugins]]` config entries merged with
//! `<config_dir>/plugins/<dir>/plugin.toml` directories, each checked against
//! the host contract before anything runs.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

use thegn_core::config::Config;
use thegn_core::plugin_api::{
    API_VERSION, CadenceHint, Capability, ExtensionPoint, HOST_EXTENSION_SUPPORT, HostContract,
    NegotiatedManifest, PluginSpec, RejectionKind, SupportState, WorktreeFieldCaps,
};

pub use thegn_core::plugin_api::MAX_PLUGIN_TIMEOUT_SECS;

pub const MIN_PLUGIN_ID_BYTES: usize = 1;
pub const MAX_PLUGIN_ID_BYTES: usize = 64;
pub const MIN_PLUGIN_TIMEOUT_SECS: u64 = 1;
pub const MIN_PLUGIN_INTERVAL_MILLIS: u64 = 100;
/// Scheduler cadence floor; the manifest bound above remains the hard reject.
pub const PLUGIN_INTERVAL_FLOOR_MILLIS: u64 = 1_000;
pub const MAX_PLUGIN_INTERVAL_MILLIS: u64 = 86_400_000;
/// Maximum discovered plugin directories that contain a `plugin.toml`.
pub const MAX_PLUGIN_DIRS: usize = 256;
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const MIN_PLUGIN_ROUTING_ID_BYTES: usize = 1;
pub const MAX_PLUGIN_ROUTING_ID_BYTES: usize = 128;
pub const MAX_WORKTREE_FIELD_NAME_BYTES: usize = 32;

/// The extension points this host build actually renders/consumes. The wire
/// enum is intentionally broader; a point belongs here only after its complete
/// host runtime, placement, and activation path has landed.
pub fn host_contract() -> HostContract {
    HostContract::new(API_VERSION)
        .with_extension_support(HOST_EXTENSION_SUPPORT.iter().cloned())
        // Derive surface grants from the same rows that decide negotiation.
        // A newly wired point therefore cannot be accepted while its required
        // capability is accidentally left in a second hand-maintained list.
        .with_grants(
            HOST_EXTENSION_SUPPORT
                .iter()
                .filter(|row| row.state == SupportState::Wired)
                .filter_map(|row| row.required_capability)
                .filter_map(Capability::parse),
        )
}

/// One discovered plugin: where it came from and what to run.
#[derive(Debug, Clone)]
pub struct LoadedPlugin {
    pub spec: PluginSpec,
    /// `None` for `[[plugins]]` config entries; the plugin directory for
    /// `plugins/<dir>/plugin.toml` discoveries.
    pub dir: Option<PathBuf>,
    /// A `trusted_native = true` value from plugin.toml is ignored; only the
    /// user's `[[plugins]]` config entry can grant native trust.
    pub trusted_native_ignored: bool,
}

impl LoadedPlugin {
    /// The working directory the plugin's process should run in: an explicit
    /// `cwd` wins, then the plugin's own directory, then the host cwd.
    ///
    /// A directory plugin's relative `cwd` is resolved against its plugin
    /// directory, never against thegn's own working directory.
    pub fn effective_cwd(&self) -> Option<PathBuf> {
        let cwd = self.spec.cwd.trim();
        if !cwd.is_empty() {
            let cwd = PathBuf::from(cwd);
            return Some(match &self.dir {
                Some(dir) if cwd.is_relative() => absolute_path(dir).join(cwd),
                Some(dir) => absolute_path(dir).join(cwd),
                _ => cwd,
            });
        }
        self.dir.as_deref().map(absolute_path)
    }
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

/// A directory plugin's relative cwd must stay inside its canonical plugin
/// directory. This also rejects Windows drive-relative and root-relative forms.
pub(crate) fn directory_cwd_problem(plugin: &LoadedPlugin) -> Option<String> {
    let dir = plugin.dir.as_deref()?;
    let cwd = Path::new(plugin.spec.cwd.trim());
    if cwd.as_os_str().is_empty() || cwd.is_absolute() {
        return None;
    }
    if cwd.components().any(|component| {
        matches!(
            component,
            std::path::Component::Prefix(_) | std::path::Component::RootDir
        )
    }) {
        return Some("directory plugin cwd must be relative to its plugin directory".into());
    }
    let canonical_dir = match std::fs::canonicalize(dir) {
        Ok(path) => path,
        Err(error) => return Some(format!("cannot resolve plugin directory: {error}")),
    };
    let candidate = match std::fs::canonicalize(absolute_path(dir).join(cwd)) {
        Ok(path) => path,
        Err(error) => return Some(format!("cannot resolve directory plugin cwd: {error}")),
    };
    if !candidate.starts_with(&canonical_dir) {
        return Some("directory plugin cwd resolves outside its plugin directory".into());
    }
    if !candidate.is_dir() {
        return Some("directory plugin cwd is not a directory".into());
    }
    None
}

/// A validation problem `thegn plugin check` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecProblem {
    pub plugin: String,
    pub problem: String,
    /// Stable negotiation classification when the problem came from a rejected contribution.
    pub rejection_kind: Option<RejectionKind>,
}

/// Admission decision for one discovered plugin specification.
#[derive(Debug, Clone)]
pub enum PluginDecision {
    Admitted(NegotiatedManifest),
    Disabled,
    RefusedUntrusted(SpecProblem),
    Invalid(Vec<SpecProblem>),
}

/// A plugin together with the exact source bytes and admission decision.
#[derive(Debug, Clone)]
pub struct AdmittedPlugin {
    pub plugin: LoadedPlugin,
    pub source_digest: String,
    pub decision: PluginDecision,
}

/// One immutable discovery and validation result shared by every plugin surface.
#[derive(Debug, Clone)]
pub struct AdmittedPluginSet {
    pub plugins: Vec<AdmittedPlugin>,
    pub set_problems: Vec<SpecProblem>,
    pub digest: String,
}

/// Clamp manifest intervals that are valid but below the scheduler floor.
///
/// Values outside the manifest bounds are intentionally left alone so
/// `check_spec_fields` still reports them as invalid.
pub fn clamp_sub_floor_intervals(plugin: &mut LoadedPlugin) -> Vec<(String, u64)> {
    let mut clamped = Vec::new();
    for contribution in &mut plugin.spec.manifest.contributions {
        if let CadenceHint::Interval { millis } = &mut contribution.cadence
            && (MIN_PLUGIN_INTERVAL_MILLIS..PLUGIN_INTERVAL_FLOOR_MILLIS).contains(millis)
        {
            let requested = *millis;
            *millis = PLUGIN_INTERVAL_FLOOR_MILLIS;
            clamped.push((contribution.id.as_str().to_string(), requested));
        }
    }
    clamped
}

impl AdmittedPluginSet {
    /// Return negotiated plugins when set-wide validation passed. Plugins with
    /// invalid IDs are refused individually; disabled and untrusted plugins
    /// remain non-startable.
    pub fn startable(&self) -> Result<Vec<(&LoadedPlugin, &NegotiatedManifest)>, Vec<SpecProblem>> {
        let mut problems = self.set_problems.clone();
        for admitted in &self.plugins {
            if let PluginDecision::Invalid(invalid) = &admitted.decision {
                // Invalid IDs are reported by `plugin check` and refused as
                // individual plugins; they must not prevent valid siblings
                // from starting.
                if valid_plugin_id(admitted.plugin.spec.manifest.id.as_str()) {
                    problems.extend(invalid.iter().cloned());
                }
            }
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(self
            .plugins
            .iter()
            .filter_map(|admitted| {
                if let PluginDecision::Admitted(manifest) = &admitted.decision {
                    Some((&admitted.plugin, manifest))
                } else {
                    None
                }
            })
            .collect())
    }

    /// All visible problems in deterministic set, plugin, then refusal order.
    pub fn problems(&self) -> Vec<SpecProblem> {
        let mut problems = self.set_problems.clone();
        for admitted in &self.plugins {
            if let PluginDecision::Invalid(invalid) = &admitted.decision {
                problems.extend(invalid.iter().cloned());
            }
        }
        for admitted in &self.plugins {
            if let PluginDecision::RefusedUntrusted(problem) = &admitted.decision {
                problems.push(problem.clone());
            }
        }
        problems
    }
}

/// Discover and admit a plugin set once. Every decision and digest refers to
/// the same manifest bytes read during discovery.
pub fn admit(cfg: &Config, config_dir: &Path) -> AdmittedPluginSet {
    admit_with_backend(cfg, config_dir, &super::sandbox::detect_backend())
}

/// [`admit`] against an explicit plugin sandbox backend.
pub fn admit_with_backend(
    cfg: &Config,
    config_dir: &Path,
    backend: &super::sandbox::Backend,
) -> AdmittedPluginSet {
    let (loaded, broken, source_digests) = discover_with_digests(cfg, config_dir);
    let mut set_problems = broken;
    set_problems.extend(duplicate_id_problems(
        loaded.iter().map(|plugin| plugin.spec.manifest.id.as_str()),
    ));
    set_problems
        .sort_by(|left, right| (&left.plugin, &left.problem).cmp(&(&right.plugin, &right.problem)));

    let mut plugins = Vec::with_capacity(loaded.len());
    for (mut plugin, source_digest) in loaded.into_iter().zip(source_digests) {
        let id = plugin.spec.manifest.id.as_str().to_string();
        if plugin.spec.enabled {
            for (contribution, requested_millis) in clamp_sub_floor_intervals(&mut plugin) {
                tracing::warn!(
                    target: "thegn::plugin",
                    plugin = %id,
                    contribution = %contribution,
                    requested_millis,
                    applied_millis = PLUGIN_INTERVAL_FLOOR_MILLIS,
                    "plugin interval below the 1 s minimum; clamped"
                );
            }
        }
        let decision = if !plugin.spec.enabled {
            PluginDecision::Disabled
        } else {
            let negotiated = negotiate(&plugin.spec);
            let mut problems = check_spec_fields(&plugin);
            let validated = match negotiated {
                Ok(manifest) => {
                    problems.extend(manifest.rejected_contributions.iter().map(|rejected| {
                        SpecProblem {
                            plugin: id.clone(),
                            problem: format!(
                                "contribution {:?} rejected: {}",
                                rejected.contribution.id.as_str(),
                                rejected.reason
                            ),
                            rejection_kind: Some(rejected.kind),
                        }
                    }));
                    if problems.is_empty() {
                        PluginDecision::Admitted(manifest)
                    } else {
                        PluginDecision::Invalid(problems)
                    }
                }
                Err(problem) => {
                    problems.push(SpecProblem {
                        plugin: id,
                        problem,
                        rejection_kind: None,
                    });
                    PluginDecision::Invalid(problems)
                }
            };
            match validated {
                PluginDecision::Admitted(manifest) => native_trust_refusal_with(&plugin, backend)
                    .map_or(
                        PluginDecision::Admitted(manifest),
                        PluginDecision::RefusedUntrusted,
                    ),
                other => other,
            }
        };
        plugins.push(AdmittedPlugin {
            plugin,
            source_digest,
            decision,
        });
    }
    let mut digest_rows = plugins
        .iter()
        .map(|admitted| {
            let id = admitted.plugin.spec.manifest.id.as_str();
            format!(
                "{id}\t{}\t{}",
                admitted.source_digest,
                decision_kind(&admitted.decision)
            )
        })
        .collect::<Vec<_>>();
    digest_rows.sort();
    let digest = digest_bytes(digest_rows.join("\n").as_bytes());
    AdmittedPluginSet {
        plugins,
        set_problems,
        digest,
    }
}

fn decision_kind(decision: &PluginDecision) -> &'static str {
    match decision {
        PluginDecision::Admitted(_) => "admitted",
        PluginDecision::Disabled => "disabled",
        PluginDecision::RefusedUntrusted(_) => "refused-untrusted",
        PluginDecision::Invalid(_) => "invalid",
    }
}

fn digest_bytes(bytes: &[u8]) -> String {
    use sha2::Digest;
    thegn_core::util::hex_lower(sha2::Sha256::digest(bytes))
}

/// Read one plugin.toml through a no-follow, regular-file-checked descriptor,
/// bounded to MAX_MANIFEST_BYTES. Returns (text, source digest).
fn read_manifest(path: &Path) -> Result<(String, String), String> {
    let file =
        thegn_core::fsperm::open_regular_file_nofollow(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(format!("plugin.toml exceeds {MAX_MANIFEST_BYTES} bytes"));
    }
    let source_digest = digest_bytes(&bytes);
    String::from_utf8(bytes)
        .map(|text| (text, source_digest))
        .map_err(|error| error.to_string())
}

impl std::fmt::Display for SpecProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(RejectionKind::Unsupported { state }) = self.rejection_kind {
            let state = state.map_or("unknown", SupportState::as_str);
            write!(
                f,
                "{}: unsupported ({state}): {}",
                self.plugin, self.problem
            )
        } else {
            write!(f, "{}: {}", self.plugin, self.problem)
        }
    }
}

/// Discover every plugin: config `[[plugins]]` first (order preserved), then
/// `<config_dir>/plugins/*/plugin.toml` sorted by directory name. Disabled
/// specs are kept (the CLI lists them), and duplicate ids remain in the
/// result so [`check_loaded`] can reject the complete set.
///
/// Parse failures are returned from the same directory pass as the loaded
/// plugins, so callers can validate the exact snapshot they discovered.
pub fn discover(cfg: &Config, config_dir: &Path) -> (Vec<LoadedPlugin>, Vec<SpecProblem>) {
    let (plugins, problems, _) = discover_with_digests(cfg, config_dir);
    (plugins, problems)
}

fn discover_with_digests(
    cfg: &Config,
    config_dir: &Path,
) -> (Vec<LoadedPlugin>, Vec<SpecProblem>, Vec<String>) {
    let mut out: Vec<LoadedPlugin> = cfg
        .plugins
        .iter()
        .cloned()
        .map(|spec| LoadedPlugin {
            spec,
            dir: None,
            trusted_native_ignored: false,
        })
        .collect();
    let mut source_digests = Vec::new();
    let mut problems = Vec::new();
    for plugin in &out {
        match serde_json::to_vec(&plugin.spec) {
            Ok(encoded) => source_digests.push(digest_bytes(&encoded)),
            Err(error) => {
                problems.push(SpecProblem {
                    plugin: plugin.spec.manifest.id.as_str().to_string(),
                    problem: format!("could not digest [[plugins]] entry: {error}"),
                    rejection_kind: None,
                });
                source_digests.push(String::new());
            }
        }
    }
    let plugins_dir = config_dir.join("plugins");
    match std::fs::metadata(&plugins_dir) {
        Ok(metadata) if !metadata.is_dir() => {
            problems.push(discovery_problem(
                &plugins_dir,
                "plugins path is not a directory".into(),
            ));
            return (out, problems, source_digests);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (out, problems, source_digests);
        }
        Err(error) => {
            problems.push(discovery_problem(&plugins_dir, error.to_string()));
            return (out, problems, source_digests);
        }
    }

    let entries = match std::fs::read_dir(&plugins_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (out, problems, source_digests);
        }
        Err(error) => {
            problems.push(discovery_problem(&plugins_dir, error.to_string()));
            return (out, problems, source_digests);
        }
    };
    let mut dirs = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                match entry.file_type() {
                    Ok(file_type) if file_type.is_symlink() => problems.push(discovery_problem(
                        &path,
                        "plugin entry must not be a symlink".into(),
                    )),
                    Ok(file_type) if file_type.is_dir() => {
                        dirs.push(path);
                    }
                    Ok(_) => {} // Files such as README are not plugin directories.
                    Err(error) => problems.push(discovery_problem(&path, error.to_string())),
                }
            }
            Err(error) => problems.push(discovery_problem(&plugins_dir, error.to_string())),
        }
    }
    dirs.sort();
    let mut manifests = Vec::new();
    for dir in dirs {
        let manifest_path = dir.join("plugin.toml");
        let metadata = match std::fs::symlink_metadata(&manifest_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                problems.push(discovery_problem(&dir, error.to_string()));
                continue;
            }
        };
        manifests.push((dir, metadata));
    }
    if manifests.len() > MAX_PLUGIN_DIRS {
        problems.push(discovery_problem(
            &plugins_dir,
            format!("plugin directory count exceeds {MAX_PLUGIN_DIRS}"),
        ));
        problems.sort_by(|left, right| {
            (&left.plugin, &left.problem).cmp(&(&right.plugin, &right.problem))
        });
        return (out, problems, source_digests);
    }
    for (dir, metadata) in manifests {
        let manifest_path = dir.join("plugin.toml");
        match metadata {
            metadata if metadata.file_type().is_symlink() => {
                problems.push(discovery_problem(
                    &dir,
                    "plugin.toml must not be a symlink".into(),
                ));
                continue;
            }
            metadata if !metadata.is_file() => {
                problems.push(discovery_problem(
                    &dir,
                    "plugin.toml must be a regular file".into(),
                ));
                continue;
            }
            _ => {}
        }
        let parsed = read_manifest(&manifest_path).and_then(|(text, source_digest)| {
            toml::from_str::<PluginSpec>(&text)
                .map(|spec| (spec, source_digest))
                .map_err(|error| error.to_string())
        });
        match parsed {
            Ok((mut spec, source_digest)) => {
                let trusted_native_ignored = spec.trusted_native;
                spec.trusted_native = false;
                source_digests.push(source_digest);
                out.push(LoadedPlugin {
                    spec,
                    dir: Some(dir),
                    trusted_native_ignored,
                });
            }
            Err(e) => {
                tracing::warn!(target: "thegn::plugin", path = %manifest_path.display(), error = %e, "unparseable plugin.toml");
                problems.push(discovery_problem(
                    &dir,
                    format!("plugin.toml does not parse: {e}"),
                ));
            }
        }
    }
    problems
        .sort_by(|left, right| (&left.plugin, &left.problem).cmp(&(&right.plugin, &right.problem)));
    (out, problems, source_digests)
}

fn discovery_problem(path: &Path, problem: String) -> SpecProblem {
    SpecProblem {
        plugin: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
        problem,
        rejection_kind: None,
    }
}

/// Return whether a plugin routing identifier follows the wire grammar.
///
/// Separators divide non-empty ASCII segments; underscores remain ordinary
/// identifier characters. Keeping this as a byte-only predicate makes the
/// length and alphabet checks bounded and panic-free for hostile input.
fn valid_routing_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if !(MIN_PLUGIN_ROUTING_ID_BYTES..=MAX_PLUGIN_ROUTING_ID_BYTES).contains(&bytes.len()) {
        return false;
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(byte))
    {
        return false;
    }
    let is_separator = |byte: u8| b".:/-".contains(&byte);
    !is_separator(bytes[0])
        && !is_separator(bytes[bytes.len() - 1])
        && !bytes
            .windows(2)
            .any(|pair| is_separator(pair[0]) && is_separator(pair[1]))
}

fn valid_capability_target(target: &str) -> bool {
    (MIN_PLUGIN_ROUTING_ID_BYTES..=MAX_PLUGIN_ROUTING_ID_BYTES).contains(&target.len())
        && target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(&byte))
}

fn quoted_prefix(value: &str) -> String {
    let mut end = value.len().min(MAX_PLUGIN_ROUTING_ID_BYTES);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    if end < value.len() {
        format!("{:?}…", &value[..end])
    } else {
        format!("{value:?}")
    }
}

fn valid_env_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    (1..=MAX_PLUGIN_ROUTING_ID_BYTES).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn valid_worktree_field_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=MAX_WORKTREE_FIELD_NAME_BYTES).contains(&bytes.len())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
        })
}

fn launch_field_bytes(spec: &PluginSpec) -> usize {
    let command_bytes = spec.command.iter().fold(0_usize, |total, argument| {
        total.saturating_add(argument.len()).saturating_add(1)
    });
    let env_bytes = spec.env.iter().fold(0_usize, |total, (key, value)| {
        total
            .saturating_add(key.len())
            .saturating_add(value.len())
            .saturating_add(2)
    });
    command_bytes
        .saturating_add(spec.cwd.len())
        .saturating_add(1)
        .saturating_add(env_bytes)
}

fn duplicate_id_problems<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<SpecProblem> {
    let mut seen = HashMap::<String, String>::new();
    let mut problems = Vec::new();
    for id in ids {
        let canonical = id.to_ascii_lowercase();
        if let Some(first) = seen.get(&canonical) {
            problems.push(SpecProblem {
                plugin: id.to_string(),
                problem: if first.as_str() == id {
                    "duplicate plugin id".into()
                } else {
                    format!("duplicate plugin id (differs only by case from {first:?})")
                },
                rejection_kind: None,
            });
        } else {
            seen.insert(canonical, id.to_string());
        }
    }
    problems
}

/// Negotiate one spec against the host contract.
pub fn negotiate(spec: &PluginSpec) -> Result<NegotiatedManifest, String> {
    host_contract()
        .negotiate_spec(spec)
        .map_err(|e| e.to_string())
}

/// Validate one loaded plugin; empty = clean.
pub fn check_spec(p: &LoadedPlugin) -> Vec<SpecProblem> {
    let mut out = check_spec_fields(p);
    match negotiate(&p.spec) {
        Err(e) => out.push(SpecProblem {
            plugin: p.spec.manifest.id.as_str().to_string(),
            problem: e,
            rejection_kind: None,
        }),
        Ok(neg) => {
            for rejected in &neg.rejected_contributions {
                out.push(SpecProblem {
                    plugin: p.spec.manifest.id.as_str().to_string(),
                    problem: format!(
                        "contribution {:?} rejected: {}",
                        rejected.contribution.id.as_str(),
                        rejected.reason
                    ),
                    rejection_kind: Some(rejected.kind),
                });
            }
        }
    }
    out
}

fn valid_plugin_id(id: &str) -> bool {
    (MIN_PLUGIN_ID_BYTES..=MAX_PLUGIN_ID_BYTES).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        && id != "."
        && id != ".."
}

fn check_spec_fields(p: &LoadedPlugin) -> Vec<SpecProblem> {
    let id = p.spec.manifest.id.as_str().to_string();
    let mut out = Vec::new();
    let mut push = |problem: String| {
        out.push(SpecProblem {
            plugin: id.clone(),
            problem,
            rejection_kind: None,
        })
    };
    if let Some(problem) = directory_cwd_problem(p) {
        push(problem);
    }

    // The id names the plugin's private state directory (`plugins/<id>`), so
    // the dot segments `ensure_plugin_state_dir` refuses at launch are refused
    // here too rather than passing `plugin check` and never starting.
    if !valid_plugin_id(&id) {
        push(format!(
            "plugin id must be {MIN_PLUGIN_ID_BYTES}..={MAX_PLUGIN_ID_BYTES} ASCII bytes using [A-Za-z0-9._-], and not \".\" or \"..\""
        ));
    }
    if !(MIN_PLUGIN_TIMEOUT_SECS..=MAX_PLUGIN_TIMEOUT_SECS).contains(&p.spec.timeout_secs) {
        push(format!(
            "timeout_secs must be {MIN_PLUGIN_TIMEOUT_SECS}..={MAX_PLUGIN_TIMEOUT_SECS}"
        ));
    }
    for cap in &p.spec.manifest.capabilities {
        if !valid_routing_id(cap.kind())
            || !valid_capability_target(cap.target())
            || cap.as_str().len() > MAX_PLUGIN_ROUTING_ID_BYTES
        {
            push(format!(
                "invalid capability {}",
                quoted_prefix(cap.as_str())
            ));
        }
    }
    let mut capabilities: BTreeSet<&str> = BTreeSet::new();
    let mut duplicate_capabilities: BTreeSet<&str> = BTreeSet::new();
    for cap in &p.spec.manifest.capabilities {
        if !capabilities.insert(cap.as_str()) {
            duplicate_capabilities.insert(cap.as_str());
        }
    }
    for cap in duplicate_capabilities {
        push(format!("duplicate capability {}", quoted_prefix(cap)));
    }
    for contribution in &p.spec.manifest.contributions {
        if !valid_routing_id(contribution.id.as_str()) || contribution.id.as_str().contains(':') {
            push(format!(
                "contribution {}: invalid id",
                quoted_prefix(contribution.id.as_str())
            ));
        }
        if let Some(surface) = &contribution.surface
            && (!valid_routing_id(surface.as_str()) || surface.as_str().contains(':'))
        {
            push(format!(
                "contribution {}: invalid surface",
                quoted_prefix(contribution.id.as_str())
            ));
        }
        if let CadenceHint::Interval { millis } = &contribution.cadence
            && !(MIN_PLUGIN_INTERVAL_MILLIS..=MAX_PLUGIN_INTERVAL_MILLIS).contains(millis)
        {
            push(format!(
                "contribution {} interval millis must be {MIN_PLUGIN_INTERVAL_MILLIS}..={MAX_PLUGIN_INTERVAL_MILLIS}",
                quoted_prefix(contribution.id.as_str())
            ));
        }
        if contribution.extension_point == ExtensionPoint::WorktreeField {
            match serde_json::from_value::<WorktreeFieldCaps>(contribution.caps.clone()) {
                Ok(caps) if valid_worktree_field_name(&caps.field) => {}
                Ok(caps) => push(format!(
                    "contribution {}: worktree field name must be 1..={MAX_WORKTREE_FIELD_NAME_BYTES} ASCII bytes using [a-z0-9_-] (got {})",
                    quoted_prefix(contribution.id.as_str()),
                    quoted_prefix(&caps.field)
                )),
                Err(error) => push(format!(
                    "contribution {}: invalid WorktreeField caps: {error}",
                    quoted_prefix(contribution.id.as_str())
                )),
            }
        }
    }
    match p.spec.command.first() {
        None => push("empty command".into()),
        Some(program) => {
            // A bare program must resolve on PATH; a path (absolute or
            // plugin-dir-relative) must exist and the relative form is
            // resolved against the effective cwd.
            let is_pathy = program.contains(std::path::MAIN_SEPARATOR) || program.contains('/');
            if is_pathy {
                let candidate = PathBuf::from(program);
                let resolved = if candidate.is_absolute() {
                    candidate
                } else {
                    p.effective_cwd().unwrap_or_default().join(candidate)
                };
                if !resolved.is_file() {
                    push(format!("command not found: {}", resolved.display()));
                }
            } else if thegn_core::util::which_path(program).is_none() {
                push(format!("command not on PATH: {program}"));
            }
        }
    }
    for (index, argument) in p.spec.command.iter().enumerate() {
        if argument.contains('\0') {
            push(format!("command argument {index} contains a NUL byte"));
        }
    }
    if p.spec.cwd.contains('\0') {
        push("cwd contains a NUL byte".into());
    }
    for (key, value) in &p.spec.env {
        if !valid_env_key(key) {
            push(format!(
                "env key {key:?} must be 1..={MAX_PLUGIN_ROUTING_ID_BYTES} bytes of [A-Za-z0-9_], not starting with a digit"
            ));
        }
        if !p.spec.trusted_native && (key.starts_with("LD_") || key.starts_with("DYLD_")) {
            push(format!(
                "env key {key:?} is not allowed for a sandboxed plugin because it can affect the dynamic loader"
            ));
        }
        if value.contains('\0') {
            push(format!("env {key} value contains a NUL byte"));
        }
    }
    let launch_bytes = launch_field_bytes(&p.spec);
    if launch_bytes > MAX_MANIFEST_BYTES {
        push(format!(
            "launch fields (command, cwd, env) are {launch_bytes} bytes; the limit is {MAX_MANIFEST_BYTES}"
        ));
    }
    out
}

/// Validate the whole discovered set (plus unparseable manifests): id
/// clashes, then per-spec problems for **enabled** plugins — a disabled
/// plugin's problems are informational, not check failures.
pub fn check_specs(cfg: &Config, config_dir: &Path) -> Vec<SpecProblem> {
    let (loaded, broken) = discover(cfg, config_dir);
    check_loaded(&loaded, broken)
}

/// Validate one discovered snapshot (including parse failures from discovery).
pub fn check_loaded(loaded: &[LoadedPlugin], broken: Vec<SpecProblem>) -> Vec<SpecProblem> {
    let mut normalized = loaded.to_vec();
    for plugin in normalized.iter_mut().filter(|plugin| plugin.spec.enabled) {
        clamp_sub_floor_intervals(plugin);
    }
    let mut out = broken;
    out.extend(duplicate_id_problems(
        normalized
            .iter()
            .map(|plugin| plugin.spec.manifest.id.as_str()),
    ));
    for p in normalized.iter().filter(|p| p.spec.enabled) {
        out.extend(check_spec(p));
    }
    out
}

/// Refuse one enabled, non-`trusted_native` plugin this host cannot sandbox
/// (THE-536C): the backend is missing, or a declared capability is one the
/// sandbox cannot enforce. `None` when it may load sandboxed (or is trusted).
pub fn native_trust_refusal(plugin: &LoadedPlugin) -> Option<SpecProblem> {
    native_trust_refusal_with(plugin, &super::sandbox::detect_backend())
}

/// [`native_trust_refusal`] against an explicit backend.
pub fn native_trust_refusal_with(
    plugin: &LoadedPlugin,
    backend: &super::sandbox::Backend,
) -> Option<SpecProblem> {
    if !plugin.spec.enabled || plugin.spec.trusted_native {
        return None;
    }
    let why = super::sandbox::unenforceable(plugin, backend)?;
    let declared = plugin
        .spec
        .manifest
        .capabilities
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let problem = if plugin.dir.is_some() {
        format!(
            concat!(
                "refused: {}, so filesystem, network, and process restrictions cannot be ",
                "enforced on plugin subprocesses for capabilities [{}]; move this plugin ",
                "directory out of plugins/ (or remove its plugin.toml), then declare it as a ",
                "[[plugins]] entry with absolute command and cwd paths and ",
                "trusted_native = true to run it unsandboxed with your full user authority"
            ),
            why, declared
        )
    } else {
        format!(
            concat!(
                "refused: {}, so filesystem, network, and process restrictions cannot be ",
                "enforced on plugin subprocesses for capabilities [{}]; add ",
                "trusted_native = true to the [[plugins]] entry to run it unsandboxed with ",
                "your full user authority"
            ),
            why, declared
        )
    };
    Some(SpecProblem {
        plugin: plugin.spec.manifest.id.as_str().to_string(),
        problem,
        rejection_kind: None,
    })
}

/// The `containment` label for one admitted plugin: the platform sandbox when
/// it is enabled, admitted and not trusted-native, `none` otherwise.
pub fn containment(admitted: &AdmittedPlugin) -> &'static str {
    let plugin = &admitted.plugin;
    if plugin.spec.enabled
        && !plugin.spec.trusted_native
        && matches!(admitted.decision, PluginDecision::Admitted(_))
    {
        if cfg!(target_os = "macos") {
            super::sandbox::CONTAINMENT_SANDBOX_EXEC
        } else {
            super::sandbox::CONTAINMENT_BWRAP
        }
    } else {
        super::sandbox::CONTAINMENT_NONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use thegn_core::plugin_api::{
        ADAPTER_DISPOSITIONS, AdapterDecision, ApiVersion, Contribution, ExtensionPoint,
        HOST_VERB_SUPPORT, PluginManifest, PluginMode, RejectionKind,
    };

    /// The missing-backend reason these tests admit against, so they behave
    /// the same on a host with a working bwrap (THE-536C).
    const MISSING_WHY: &str = "test: no plugin sandbox backend";

    fn missing_backend() -> crate::plugin::sandbox::Backend {
        crate::plugin::sandbox::Backend::Missing(MISSING_WHY.to_string())
    }

    /// Shadows the glob-imported `admit`: admission without a sandbox backend.
    fn admit(cfg: &Config, config_dir: &Path) -> AdmittedPluginSet {
        admit_with_backend(cfg, config_dir, &missing_backend())
    }

    /// Shadows the glob-imported `native_trust_refusal` the same way.
    fn native_trust_refusal(plugin: &LoadedPlugin) -> Option<SpecProblem> {
        native_trust_refusal_with(plugin, &missing_backend())
    }

    fn spec(id: &str, command: Vec<String>) -> PluginSpec {
        PluginSpec {
            manifest: PluginManifest {
                id: thegn_core::plugin_api::PluginId::new(id),
                name: id.to_string(),
                version: "0.1.0".into(),
                api: API_VERSION,
                capabilities: Vec::new(),
                contributions: Vec::new(),
            },
            command,
            cwd: String::new(),
            env: Default::default(),
            timeout_secs: 5,
            scopes: Vec::new(),
            mode: Default::default(),
            enabled: true,
            background: false,
            trusted_native: false,
        }
    }

    fn interval_contribution(id: &str, millis: u64) -> Contribution {
        Contribution {
            id: thegn_core::plugin_api::ContributionId::new(id),
            extension_point: ExtensionPoint::StatusBarSegment,
            label: id.into(),
            surface: Some(thegn_core::plugin_api::SurfaceId::new(format!(
                "{id}.surface"
            ))),
            cadence: CadenceHint::Interval { millis },
            metadata: Default::default(),
            caps: serde_json::Value::Null,
            chord: None,
        }
    }

    fn interval_spec(id: &str, millis: u64, enabled: bool) -> PluginSpec {
        let mut plugin = spec(id, vec!["true".into()]);
        plugin.enabled = enabled;
        plugin
            .manifest
            .capabilities
            .push(Capability::new("surface", "statusbar"));
        plugin
            .manifest
            .contributions
            .push(interval_contribution(&format!("{id}.interval"), millis));
        plugin
    }

    #[test]
    fn read_manifest_refuses_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real.toml");
        let link = tmp.path().join("link.toml");
        std::fs::write(&real, b"manifest = true").unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&real, &link, false) {
            if error.kind() == std::io::ErrorKind::Unsupported {
                return;
            }
            panic!("could not create symlink: {error}");
        }

        let error = read_manifest(&link).unwrap_err();
        assert!(error.contains("symlink"), "error: {error}");
    }

    #[test]
    fn read_manifest_reads_a_regular_file_and_digests_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("real.toml");
        let bytes = b"manifest = true\n";
        std::fs::write(&path, bytes).unwrap();

        let (text, digest) = read_manifest(&path).unwrap();
        assert_eq!(text.as_bytes(), bytes);
        assert_eq!(digest, digest_bytes(bytes));
    }

    #[test]
    fn read_manifest_refuses_over_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("over-limit.toml");
        let bytes = vec![b'x'; MAX_MANIFEST_BYTES + 1];
        std::fs::write(&path, &bytes).unwrap();

        let error = read_manifest(&path).unwrap_err();
        assert!(error.contains("exceeds"), "error: {error}");
    }

    #[test]
    fn discovers_config_then_directory_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins/hello");
        std::fs::create_dir_all(&dir).unwrap();
        let s = spec("dir-hello", vec!["true".into()]);
        std::fs::write(dir.join("plugin.toml"), toml::to_string(&s).unwrap()).unwrap();
        let mut cfg = Config::default();
        cfg.plugins.push(spec("cfg-first", vec!["true".into()]));
        let (loaded, problems) = discover(&cfg, tmp.path());
        assert!(problems.is_empty());
        let ids: Vec<_> = loaded
            .iter()
            .map(|p| p.spec.manifest.id.as_str().to_string())
            .collect();
        assert_eq!(ids, ["cfg-first", "dir-hello"]);
        // Directory plugins default their cwd to their own directory.
        assert_eq!(loaded[1].effective_cwd().as_deref(), Some(dir.as_path()));
        assert_eq!(loaded[0].effective_cwd(), None);
    }

    /// THE-3329: a directory plugin's relative `cwd` used to stay relative, so
    /// the process ran (and `plugin check` resolved its program) against
    /// whatever directory thegn was started in.
    #[test]
    fn directory_plugin_relative_cwd_resolves_against_the_plugin_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins/hello");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/tool"), "").unwrap();
        let mut s = spec("dir-hello", vec!["./tool".into()]);
        s.cwd = "bin".into();
        std::fs::write(dir.join("plugin.toml"), toml::to_string(&s).unwrap()).unwrap();

        let (loaded, problems) = discover(&Config::default(), tmp.path());
        assert!(problems.is_empty());
        let plugin = &loaded[0];
        assert_eq!(plugin.effective_cwd(), Some(dir.join("bin")));
        let problems = check_spec_fields(plugin);
        assert!(
            !problems
                .iter()
                .any(|p| p.problem.contains("command not found")),
            "{problems:?}"
        );

        let mut absolute = plugin.clone();
        absolute.spec.cwd = tmp.path().display().to_string();
        assert_eq!(absolute.effective_cwd().as_deref(), Some(tmp.path()));

        let mut config_entry = plugin.clone();
        config_entry.dir = None;
        assert_eq!(config_entry.effective_cwd(), Some(PathBuf::from("bin")));
    }

    #[test]
    fn directory_plugin_relative_cwd_must_be_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins/hello");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), "").unwrap();
        let mut plugin = LoadedPlugin {
            spec: spec("dir-hello", vec!["true".into()]),
            dir: Some(dir),
            trusted_native_ignored: false,
        };
        plugin.spec.cwd = "plugin.toml".into();
        assert_eq!(
            directory_cwd_problem(&plugin).as_deref(),
            Some("directory plugin cwd is not a directory")
        );
    }

    #[test]
    fn check_flags_missing_command_bad_api_and_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.plugins
            .push(spec("gone", vec!["thegn-no-such-plugin-binary".into()]));
        let mut bad = spec("future", vec!["true".into()]);
        bad.manifest.api = ApiVersion::new(9, 0, 0);
        cfg.plugins.push(bad);
        cfg.plugins.push(spec("gone", vec!["true".into()]));
        let problems = check_specs(&cfg, tmp.path());
        let text = problems
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("gone: command not on PATH"), "{text}");
        assert!(text.contains("future: incompatible api"), "{text}");
        assert!(text.contains("gone: duplicate plugin id"), "{text}");
    }

    #[test]
    fn check_spec_enforces_plugin_id_grammar() {
        let overlong = "x".repeat(MAX_PLUGIN_ID_BYTES + 1);
        for id in [
            "",
            "has:delimiter",
            "white space",
            "control\u{7}",
            "é",
            ".",
            "..",
            overlong.as_str(),
        ] {
            let loaded = LoadedPlugin {
                spec: spec(id, vec!["true".into()]),
                dir: None,
                trusted_native_ignored: false,
            };
            assert!(
                check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.contains("plugin id must be")),
                "id {id:?} should fail canonical grammar"
            );
        }
        let max_id = "x".repeat(MAX_PLUGIN_ID_BYTES);
        let loaded = LoadedPlugin {
            spec: spec(&max_id, vec!["true".into()]),
            dir: None,
            trusted_native_ignored: false,
        };
        assert!(
            !check_spec(&loaded)
                .iter()
                .any(|problem| problem.problem.contains("plugin id must be"))
        );
    }

    #[test]
    fn invalid_id_is_reported_without_blocking_a_valid_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let mut hello = spec("hello", vec!["true".into()]);
        hello.trusted_native = true;
        let cfg = Config {
            plugins: vec![spec("has:delimiter", vec!["true".into()]), hello],
            ..Default::default()
        };

        let problems = check_specs(&cfg, tmp.path());
        assert!(problems.iter().any(|problem| {
            problem.plugin == "has:delimiter" && problem.problem.contains("plugin id must be")
        }));

        let admitted = admit(&cfg, tmp.path());
        let startable = admitted.startable().unwrap();
        assert_eq!(startable.len(), 1);
        assert_eq!(startable[0].0.spec.manifest.id.as_str(), "hello");
        assert!(admitted.problems().iter().any(|problem| {
            problem.plugin == "has:delimiter" && problem.problem.contains("plugin id must be")
        }));
    }

    #[test]
    fn dot_id_is_reported_without_blocking_a_valid_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let mut hello = spec("hello", vec!["true".into()]);
        hello.trusted_native = true;
        let cfg = Config {
            plugins: vec![spec(".", vec!["true".into()]), hello],
            ..Default::default()
        };

        let problems = check_specs(&cfg, tmp.path());
        assert!(problems.iter().any(|problem| {
            problem.plugin == "." && problem.problem.contains("plugin id must be")
        }));

        let admitted = admit(&cfg, tmp.path());
        let startable = admitted.startable().unwrap();
        assert_eq!(startable.len(), 1);
        assert_eq!(startable[0].0.spec.manifest.id.as_str(), "hello");
        assert!(admitted.problems().iter().any(|problem| {
            problem.plugin == "." && problem.problem.contains("plugin id must be")
        }));
    }

    #[test]
    fn check_spec_accepts_worktree_field_and_rejects_invalid_field_name() {
        let mut plugin = spec("rowfield", vec!["true".into()]);
        plugin.mode = thegn_core::plugin_api::PluginMode::Resident;
        plugin
            .manifest
            .capabilities
            .push(Capability::new("surface", "rowfield"));
        plugin
            .manifest
            .contributions
            .push(thegn_core::plugin_api::Contribution {
                id: thegn_core::plugin_api::ContributionId::new("rowfield.detail"),
                extension_point: ExtensionPoint::WorktreeField,
                label: "CI".into(),
                surface: Some(thegn_core::plugin_api::SurfaceId::new("rowfield.ci")),
                cadence: CadenceHint::OnDemand,
                metadata: Default::default(),
                caps: serde_json::to_value(WorktreeFieldCaps {
                    field: "ci_status".into(),
                    slot: thegn_core::plugin_api::RowFieldSlot::Detail,
                })
                .unwrap(),
                chord: None,
            });
        let loaded = LoadedPlugin {
            spec: plugin.clone(),
            dir: None,
            trusted_native_ignored: false,
        };
        assert!(check_spec(&loaded).is_empty());

        let invalid_fields = [
            String::new(),
            "CI".into(),
            "has space".into(),
            "x".repeat(33),
        ];
        for field in &invalid_fields {
            let mut invalid = plugin.clone();
            invalid.manifest.contributions[0].caps = serde_json::json!({
                "field": field,
                "slot": "detail"
            });
            let problems = check_spec(&LoadedPlugin {
                spec: invalid,
                dir: None,
                trusted_native_ignored: false,
            });
            assert!(
                problems
                    .iter()
                    .any(|problem| problem.problem.contains("worktree field name")),
                "field {field:?} should be rejected: {problems:?}"
            );
        }
    }

    #[test]
    fn check_spec_bounds_timeout_and_interval_values() {
        for (value, valid) in [
            (0, false),
            (1, true),
            (3600, true),
            (3601, false),
            (u64::MAX, false),
        ] {
            let mut plugin = spec("bounded", vec!["true".into()]);
            plugin.timeout_secs = value;
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            assert_eq!(
                check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.contains("timeout_secs must be")),
                !valid,
                "timeout {value}"
            );
        }

        for (millis, valid) in [
            (99, false),
            (100, true),
            (86_400_000, true),
            (86_400_001, false),
            (u64::MAX, false),
        ] {
            let mut plugin = spec("bounded", vec!["true".into()]);
            plugin
                .manifest
                .capabilities
                .push(Capability::new("surface", "statusbar"));
            plugin
                .manifest
                .contributions
                .push(thegn_core::plugin_api::Contribution {
                    id: thegn_core::plugin_api::ContributionId::new("bounded.interval"),
                    extension_point: thegn_core::plugin_api::ExtensionPoint::StatusBarSegment,
                    label: "Bounded".into(),
                    surface: Some(thegn_core::plugin_api::SurfaceId::new("bounded.surface")),
                    cadence: CadenceHint::Interval { millis },
                    metadata: Default::default(),
                    caps: serde_json::Value::Null,
                    chord: None,
                });
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            assert_eq!(
                check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.contains("interval millis must be")),
                !valid,
                "interval {millis}"
            );
        }
    }

    #[test]
    fn clamp_sub_floor_intervals_uses_manifest_bounds_and_floor() {
        for (millis, requested) in [
            (99, None),
            (100, Some(100)),
            (999, Some(999)),
            (1_000, None),
            (5_000, None),
            (MAX_PLUGIN_INTERVAL_MILLIS, None),
            (MAX_PLUGIN_INTERVAL_MILLIS + 1, None),
            (u64::MAX, None),
        ] {
            let mut plugin = LoadedPlugin {
                spec: interval_spec("bounded", millis, true),
                dir: None,
                trusted_native_ignored: false,
            };
            let clamped = clamp_sub_floor_intervals(&mut plugin);
            let expected = requested
                .map(|requested| vec![("bounded.interval".to_string(), requested)])
                .unwrap_or_default();
            assert_eq!(clamped, expected, "interval {millis}");
            let expected_millis = requested
                .map(|_| PLUGIN_INTERVAL_FLOOR_MILLIS)
                .unwrap_or(millis);
            assert_eq!(
                plugin.spec.manifest.contributions[0].cadence,
                CadenceHint::Interval {
                    millis: expected_millis
                },
                "interval {millis}"
            );
            let invalid = check_spec(&plugin)
                .iter()
                .any(|problem| problem.problem.contains("interval millis must be"));
            assert_eq!(
                invalid,
                millis == 99 || millis == MAX_PLUGIN_INTERVAL_MILLIS + 1 || millis == u64::MAX
            );
        }
    }

    #[test]
    fn clamp_sub_floor_intervals_clamps_each_eligible_contribution() {
        let mut plugin = LoadedPlugin {
            spec: interval_spec("many", 250, true),
            dir: None,
            trusted_native_ignored: false,
        };
        plugin
            .spec
            .manifest
            .contributions
            .push(interval_contribution("many.high", 5_000));

        assert_eq!(
            clamp_sub_floor_intervals(&mut plugin),
            vec![("many.interval".to_string(), 250)]
        );
        assert_eq!(
            plugin.spec.manifest.contributions[0].cadence,
            CadenceHint::Interval { millis: 1_000 }
        );
        assert_eq!(
            plugin.spec.manifest.contributions[1].cadence,
            CadenceHint::Interval { millis: 5_000 }
        );
    }

    #[test]
    fn admit_refuses_untrusted_and_clamps_pretty_and_inline_interval_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let manifests = [
            toml::to_string(&interval_spec("pretty", 250, true)).unwrap(),
            r#"id = "inline"
name = "inline"
version = "0.1.0"
api = "0.4.0"
capabilities = ["surface:statusbar"]
command = ["true"]

[[contributions]]
id = "inline.interval"
extension_point = "StatusBarSegment"
label = "inline.interval"
surface = "inline.interval.surface"
cadence = { kind = "interval", millis = 250 }
"#
            .to_string(),
        ];

        for (index, source) in manifests.iter().enumerate() {
            let dir = tmp.path().join(format!("plugins/interval-{index}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("plugin.toml"), source).unwrap();

            let admitted = admit(&Config::default(), tmp.path());
            assert_eq!(admitted.plugins.len(), 1, "manifest {index}");
            let admitted_plugin = &admitted.plugins[0];
            assert!(matches!(
                &admitted_plugin.decision,
                PluginDecision::RefusedUntrusted(_)
            ));
            assert_eq!(
                admitted_plugin.plugin.spec.manifest.contributions[0].cadence,
                CadenceHint::Interval { millis: 1_000 }
            );
            assert_eq!(
                admitted_plugin.source_digest,
                digest_bytes(source.as_bytes())
            );
            assert!(check_specs(&Config::default(), tmp.path()).is_empty());

            let (loaded, problems) = discover(&Config::default(), tmp.path());
            assert!(problems.is_empty());
            assert_eq!(
                loaded[0].spec.manifest.contributions[0].cadence,
                CadenceHint::Interval { millis: 250 }
            );
            assert!(check_loaded(&loaded, Vec::new()).is_empty());
            assert_eq!(
                loaded[0].spec.manifest.contributions[0].cadence,
                CadenceHint::Interval { millis: 250 }
            );

            std::fs::remove_dir_all(tmp.path().join("plugins")).unwrap();
        }
    }

    #[test]
    fn admit_does_not_touch_disabled_plugin_intervals() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            plugins: vec![interval_spec("disabled", 250, false)],
            ..Default::default()
        };
        let admitted = admit(&cfg, tmp.path());
        assert!(matches!(
            &admitted.plugins[0].decision,
            PluginDecision::Disabled
        ));
        assert_eq!(
            admitted.plugins[0].plugin.spec.manifest.contributions[0].cadence,
            CadenceHint::Interval { millis: 250 }
        );
    }

    #[test]
    fn check_spec_rejects_capabilities_with_empty_or_control_components() {
        for capability in [
            Capability::new("", "target"),
            Capability::new("kind", ""),
            Capability::new("a\u{7}", "b"),
            Capability::new("kind", "é"),
            Capability::new("kind", "target value"),
            Capability::new("kind", "x".repeat(10_000)),
        ] {
            let mut plugin = spec("caps", vec!["true".into()]);
            plugin.manifest.capabilities.push(capability);
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            assert!(
                check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.contains("invalid capability"))
            );
        }

        let mut plugin = spec("caps", vec!["true".into()]);
        plugin
            .manifest
            .capabilities
            .push(Capability::new("kind", "x".repeat(10_000)));
        let problems = check_spec(&LoadedPlugin {
            spec: plugin,
            dir: None,
            trusted_native_ignored: false,
        });
        let problem = problems
            .iter()
            .find(|problem| problem.problem.contains("invalid capability"))
            .expect("hostile capability should be rejected");
        assert!(problem.problem.len() < 512, "problem: {problem:?}");

        for capability in [
            Capability::new("surface", "statusbar"),
            Capability::new("network", "203.0.113.2"),
            Capability::new("run", "tools/helper-v2"),
            Capability::new("run", "/usr/bin/git"),
            Capability::new("run", "./bin/helper"),
        ] {
            let mut plugin = spec("caps", vec!["true".into()]);
            plugin.manifest.capabilities.push(capability);
            assert!(
                check_spec(&LoadedPlugin {
                    spec: plugin,
                    dir: None,
                    trusted_native_ignored: false,
                })
                .iter()
                .all(|problem| !problem.problem.contains("invalid capability"))
            );
        }
    }

    #[test]
    fn check_spec_rejects_duplicate_capabilities() {
        let mut plugin = spec("caps", vec!["true".into()]);
        plugin
            .manifest
            .capabilities
            .push(Capability::new("surface", "statusbar"));
        plugin
            .manifest
            .capabilities
            .push(Capability::new("surface", "statusbar"));
        let problems = check_spec(&LoadedPlugin {
            spec: plugin,
            dir: None,
            trusted_native_ignored: false,
        });

        assert!(
            problems
                .iter()
                .any(|problem| problem.problem == "duplicate capability \"surface:statusbar\""),
            "duplicate capability should be rejected: {problems:?}"
        );
    }

    #[test]
    fn routing_id_grammar_has_one_accept_reject_table() {
        let overlong = "x".repeat(MAX_PLUGIN_ROUTING_ID_BYTES + 1);
        let hostile = "x".repeat(10_000);
        let cases = [
            ("a", true),
            ("A1_thing", true),
            ("hello-world", true),
            ("surface:statusbar", true),
            ("plugin.v1/alerts", true),
            ("", false),
            (".leading", false),
            ("trailing/", false),
            ("a..b", false),
            ("a//b", false),
            ("a::b", false),
            ("a--b", false),
            ("has space", false),
            ("é", false),
            ("control\u{7}", false),
        ];
        for (value, expected) in cases {
            assert_eq!(valid_routing_id(value), expected, "routing id {value:?}");
        }
        assert!(!valid_routing_id(&overlong));
        assert!(!valid_routing_id(&hostile));
    }

    #[test]
    fn disabled_specs_are_listed_but_not_check_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        let mut s = spec("off", vec!["thegn-no-such-plugin-binary".into()]);
        s.enabled = false;
        cfg.plugins.push(s);
        assert_eq!(discover(&cfg, tmp.path()).0.len(), 1);
        assert!(check_specs(&cfg, tmp.path()).is_empty());
    }

    #[test]
    fn unsupported_extension_point_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = spec("theme", vec!["true".into()]);
        s.manifest.contributions.push(Contribution {
            id: thegn_core::plugin_api::ContributionId::new("t"),
            extension_point: ExtensionPoint::Theme,
            label: "T".into(),
            surface: None,
            cadence: thegn_core::plugin_api::CadenceHint::OnDemand,
            metadata: Default::default(),
            caps: serde_json::Value::Null,
            chord: None,
        });
        let mut cfg = Config::default();
        cfg.plugins.push(s);
        let problems = check_specs(&cfg, tmp.path());
        assert!(
            problems
                .iter()
                .any(|p| p.problem.contains("unsupported extension point")),
            "{problems:?}"
        );
    }

    #[test]
    fn broken_manifest_is_a_check_failure_but_not_a_discovery_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins/broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), "not = [valid").unwrap();
        let cfg = Config::default();
        let (loaded, problems) = discover(&cfg, tmp.path());
        assert!(loaded.is_empty());
        assert_eq!(problems.len(), 1);
        let problems = check_specs(&cfg, tmp.path());
        assert!(
            problems
                .iter()
                .any(|p| p.problem.contains("does not parse")),
            "{problems:?}"
        );
    }

    #[test]
    fn unreadable_plugins_path_is_reported_but_missing_path_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins_path = tmp.path().join("plugins");
        std::fs::write(&plugins_path, "not a directory").unwrap();
        let (loaded, problems) = discover(&Config::default(), tmp.path());
        assert!(loaded.is_empty());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].problem.contains("not a directory"));

        let missing = tempfile::tempdir().unwrap();
        assert!(discover(&Config::default(), missing.path()).1.is_empty());
    }

    #[test]
    fn manifest_size_limit_rejects_over_limit_and_accepts_exact_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join("plugins/limited");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let spec_text = toml::to_string(&spec("limited", vec!["true".into()])).unwrap();
        let mut exact = format!("{spec_text}\n");
        assert!(exact.len() < MAX_MANIFEST_BYTES);
        writeln!(
            exact,
            "#{}",
            "x".repeat(MAX_MANIFEST_BYTES - exact.len() - 2)
        )
        .expect("writing to String cannot fail");
        assert_eq!(exact.len(), MAX_MANIFEST_BYTES);
        std::fs::write(plugin_dir.join("plugin.toml"), &exact).unwrap();
        let (loaded, problems) = discover(&Config::default(), tmp.path());
        assert_eq!(loaded.len(), 1);
        assert!(problems.is_empty());

        std::fs::write(plugin_dir.join("plugin.toml"), format!("{exact}x")).unwrap();
        let (loaded, problems) = discover(&Config::default(), tmp.path());
        assert!(loaded.is_empty());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].problem.contains("exceeds"));
    }

    #[test]
    fn plugin_directory_count_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins_dir = tmp.path().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        for index in 0..=MAX_PLUGIN_DIRS {
            let plugin_dir = plugins_dir.join(format!("plugin-{index}"));
            std::fs::create_dir(&plugin_dir).unwrap();
            std::fs::write(plugin_dir.join("plugin.toml"), "").unwrap();
        }
        let (loaded, problems) = discover(&Config::default(), tmp.path());
        assert!(loaded.is_empty());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].problem.contains("directory count exceeds"));
    }

    #[test]
    fn plugin_directory_count_ignores_directories_without_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins_dir = tmp.path().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        for index in 0..=MAX_PLUGIN_DIRS {
            std::fs::create_dir(plugins_dir.join(format!("empty-{index}"))).unwrap();
        }
        let (loaded, problems) = discover(&Config::default(), tmp.path());
        assert!(loaded.is_empty());
        assert!(problems.is_empty());
    }

    #[test]
    fn check_spec_rejects_noncanonical_contribution_and_surface_ids() {
        let make_contribution = |id: &str, surface: &str| Contribution {
            id: thegn_core::plugin_api::ContributionId::new(id),
            extension_point: ExtensionPoint::StatusBarSegment,
            label: "Segment".into(),
            surface: Some(thegn_core::plugin_api::SurfaceId::new(surface)),
            cadence: CadenceHint::OnDemand,
            metadata: Default::default(),
            caps: serde_json::Value::Null,
            chord: None,
        };
        let long_id = "x".repeat(MAX_PLUGIN_ROUTING_ID_BYTES + 1);
        for id in ["", "a:b", "a\u{7}", long_id.as_str()] {
            let mut plugin = spec("routing", vec!["true".into()]);
            plugin
                .manifest
                .contributions
                .push(make_contribution(id, "seg"));
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            assert!(
                check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.contains("invalid id")),
                "contribution id {id:?} should fail"
            );
        }
        let long_surface = "x".repeat(MAX_PLUGIN_ROUTING_ID_BYTES + 1);
        for surface in ["", "a:b", "a\u{7}", long_surface.as_str()] {
            let mut plugin = spec("routing", vec!["true".into()]);
            plugin
                .manifest
                .contributions
                .push(make_contribution("seg", surface));
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            assert!(
                check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.contains("invalid surface")),
                "surface id {surface:?} should fail"
            );
        }
        let mut plugin = spec("routing", vec!["true".into()]);
        plugin
            .manifest
            .capabilities
            .push(Capability::new("surface", "statusbar"));
        plugin
            .manifest
            .contributions
            .push(make_contribution("é", "n/alerts"));
        let problems = check_spec(&LoadedPlugin {
            spec: plugin,
            dir: None,
            trusted_native_ignored: false,
        });
        assert!(
            problems
                .iter()
                .any(|problem| problem.problem.contains("invalid id")),
            "unicode contribution id should fail: {problems:?}"
        );
    }

    #[test]
    fn shipped_example_manifests_pass_routing_grammar() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (name, text) in [
            (
                "hello",
                include_str!("../../../../examples/plugins/hello/plugin.toml"),
            ),
            (
                "fixtures",
                include_str!("../../../../examples/plugins/fixtures/plugin.toml"),
            ),
            (
                "cell-grid",
                include_str!("../../../../examples/plugins/cell-grid/plugin.toml"),
            ),
        ] {
            let plugin: PluginSpec = toml::from_str(text).unwrap();
            let problems = check_spec(&LoadedPlugin {
                spec: plugin,
                dir: Some(root.join("examples/plugins").join(name)),
                trusted_native_ignored: false,
            });
            assert!(
                problems
                    .iter()
                    .all(|problem| !problem.problem.contains("invalid")),
                "example {name}: {problems:?}"
            );
        }
    }

    #[test]
    fn canonical_support_table_drives_the_loader_and_public_docs() {
        let contract = host_contract();
        let developer_guide = include_str!("../../../../docs/extending/plugin.md");
        let help = include_str!("../../../../docs/help/plugins.md");
        // The help page is also shown in the app, where a link out of
        // `docs/help` resolves to nothing, so it names the file and section.
        assert!(help.contains("(`docs/extending/plugin.md`, \"Current host support\""));
        assert!(developer_guide.contains("\n## Current host support"));
        assert!(!help.contains("are reserved wire vocabulary"));
        assert!(!help.contains("are deferred wire vocabulary"));
        for row in HOST_EXTENSION_SUPPORT {
            let name = row.extension_point.wire_name();
            assert!(
                developer_guide.contains(name),
                "developer guide omits {name}"
            );
            assert!(help.contains(name), "plugin help omits {name}");
            assert_eq!(
                contract
                    .available_extension_points
                    .contains(&row.extension_point),
                row.state == thegn_core::plugin_api::SupportState::Wired,
                "loader support differs from the canonical row for {name}"
            );
            if let Some(required) = row.required_capability {
                let expected_grant = HOST_EXTENSION_SUPPORT.iter().any(|candidate| {
                    candidate.state == SupportState::Wired
                        && candidate.required_capability == Some(required)
                });
                assert_eq!(
                    contract
                        .granted_capabilities
                        .contains(&Capability::parse(required).unwrap()),
                    expected_grant,
                    "loader grant differs from the canonical rows for {required} (observed at {name})"
                );
            }
            let state = match row.state {
                SupportState::Wired => "wired",
                SupportState::SeparateAdapter => "separate adapter",
                SupportState::Reserved => "reserved",
            };
            let documented_state = developer_guide.lines().find_map(|line| {
                let cells = line
                    .strip_prefix('|')?
                    .split('|')
                    .map(str::trim)
                    .collect::<Vec<_>>();
                (cells.len() > 1 && cells[0].trim_matches('`') == name).then_some(cells[1])
            });
            assert_eq!(
                documented_state,
                Some(state),
                "developer guide support state differs for {name}"
            );
        }
        assert!(developer_guide.contains("x-thegn-extension-support"));
        assert!(developer_guide.contains("x-thegn-host-verb-support"));
        assert!(developer_guide.contains("x-thegn-host-call-capabilities"));
        assert!(help.contains("may subscribe to `thegn.worktree_scanned`"));
        assert!(help.contains("accepted `WorktreeField` contribution and valid caps"));
        assert!(help.contains("`emit` is reserved"));
        assert!(help.contains("`io` and `host.value` are also reserved"));
        assert!(!help.contains("64 event kinds"));
        assert!(!help.contains("retained events"));

        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../docs/api/plugin-api-0.6.json"))
                .expect("API schema JSON");
        let schema_verbs = schema["x-thegn-host-verb-support"]
            .as_array()
            .expect("host verb support rows");
        for verb in ["subscribe", "io", "emit", "host.value"] {
            let row = HOST_VERB_SUPPORT
                .iter()
                .find(|row| row.verb.method_name() == verb)
                .unwrap_or_else(|| panic!("canonical support omits {verb}"));
            let state = match row.state {
                SupportState::Wired => "wired",
                SupportState::SeparateAdapter => "separate adapter",
                SupportState::Reserved => "reserved",
            };
            let modes = if row.modes.is_empty() {
                "—".to_owned()
            } else {
                row.mode_names()
                    .into_iter()
                    .map(|mode| mode.replace('_', "-"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let documented = developer_guide.lines().find_map(|line| {
                let cells = line
                    .strip_prefix('|')?
                    .split('|')
                    .map(str::trim)
                    .collect::<Vec<_>>();
                (cells.len() >= 4 && cells[0].trim_matches('`') == verb).then_some(cells)
            });
            let documented = documented.unwrap_or_else(|| panic!("host verb docs omit {verb}"));
            assert_eq!(documented[1], state, "wrong documented state for {verb}");
            assert_eq!(
                documented[2], row.authority,
                "wrong documented authority for {verb}"
            );
            assert_eq!(documented[3], modes, "wrong documented modes for {verb}");

            let schema_row = schema_verbs
                .iter()
                .find(|candidate| candidate["verb"].as_str() == Some(verb))
                .unwrap_or_else(|| panic!("schema support omits {verb}"));
            assert_eq!(schema_row["state"], state, "wrong schema state for {verb}");
            assert_eq!(
                schema_row["authority"], row.authority,
                "wrong schema authority for {verb}"
            );
            assert_eq!(
                schema_row["modes"],
                serde_json::json!(row.mode_names()),
                "wrong schema modes for {verb}"
            );
        }

        for disposition in ADAPTER_DISPOSITIONS {
            let name = disposition.extension_point.wire_name();
            let row = developer_guide.lines().find_map(|line| {
                let cells = line
                    .strip_prefix('|')?
                    .split('|')
                    .map(str::trim)
                    .collect::<Vec<_>>();
                // Eight columns plus the empty cell after the closing pipe;
                // the seven-column support matrix never matches.
                (cells.len() >= 9 && cells[0].trim_matches('`') == name).then_some(cells)
            });
            let row = row.unwrap_or_else(|| panic!("adapter disposition omits {name}"));
            assert_eq!(
                row[1],
                disposition.decision.as_str(),
                "wrong disposition for {name}"
            );
            assert_eq!(
                row[2], disposition.owner_issue,
                "wrong owner issue for {name}"
            );
            assert_eq!(row[3].trim_matches('`'), disposition.capability);
            if disposition.host_call_scopes.is_empty() {
                assert_eq!(row[4], "none", "unexpected host-call scopes for {name}");
            }
            assert_eq!(
                row[6], disposition.lifecycle_and_resources,
                "wrong lifecycle and resource boundary for {name}"
            );
            assert_eq!(
                row[7], disposition.trust_boundary,
                "wrong trust boundary for {name}"
            );
            assert!(help.contains(name), "plugin help omits {name}");
        }

        let example: PluginSpec = toml::from_str(include_str!(
            "../../../../examples/plugins/hello/plugin.toml"
        ))
        .unwrap();
        assert_eq!(example.manifest.api, API_VERSION);
        assert!(negotiate(&example).is_ok());
    }

    #[test]
    fn plugin_check_reports_every_non_adopted_adapter_as_typed_unsupported() {
        for disposition in ADAPTER_DISPOSITIONS
            .iter()
            .filter(|row| row.decision != AdapterDecision::Adopt)
        {
            let name = disposition.extension_point.wire_name();
            let mut plugin_spec = spec("adapter-check", vec!["true".into()]);
            plugin_spec.mode = PluginMode::Resident;
            plugin_spec
                .manifest
                .capabilities
                .push(Capability::parse(disposition.capability).unwrap());
            plugin_spec.manifest.contributions.push(Contribution {
                id: thegn_core::plugin_api::ContributionId::new("adapter-check.row"),
                extension_point: disposition.extension_point.clone(),
                label: "Adapter".into(),
                surface: Some(thegn_core::plugin_api::SurfaceId::new(
                    "adapter-check.surface",
                )),
                cadence: CadenceHint::OnDemand,
                metadata: Default::default(),
                caps: serde_json::Value::Null,
                chord: None,
            });

            let negotiated = negotiate(&plugin_spec).unwrap();
            assert!(negotiated.accepted_contributions.is_empty(), "{name}");
            assert!(
                !negotiated
                    .supported_extension_points
                    .contains(&disposition.extension_point),
                "{name} must not be registrable at runtime"
            );
            assert_eq!(
                negotiated.rejected_contributions[0].kind,
                RejectionKind::Unsupported {
                    state: Some(SupportState::Reserved)
                },
                "{name}"
            );

            let tmp = tempfile::tempdir().unwrap();
            let cfg = Config {
                plugins: vec![plugin_spec.clone()],
                ..Default::default()
            };
            let admitted = admit(&cfg, tmp.path());
            let admitted_problems = admitted.problems();
            assert_eq!(
                admitted_problems[0].rejection_kind,
                Some(RejectionKind::Unsupported {
                    state: Some(SupportState::Reserved)
                }),
                "admission must preserve the unsupported type for {name}"
            );
            assert!(
                admitted_problems[0]
                    .to_string()
                    .contains("unsupported (reserved):"),
                "plugin check output must expose a stable unsupported result: {admitted_problems:?}"
            );
            assert!(admitted.startable().is_err(), "{name} must not start");

            let problems = check_spec(&LoadedPlugin {
                spec: plugin_spec,
                dir: None,
                trusted_native_ignored: false,
            });
            assert!(
                problems.iter().any(|problem| problem
                    .problem
                    .contains(&format!("unsupported extension point {name}: reserved"))),
                "plugin check must report {name} unsupported: {problems:?}"
            );
            assert_eq!(
                problems[0].rejection_kind,
                Some(RejectionKind::Unsupported {
                    state: Some(SupportState::Reserved)
                }),
                "standalone check must preserve the unsupported type for {name}"
            );
        }
    }

    #[test]
    fn mixed_manifest_with_deferred_adapter_is_typed_and_non_startable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plugin_spec = spec("mixed-adapter", vec!["true".into()]);
        plugin_spec.mode = PluginMode::Resident;
        plugin_spec.manifest.capabilities.extend([
            Capability::new("surface", "statusbar"),
            Capability::new("surface", "provider"),
        ]);
        plugin_spec
            .manifest
            .contributions
            .push(interval_contribution("mixed-adapter.status", 1_000));
        plugin_spec.manifest.contributions.push(Contribution {
            id: thegn_core::plugin_api::ContributionId::new("mixed-adapter.ci"),
            extension_point: ExtensionPoint::CiProvider,
            label: "CI".into(),
            surface: Some(thegn_core::plugin_api::SurfaceId::new("mixed-adapter.ci")),
            cadence: CadenceHint::OnDemand,
            metadata: Default::default(),
            caps: serde_json::Value::Null,
            chord: None,
        });
        let cfg = Config {
            plugins: vec![plugin_spec],
            ..Default::default()
        };
        let negotiated = negotiate(&cfg.plugins[0]).unwrap();
        assert_eq!(negotiated.accepted_contributions.len(), 1);
        assert_eq!(negotiated.rejected_contributions.len(), 1);

        let admitted = admit(&cfg, tmp.path());
        assert_eq!(
            admitted.plugins[0].plugin.spec.manifest.contributions.len(),
            2
        );
        let PluginDecision::Invalid(problems) = &admitted.plugins[0].decision else {
            panic!("a rejected deferred adapter must invalidate the whole plugin");
        };
        assert_eq!(problems.len(), 1);
        assert_eq!(
            problems[0].rejection_kind,
            Some(RejectionKind::Unsupported {
                state: Some(SupportState::Reserved)
            })
        );
        assert!(admitted.startable().is_err());
    }

    #[test]
    fn untrusted_gated_plugin_is_refused_with_the_config_line() {
        let mut plugin_spec = spec("untrusted", vec!["true".into()]);
        plugin_spec
            .manifest
            .capabilities
            .push(Capability::new("network", "203.0.113.2"));
        let plugin = LoadedPlugin {
            spec: plugin_spec,
            dir: None,
            trusted_native_ignored: false,
        };
        let problem = native_trust_refusal(&plugin).expect("gated plugin is refused");
        assert!(problem.to_string().contains("untrusted"));
        assert!(problem.problem.contains("network:203.0.113.2"));
        assert!(problem.problem.contains("trusted_native = true"));
        assert!(problem.problem.contains("the [[plugins]] entry"));
        assert!(
            problem
                .problem
                .contains("filesystem, network, and process restrictions")
        );
        assert!(problem.problem.contains(MISSING_WHY));
    }

    #[test]
    fn untrusted_surface_only_plugin_is_refused_until_native_isolation_exists() {
        let plugin_spec: PluginSpec = toml::from_str(include_str!(
            "../../../../examples/plugins/hello/plugin.toml"
        ))
        .unwrap();
        let plugin = LoadedPlugin {
            spec: plugin_spec,
            dir: None,
            trusted_native_ignored: false,
        };

        let problem = native_trust_refusal(&plugin).expect("surface grants do not sandbox code");
        assert!(
            problem
                .problem
                .contains("filesystem, network, and process restrictions")
        );
        assert!(problem.problem.contains(MISSING_WHY));
        assert!(problem.problem.contains("trusted_native = true"));
    }

    #[test]
    fn admission_blocks_a_surface_only_plugin_before_startup() {
        let plugin_spec: PluginSpec = toml::from_str(include_str!(
            "../../../../examples/plugins/hello/plugin.toml"
        ))
        .unwrap();
        let cfg = Config {
            plugins: vec![plugin_spec],
            ..Default::default()
        };
        let admitted = admit(&cfg, Path::new("/unused-plugin-config"));

        assert!(matches!(
            &admitted.plugins[0].decision,
            PluginDecision::RefusedUntrusted(_)
        ));
        // A refused plugin is excluded from the startable set without
        // rejecting its peers (see `AdmittedPluginSet::startable`).
        assert!(admitted.startable().unwrap().is_empty());
    }

    #[test]
    fn user_trusted_native_plugin_is_not_refused_for_missing_isolation() {
        let mut plugin_spec: PluginSpec = toml::from_str(include_str!(
            "../../../../examples/plugins/hello/plugin.toml"
        ))
        .unwrap();
        plugin_spec.trusted_native = true;
        let plugin = LoadedPlugin {
            spec: plugin_spec,
            dir: None,
            trusted_native_ignored: false,
        };

        assert!(native_trust_refusal(&plugin).is_none());
    }

    #[test]
    fn admission_allows_an_explicitly_trusted_native_plugin() {
        let mut plugin_spec = spec("trusted", vec!["true".into()]);
        plugin_spec.trusted_native = true;
        let admitted = admit(
            &Config {
                plugins: vec![plugin_spec],
                ..Default::default()
            },
            Path::new("/unused-plugin-config"),
        );

        assert!(matches!(
            &admitted.plugins[0].decision,
            PluginDecision::Admitted(_)
        ));
        assert!(admitted.startable().is_ok());
    }

    #[test]
    fn capability_sandbox_refusal_names_filesystem_network_and_process_grants() {
        for (kind, target) in [
            ("fs", "read"),
            ("network", "203.0.113.1:443"),
            ("process", "spawn"),
        ] {
            let mut plugin_spec = spec("untrusted", vec!["true".into()]);
            plugin_spec
                .manifest
                .capabilities
                .push(Capability::new(kind, target));
            let plugin = LoadedPlugin {
                spec: plugin_spec,
                dir: None,
                trusted_native_ignored: false,
            };

            let problem = native_trust_refusal(&plugin)
                .unwrap_or_else(|| panic!("{kind} grant must be refused without enforcement"));
            assert!(problem.problem.contains(&format!("{kind}:{target}")));
            assert!(
                problem
                    .problem
                    .contains("filesystem, network, and process restrictions")
            );
            assert!(problem.problem.contains(MISSING_WHY));
            assert!(problem.problem.contains("plugin subprocesses"));
        }
    }

    #[test]
    fn directory_plugin_cannot_trust_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins/self-trusting");
        std::fs::create_dir_all(&dir).unwrap();
        let mut plugin_spec = spec("self-trusting", vec!["true".into()]);
        plugin_spec
            .manifest
            .capabilities
            .push(Capability::new("network", "203.0.113.2"));
        plugin_spec.trusted_native = true;
        std::fs::write(
            dir.join("plugin.toml"),
            toml::to_string(&plugin_spec).unwrap(),
        )
        .unwrap();

        let (loaded, problems) = discover(&Config::default(), tmp.path());
        assert!(problems.is_empty());
        assert!(!loaded[0].spec.trusted_native);
        assert!(loaded[0].trusted_native_ignored);
        let problem = native_trust_refusal(&loaded[0]).expect("manifest trust is ignored");
        assert!(
            problem
                .problem
                .contains("move this plugin directory out of plugins/")
        );
        assert!(problem.problem.contains("remove its plugin.toml"));
        assert!(problem.problem.contains("absolute command and cwd paths"));
    }

    #[test]
    fn admission_refuses_each_untrusted_plugin_in_the_set() {
        let mut gated = spec("untrusted", vec!["true".into()]);
        gated
            .manifest
            .capabilities
            .push(Capability::new("network", "203.0.113.2"));
        let surface: PluginSpec = toml::from_str(include_str!(
            "../../../../examples/plugins/hello/plugin.toml"
        ))
        .unwrap();
        let loaded = [
            LoadedPlugin {
                spec: gated,
                dir: None,
                trusted_native_ignored: false,
            },
            LoadedPlugin {
                spec: surface,
                dir: None,
                trusted_native_ignored: false,
            },
        ];
        assert!(check_loaded(&loaded, Vec::new()).is_empty());
        assert!(native_trust_refusal(&loaded[0]).is_some());
        assert!(native_trust_refusal(&loaded[1]).is_some());
    }

    #[test]
    fn admit_marks_a_negotiate_failure_invalid_and_blocks_startable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut invalid = spec("future", vec!["true".into()]);
        invalid.manifest.api = ApiVersion::new(9, 0, 0);
        let cfg = Config {
            plugins: vec![invalid],
            ..Default::default()
        };

        let admitted = admit(&cfg, tmp.path());
        let PluginDecision::Invalid(problems) = &admitted.plugins[0].decision else {
            panic!("incompatible api must be invalid");
        };
        assert!(
            problems
                .iter()
                .any(|problem| problem.problem.contains("incompatible api"))
        );
        assert_eq!(admitted.startable().unwrap_err(), admitted.problems());
    }

    #[test]
    fn admit_records_stable_digests_that_change_with_manifest_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins/digest");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("plugin.toml");
        let source = toml::to_string(&spec("digest", vec!["true".into()])).unwrap();
        std::fs::write(&manifest, &source).unwrap();

        let first = admit(&Config::default(), tmp.path());
        let same = admit(&Config::default(), tmp.path());
        assert_eq!(
            first.plugins[0].source_digest,
            same.plugins[0].source_digest
        );
        assert_eq!(first.digest, same.digest);

        std::fs::write(&manifest, format!("{source}\n")).unwrap();
        let changed = admit(&Config::default(), tmp.path());
        assert_ne!(
            first.plugins[0].source_digest,
            changed.plugins[0].source_digest
        );
        assert_ne!(first.digest, changed.digest);
    }

    // Positive control: exact duplicate ids retain the established diagnostic.
    #[test]
    fn admit_set_problems_include_duplicate_ids_and_discovery_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let bad_dir = tmp.path().join("plugins/broken");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("plugin.toml"), "not = [valid").unwrap();
        let cfg = Config {
            plugins: vec![
                spec("same", vec!["true".into()]),
                spec("same", vec!["true".into()]),
            ],
            ..Default::default()
        };

        let admitted = admit(&cfg, tmp.path());
        assert!(
            admitted
                .set_problems
                .iter()
                .any(|problem| problem.problem == "duplicate plugin id")
        );
        assert!(
            admitted
                .set_problems
                .iter()
                .any(|problem| problem.problem.contains("plugin.toml does not parse"))
        );
        // Refused plugins are reported by `problems()` but never block the set.
        assert_eq!(admitted.set_problems, admitted.startable().unwrap_err());
    }

    #[test]
    fn admit_refuses_a_plugin_whose_contributions_share_a_surface() {
        use thegn_core::plugin_api::{ContributionId, PluginMode, SurfaceId};

        let tmp = tempfile::tempdir().unwrap();
        let mut duplicate_surface = spec("dupsurf", vec!["true".into()]);
        duplicate_surface.mode = PluginMode::Resident;
        duplicate_surface.manifest.capabilities = vec![Capability::new("surface", "statusbar")];
        for id in ["dupsurf.a", "dupsurf.b"] {
            duplicate_surface.manifest.contributions.push(Contribution {
                id: ContributionId::new(id),
                extension_point: ExtensionPoint::StatusBarSegment,
                label: id.into(),
                surface: Some(SurfaceId::new("dupsurf.seg")),
                cadence: CadenceHint::OnDemand,
                metadata: Default::default(),
                caps: serde_json::Value::Null,
                chord: None,
            });
        }

        let admitted = admit(
            &Config {
                plugins: vec![duplicate_surface],
                ..Default::default()
            },
            tmp.path(),
        );
        let plugin = admitted
            .plugins
            .iter()
            .find(|plugin| plugin.plugin.spec.manifest.id.as_str() == "dupsurf")
            .unwrap();
        match &plugin.decision {
            PluginDecision::Invalid(problems) => assert!(
                problems
                    .iter()
                    .any(|problem| problem.problem.contains("duplicate surface dupsurf.seg"))
            ),
            decision => panic!("expected invalid plugin decision, got {decision:?}"),
        }
        assert!(admitted.startable().is_err());
    }

    #[test]
    fn launch_fields_with_nul_bytes_are_refused() {
        let cases = [
            (
                spec("argv-nul", vec!["true".into(), "a\0b".into()]),
                "command argument 1 contains a NUL byte",
            ),
            (
                {
                    let mut plugin = spec("cwd-nul", vec!["true".into()]);
                    plugin.cwd = "x\0y".into();
                    plugin
                },
                "cwd contains a NUL byte",
            ),
            (
                {
                    let mut plugin = spec("env-nul", vec!["true".into()]);
                    plugin.env.insert("KEY".into(), "v\0".into());
                    plugin
                },
                "env KEY value contains a NUL byte",
            ),
            (
                {
                    let mut plugin = spec("env-key-nul", vec!["true".into()]);
                    plugin.env.insert("KE\0Y".into(), "value".into());
                    plugin
                },
                "env key \"KE\\0Y\" must be 1..=128 bytes of [A-Za-z0-9_], not starting with a digit",
            ),
        ];

        for (plugin, expected_problem) in cases {
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            let problems = check_spec(&loaded);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].problem, expected_problem);
        }

        let tmp = tempfile::tempdir().unwrap();
        let mut env_nul = spec("env-nul", vec!["true".into()]);
        env_nul.env.insert("KEY".into(), "v\0".into());
        let admitted = admit(
            &Config {
                plugins: vec![env_nul],
                ..Default::default()
            },
            tmp.path(),
        );
        assert!(matches!(
            &admitted.plugins[0].decision,
            PluginDecision::Invalid(problems)
                if problems.iter().any(|problem| problem.problem == "env KEY value contains a NUL byte")
        ));
    }

    #[test]
    fn env_key_grammar_is_enforced() {
        let invalid = [
            "".to_string(),
            "1A".to_string(),
            "A=B".to_string(),
            "A B".to_string(),
            "é".to_string(),
            "A\u{7}".to_string(),
            "K".repeat(MAX_PLUGIN_ROUTING_ID_BYTES + 1),
        ];
        for key in invalid {
            let mut plugin = spec("env-key", vec!["true".into()]);
            plugin.env.insert(key.clone(), "value".into());
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            assert!(
                check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.starts_with("env key ")),
                "key {key:?} should fail the env key grammar"
            );
        }

        for key in [
            "A".to_string(),
            "_X1".to_string(),
            "PATH".to_string(),
            "lower_case".to_string(),
            "K".repeat(MAX_PLUGIN_ROUTING_ID_BYTES),
        ] {
            let mut plugin = spec("env-key", vec!["true".into()]);
            plugin.env.insert(key.clone(), "value".into());
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            assert!(
                !check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.starts_with("env key ")),
                "key {key:?} should pass the env key grammar"
            );
        }
    }

    #[test]
    fn sandboxed_plugins_cannot_set_dynamic_loader_environment() {
        for key in ["LD_PRELOAD", "LD_LIBRARY_PATH", "DYLD_INSERT_LIBRARIES"] {
            let mut plugin = spec("loader-env", vec!["true".into()]);
            plugin.env.insert(key.into(), "/tmp/hook.dylib".into());
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            assert!(
                check_spec(&loaded)
                    .iter()
                    .any(|problem| problem.problem.contains("dynamic loader")),
                "key {key} should be refused for a sandboxed plugin"
            );
        }

        let mut trusted = spec("trusted-loader-env", vec!["true".into()]);
        trusted.trusted_native = true;
        trusted
            .env
            .insert("LD_PRELOAD".into(), "/tmp/hook.so".into());
        let loaded = LoadedPlugin {
            spec: trusted,
            dir: None,
            trusted_native_ignored: false,
        };
        assert!(
            !check_spec(&loaded)
                .iter()
                .any(|problem| problem.problem.contains("dynamic loader"))
        );
    }

    #[test]
    fn launch_field_budget_boundaries() {
        let base = spec("budget", vec!["true".into()]);
        let base_bytes = launch_field_bytes(&base);
        let exact_padding_len = MAX_MANIFEST_BYTES - base_bytes - 1;

        for (padding_len, expected_bytes, refused) in [
            (exact_padding_len - 1, MAX_MANIFEST_BYTES - 1, false),
            (exact_padding_len, MAX_MANIFEST_BYTES, false),
            (exact_padding_len + 1, MAX_MANIFEST_BYTES + 1, true),
        ] {
            let mut plugin = base.clone();
            plugin.command.push("x".repeat(padding_len));
            let actual_bytes = launch_field_bytes(&plugin);
            assert_eq!(
                actual_bytes, expected_bytes,
                "computed launch bytes: {actual_bytes}"
            );
            let loaded = LoadedPlugin {
                spec: plugin,
                dir: None,
                trusted_native_ignored: false,
            };
            let problems = check_spec(&loaded);
            let budget_problem = problems.iter().find(|problem| {
                problem
                    .problem
                    .starts_with("launch fields (command, cwd, env)")
            });
            assert_eq!(
                budget_problem.is_some(),
                refused,
                "computed launch bytes: {actual_bytes}; problems: {problems:?}"
            );
            if refused {
                let expected_problem = format!(
                    "launch fields (command, cwd, env) are {} bytes; the limit is {MAX_MANIFEST_BYTES}",
                    MAX_MANIFEST_BYTES + 1
                );
                assert_eq!(
                    budget_problem.map(|problem| problem.problem.as_str()),
                    Some(expected_problem.as_str()),
                    "computed launch bytes: {actual_bytes}"
                );
            }
        }
    }

    #[test]
    fn case_only_duplicate_ids_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            plugins: vec![
                spec("Hello", vec!["true".into()]),
                spec("hello", vec!["true".into()]),
            ],
            ..Default::default()
        };
        let expected = "duplicate plugin id (differs only by case from \"Hello\")";

        for problems in [
            check_specs(&cfg, tmp.path()),
            admit(&cfg, tmp.path()).set_problems,
        ] {
            assert!(
                problems
                    .iter()
                    .any(|problem| { problem.plugin == "hello" && problem.problem == expected }),
                "case-only duplicate diagnostic missing: {problems:?}"
            );
        }
        assert!(admit(&cfg, tmp.path()).startable().is_err());
    }
}
