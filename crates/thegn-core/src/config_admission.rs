//! The typed, bounded core configuration admission boundary.
//!
//! This module accepts already-captured sources.  It deliberately owns no
//! filesystem, environment enumeration, database, or host-process side
//! effects.  The host will wire those capture seams in a later chunk; until
//! then the legacy loader remains available for existing callers, but this
//! boundary never calls its fallback-to-default path.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::io;

use sha2::{Digest, Sha256};

use crate::config::{Config, EnvSource, PathExpansionContext};
use crate::config_budget;
use crate::config_validate::{self, SemanticMode};
use crate::host_definition_snapshot::HostDefinitionsSnapshot;

pub const NORMALIZATION_VERSION: u32 = 1;

/// An already-captured source.  `identity` is hashed and never exposed in a
/// diagnostic; callers may pass an absolute path, a logical source name, or a
/// platform-specific identity token without making it a leak surface.
#[derive(Clone, Copy)]
pub struct SourceInput<'a> {
    pub identity: &'a str,
    pub explicit: bool,
    pub content: SourceContent<'a>,
}

#[derive(Clone, Copy)]
pub enum SourceContent<'a> {
    Absent,
    Bytes(&'a [u8]),
    Failure(SourceFailure),
}

impl fmt::Debug for SourceInput<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceInput")
            .field("identity", &"<redacted>")
            .field("explicit", &self.explicit)
            .field("content", &self.content)
            .finish()
    }
}

impl fmt::Debug for SourceContent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => f.write_str("Absent"),
            Self::Bytes(bytes) => f
                .debug_tuple("Bytes")
                .field(&format_args!("<{} bytes>", bytes.len()))
                .finish(),
            Self::Failure(failure) => f.debug_tuple("Failure").field(failure).finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFailure {
    Unreadable,
    InvalidUtf8,
    TransientIo,
}

impl<'a> SourceInput<'a> {
    pub const fn absent(identity: &'a str, explicit: bool) -> Self {
        Self {
            identity,
            explicit,
            content: SourceContent::Absent,
        }
    }

    pub const fn bytes(identity: &'a str, explicit: bool, content: &'a [u8]) -> Self {
        Self {
            identity,
            explicit,
            content: SourceContent::Bytes(content),
        }
    }

    pub const fn failure(identity: &'a str, explicit: bool, failure: SourceFailure) -> Self {
        Self {
            identity,
            explicit,
            content: SourceContent::Failure(failure),
        }
    }
}

/// All trusted inputs are frozen before this function is called.  In
/// particular, `env` is wrapped and read once by the composition itself, so a
/// later ambient mutation cannot change a published candidate.
pub struct AdmissionInputs<'a> {
    pub defaults: Config,
    pub base: SourceInput<'a>,
    pub profile: Option<SourceInput<'a>>,
    pub env: &'a dyn EnvSource,
    pub overrides: &'a [String],
    pub hosts: &'a HostDefinitionsSnapshot,
    pub paths: &'a PathExpansionContext,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigAdmissionError {
    AbsentDefaultPath,
    ExplicitPathMissing,
    Unreadable,
    InvalidUtf8,
    Oversized,
    ParseInvalid,
    SchemaInvalid,
    SemanticInvalid,
    ProfileInvalid,
    EnvironmentInvalid,
    CliInvalid,
    HostInvalid,
    TransientIo,
}

impl fmt::Display for ConfigAdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AbsentDefaultPath => "implicit default config is absent",
            Self::ExplicitPathMissing => "explicit config path is missing",
            Self::Unreadable => "config source is unreadable",
            Self::InvalidUtf8 => "config source is not valid UTF-8",
            Self::Oversized => "config source or normalized candidate exceeds an admission limit",
            Self::ParseInvalid => "config source is not valid TOML",
            Self::SchemaInvalid => "config source violates the admitted schema",
            Self::SemanticInvalid => "config source violates an admitted semantic constraint",
            Self::ProfileInvalid => "selected profile cannot be admitted",
            Self::EnvironmentInvalid => "supplied environment override cannot be admitted",
            Self::CliInvalid => "supplied CLI override cannot be admitted",
            Self::HostInvalid => "captured host definitions cannot be admitted",
            Self::TransientIo => "config source failed with a transient I/O error",
        })
    }
}

impl std::error::Error for ConfigAdmissionError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

/// What an admission diagnostic is about, so consumers select by type
/// instead of matching on rendered prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    /// A deprecated/compatibility spelling was normalized.
    Compatibility,
    /// A supplied value outside its accepted range was clamped or dropped
    /// (the behaviour the runtime normalizer has always had).
    Clamped,
    /// A key this build does not know, outside the security-relevant tables.
    UnknownKey,
}

#[derive(Clone, PartialEq, Eq)]
pub struct AdmissionDiagnostic {
    pub severity: DiagnosticSeverity,
    pub kind: DiagnosticKind,
    pub message: String,
}

impl fmt::Debug for AdmissionDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdmissionDiagnostic")
            .field("severity", &self.severity)
            .field("kind", &self.kind)
            .field("message", &self.message)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SourceIdentity {
    pub identity_digest: [u8; 32],
    pub bytes: usize,
    content_digest: [u8; 32],
}

impl fmt::Debug for SourceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceIdentity")
            .field("identity_digest", &"<redacted>")
            .field("content_digest", &"<redacted>")
            .field("bytes", &self.bytes)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SourceIdentities {
    base: SourceIdentity,
    profile: Option<SourceIdentity>,
    environment_digest: [u8; 32],
    overrides_digest: [u8; 32],
    host_digest: [u8; 32],
    path_context_digest: [u8; 32],
}

impl fmt::Debug for SourceIdentities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceIdentities")
            .field("base", &self.base)
            .field("profile", &self.profile)
            .field("environment_digest", &"<redacted>")
            .field("overrides_digest", &"<redacted>")
            .field("host_digest", &"<redacted>")
            .field("path_context_digest", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ConfigRevision {
    pub generation: u64,
    pub normalization_version: u32,
    pub host_schema: i64,
    digest: [u8; 32],
    sources: SourceIdentities,
}

impl fmt::Debug for ConfigRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigRevision")
            .field("generation", &self.generation)
            .field("digest", &"<redacted>")
            .field("sources", &self.sources)
            .field("normalization_version", &self.normalization_version)
            .field("host_schema", &self.host_schema)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionHealth {
    Healthy,
    FirstRunDefault,
    /// Every trusted file/env/CLI layer was admitted, but the state store's
    /// host definitions could not be captured (a newer schema, a refused
    /// migration, an unopenable store, or an invalid stored row). The
    /// generation is usable for display, diagnostics and recovery verbs;
    /// the live store refuses to authorize it for new authority.
    HostsUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerKind {
    Defaults,
    Base,
    Profile,
    Environment,
    Cli,
    Hosts,
    Final,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LayerTraceEntry {
    pub layer: LayerKind,
    pub source: SourceIdentity,
    normalized_digest: [u8; 32],
    pub diagnostics: Vec<AdmissionDiagnostic>,
}

impl fmt::Debug for LayerTraceEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LayerTraceEntry")
            .field("layer", &self.layer)
            .field("source", &self.source)
            .field("normalized_digest", &"<redacted>")
            .field("diagnostic_count", &self.diagnostics.len())
            .finish()
    }
}

/// The provenance used by future explain/get consumers.  Entries and messages
/// are bounded and contain only redacted source identities, never raw paths or
/// values from the admitted configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct LayerTrace {
    entries: Vec<LayerTraceEntry>,
    diagnostics: Vec<AdmissionDiagnostic>,
}

impl fmt::Debug for LayerTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LayerTrace")
            .field("entries", &self.entries)
            .field("diagnostic_count", &self.diagnostics.len())
            .finish()
    }
}

impl LayerTrace {
    pub fn entries(&self) -> &[LayerTraceEntry] {
        &self.entries
    }

    pub fn diagnostics(&self) -> &[AdmissionDiagnostic] {
        &self.diagnostics
    }
}

pub struct AdmittedConfig {
    config: Config,
    trace: LayerTrace,
    revision: ConfigRevision,
    health: AdmissionHealth,
}

impl fmt::Debug for AdmittedConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdmittedConfig")
            .field("trace", &self.trace)
            .field("revision", &self.revision)
            .field("health", &self.health)
            .finish_non_exhaustive()
    }
}

impl AdmittedConfig {
    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn trace(&self) -> &LayerTrace {
        &self.trace
    }

    pub fn revision(&self) -> ConfigRevision {
        self.revision.clone()
    }

    pub fn health(&self) -> AdmissionHealth {
        self.health
    }

    /// Downgrade to [`AdmissionHealth::HostsUnavailable`]. There is no
    /// inverse: a host-less candidate can never be upgraded to healthy.
    #[must_use]
    pub fn mark_hosts_unavailable(mut self) -> Self {
        self.health = AdmissionHealth::HostsUnavailable;
        self
    }

    /// Only the live store assigns generations; an unpublished candidate
    /// carries generation 0 and so can never match a published revision.
    pub(crate) fn with_generation(mut self, generation: u64) -> Self {
        self.revision.generation = generation;
        self
    }
}

struct ParsedLayer {
    identity: SourceIdentity,
    normalized_digest: [u8; 32],
    normalized: String,
    diagnostics: Vec<AdmissionDiagnostic>,
}

struct CapturedEnv<'a> {
    source: &'a dyn EnvSource,
    values: RefCell<BTreeMap<String, Option<String>>>,
    bytes: Cell<usize>,
    /// Variables that are set. Absent names are not counted: the config
    /// layers probe a fixed list that is about as long as the entry budget.
    present: Cell<usize>,
    budget_error: Cell<bool>,
}

impl<'a> CapturedEnv<'a> {
    fn new(source: &'a dyn EnvSource) -> Self {
        Self {
            source,
            values: RefCell::new(BTreeMap::new()),
            bytes: Cell::new(0),
            present: Cell::new(0),
            budget_error: Cell::new(false),
        }
    }

    fn values(&self) -> BTreeMap<String, String> {
        self.values
            .borrow()
            .iter()
            .filter_map(|(key, value)| value.clone().map(|value| (key.clone(), value)))
            .collect()
    }

    fn budget_error(&self) -> bool {
        self.budget_error.get()
    }
}

impl EnvSource for CapturedEnv<'_> {
    fn get(&self, key: &str) -> Option<String> {
        if let Some(value) = self.values.borrow().get(key) {
            return value.clone();
        }
        let value = self.source.get(key);
        let valid = value.as_ref().is_none_or(|value| {
            let entry = key.len().checked_add(value.len());
            let Some(entry) = entry else {
                return false;
            };
            value.len() <= config_budget::MAX_ENV_VALUE_BYTES
                && self.present.get() < config_budget::MAX_ENV_ENTRIES
                && self
                    .bytes
                    .get()
                    .checked_add(entry)
                    .is_some_and(|total| total <= config_budget::MAX_ENV_BYTES)
        });
        if !valid {
            self.budget_error.set(true);
            self.values.borrow_mut().insert(key.to_string(), None);
            return None;
        }
        if let Some(value) = &value {
            self.bytes.set(self.bytes.get() + key.len() + value.len());
            self.present.set(self.present.get() + 1);
        }
        self.values
            .borrow_mut()
            .insert(key.to_string(), value.clone());
        value
    }
}

/// Every trusted non-DB layer admitted, normalized and validated, but not yet
/// composed with host definitions. Never publishable: only
/// [`AdmittedLayers::with_hosts`] produces an [`AdmittedConfig`]. A host
/// adapter uses [`AdmittedLayers::config`] to install the admitted
/// `[database]` policy before it opens the state store, so an invalid trusted
/// layer is refused before any DB access — and the layers are admitted once,
/// not re-admitted after the host capture.
pub struct AdmittedLayers {
    config: Config,
    /// The bounded serialization of `config`, reused as the final bytes when
    /// no host definition changes the candidate.
    normalized_bytes: Vec<u8>,
    entries: Vec<LayerTraceEntry>,
    diagnostics: Vec<AdmissionDiagnostic>,
    env_digest: [u8; 32],
    overrides_digest: [u8; 32],
    path_context_digest: [u8; 32],
    paths: PathExpansionContext,
    first_run_default: bool,
}

impl fmt::Debug for AdmittedLayers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdmittedLayers")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

/// [`AdmissionInputs`] without the host layer.
pub struct LayerInputs<'a> {
    pub defaults: Config,
    pub base: SourceInput<'a>,
    pub profile: Option<SourceInput<'a>>,
    pub env: &'a dyn EnvSource,
    pub overrides: &'a [String],
    pub paths: &'a PathExpansionContext,
}

/// Admit one complete candidate.  No legacy loader is called here, and all
/// failures return before an `AdmittedConfig` can be constructed.
pub fn admit(inputs: AdmissionInputs<'_>) -> Result<AdmittedConfig, ConfigAdmissionError> {
    let hosts = inputs.hosts;
    admit_layers(LayerInputs {
        defaults: inputs.defaults,
        base: inputs.base,
        profile: inputs.profile,
        env: inputs.env,
        overrides: inputs.overrides,
        paths: inputs.paths,
    })?
    .with_hosts(hosts)
}

/// Admit every trusted non-DB layer (defaults → base → selected profile →
/// frozen env → `--set`) and normalize the candidate. A selected profile
/// whose overlay file is genuinely absent (non-explicit `Absent`) is an empty
/// layer; an existing overlay that cannot be read, decoded, parsed or
/// validated is `ProfileInvalid`, while a transient read failure stays the
/// retryable `TransientIo`.
pub fn admit_layers(inputs: LayerInputs<'_>) -> Result<AdmittedLayers, ConfigAdmissionError> {
    let path_context_digest = validate_path_context(inputs.paths)?;
    validate_source_identity(&inputs.base)?;
    if let Some(profile) = inputs.profile {
        validate_source_identity(&profile)?;
    }
    crate::host_config_checked::check_config_bounds(&inputs.defaults)
        .map_err(|_| ConfigAdmissionError::Oversized)?;
    let base_bytes = source_bytes(&inputs.base, false)?;
    let base = parse_layer(&inputs.base, base_bytes, LayerKind::Base)?;
    let profile = match inputs.profile {
        Some(profile) => match source_bytes(&profile, true).map_err(map_profile_error)? {
            Some(bytes) => {
                parse_layer(&profile, Some(bytes), LayerKind::Profile).map_err(map_profile_error)?
            }
            None => None,
        },
        None => None,
    };

    let combined_bytes = base_bytes
        .map_or(0, <[u8]>::len)
        .checked_add(profile.as_ref().map_or(0, |layer| layer.identity.bytes))
        .ok_or(ConfigAdmissionError::Oversized)?;
    if combined_bytes > config_budget::MAX_COMBINED_SOURCE_BYTES {
        return Err(ConfigAdmissionError::Oversized);
    }

    let mut cfg = inputs.defaults;
    let mut entries = Vec::new();
    let mut diagnostics = Vec::new();
    let default_source = synthetic_identity("defaults", 0);
    entries.push(LayerTraceEntry {
        layer: LayerKind::Defaults,
        source: default_source.clone(),
        normalized_digest: digest(b"defaults", &[b"config-admission-v1"]),
        diagnostics: Vec::new(),
    });
    let first_run_default = base.is_none();

    if let Some(base) = base {
        diagnostics.extend(base.diagnostics.clone());
        entries.push(trace_entry(LayerKind::Base, &base));
        // `cfg` is the defaults, already bounds-checked above.
        apply_layer_overlay(&mut cfg, &base.normalized)?;
    }
    if let Some(profile) = profile {
        diagnostics.extend(profile.diagnostics.clone());
        entries.push(trace_entry(LayerKind::Profile, &profile));
        apply_layer_overlay(&mut cfg, &profile.normalized)
            .map_err(|_| ConfigAdmissionError::ProfileInvalid)?;
    }

    let captured_env = CapturedEnv::new(inputs.env);
    let (overlay, env_warnings, env_input_errors) =
        crate::config_diagnostics::capture_quiet(|| crate::config::env_overlay(&captured_env));
    let update_check_env = overlay.update_check;
    // Read now, so the values are part of the environment identity below.
    let generic_env = crate::env_contract::generic_env_pairs(&captured_env);
    if captured_env.budget_error() {
        return Err(ConfigAdmissionError::Oversized);
    }
    let env_values = captured_env.values();
    check_env_budget(&env_values)?;
    if !env_input_errors.is_empty() {
        return Err(ConfigAdmissionError::EnvironmentInvalid);
    }
    let ((), duration_warnings, duration_input_errors) =
        crate::config_diagnostics::capture_quiet(|| {
            crate::config::apply_env_overlay_checked(&mut cfg, overlay)
        });
    if !duration_input_errors.is_empty() {
        return Err(ConfigAdmissionError::EnvironmentInvalid);
    }
    validate_and_apply_overrides(&mut cfg, &generic_env).map_err(|error| match error {
        ConfigAdmissionError::CliInvalid => ConfigAdmissionError::EnvironmentInvalid,
        other => other,
    })?;
    // Each file layer was bounded (bytes, lines, depth, members, strings)
    // before it was parsed, and the environment is bounded at capture, so
    // the intermediate candidate cannot outgrow those budgets. The strict
    // final host limits are enforced once on the normalized candidate below
    // (and per `--set`, whose values are applied one at a time).
    let env_diagnostics = bounded_diagnostics(
        env_warnings
            .into_iter()
            .chain(duration_warnings)
            .map(|message| AdmissionDiagnostic {
                severity: DiagnosticSeverity::Warning,
                kind: DiagnosticKind::Compatibility,
                message: safe_message(&message),
            }),
    );
    diagnostics.extend(env_diagnostics.clone());
    let env_identity = synthetic_identity_from_pairs("environment", &env_values);
    entries.push(LayerTraceEntry {
        layer: LayerKind::Environment,
        source: env_identity.clone(),
        normalized_digest: env_identity.content_digest,
        diagnostics: env_diagnostics,
    });

    let override_identity = validate_and_apply_overrides(&mut cfg, inputs.overrides)?;
    if update_check_env == Some(false) {
        cfg.update.check = Some(false);
    }
    entries.push(LayerTraceEntry {
        layer: LayerKind::Cli,
        source: override_identity.clone(),
        normalized_digest: override_identity.content_digest,
        diagnostics: Vec::new(),
    });

    // Validate the raw composed candidate before normalization. Values the
    // runtime has always clamped or dropped (metrics/preview/clipboard/bars
    // display settings — none authority-bearing) keep that compatibility
    // behavior but are reported as warnings instead of disappearing silently.
    diagnostics.extend(
        pre_process_warnings(&cfg)
            .into_iter()
            .map(|message| AdmissionDiagnostic {
                severity: DiagnosticSeverity::Warning,
                kind: DiagnosticKind::Clamped,
                message: safe_message(&message),
            }),
    );
    // One strict pass over the raw composed candidate (schema incl. ranges
    // for env-supplied values, durations, semantics), before normalization
    // can clamp or default anything; then one bounds pass + one serialization
    // of the normalized candidate, reused for the final digest.
    // The file layers were schema-walked as raw TOML and the defaults come
    // from the typed `Config`; only environment/`--set` values can introduce
    // a schema-range violation into the typed candidate, so the full-candidate
    // walk runs only when one of them contributed.
    let supplied_runtime_values = !env_values.is_empty() || !inputs.overrides.is_empty();
    check_final_config(&cfg, supplied_runtime_values, inputs.paths)?;
    check_path_expansion_budget(&cfg, inputs.paths)?;
    cfg.post_process_pure(inputs.paths);
    // The EFFECTIVE candidate — tilde expansion, injected default
    // agents/tools/actions, clamped values, dropped metrics targets — is what
    // the runtime uses and what `config validate` judges, so it is validated
    // too (semantics and durations; the typed shape cannot change here).
    check_final_config(&cfg, false, inputs.paths)?;
    let normalized_bytes = check_normalized_candidate(&cfg)?;
    Ok(AdmittedLayers {
        config: cfg,
        normalized_bytes,
        entries,
        diagnostics,
        env_digest: env_identity.content_digest,
        overrides_digest: override_identity.content_digest,
        path_context_digest,
        paths: inputs.paths.clone(),
        first_run_default,
    })
}

/// Name what an admission refusal refused: the source (config file,
/// selected profile overlay, an environment variable, a `--set` key) and the
/// first offending key path, using the same validators `config validate`
/// reports. The detail is bounded and redacted; environment and CLI failures
/// name only the variable/key and failure class, never the supplied value.
/// Called only on the failure path, so it costs nothing on a clean start.
pub fn rejection_detail(inputs: &LayerInputs<'_>) -> Option<String> {
    let first_error = |body: &[u8]| {
        let body = std::str::from_utf8(body).ok()?;
        config_validate::validate_diagnostics_with_policy(
            body,
            config_validate::UnknownKeys::RejectSecurityRelevant,
        )
        .into_iter()
        .find(|diagnostic| diagnostic.severity == config_validate::ValidationSeverity::Error)
        .map(|diagnostic| safe_validation_diagnostic(&diagnostic.message))
    };
    for (label, source) in [
        ("config file", Some(inputs.base)),
        ("profile overlay", inputs.profile),
    ] {
        let Some(source) = source else { continue };
        match source.content {
            SourceContent::Bytes(bytes) => {
                if bytes.len() > config_budget::MAX_SOURCE_BYTES
                    || config_budget::scan(bytes).is_err()
                {
                    return Some(format!(
                        "{label}: exceeds an admission size/structure limit"
                    ));
                }
                if std::str::from_utf8(bytes).is_err() {
                    return Some(format!("{label}: is not valid UTF-8"));
                }
                if let Some(message) = first_error(bytes) {
                    return Some(safe_message(&format!("{label}: {message}")));
                }
            }
            SourceContent::Failure(_) => return Some(format!("{label}: cannot be read")),
            SourceContent::Absent if source.explicit => {
                return Some(format!("{label}: explicitly selected but missing"));
            }
            SourceContent::Absent => {}
        }
    }
    let captured_env = CapturedEnv::new(inputs.env);
    let (overlay, _, env_errors) =
        crate::config_diagnostics::capture_quiet(|| crate::config::env_overlay(&captured_env));
    let generic_env = crate::env_contract::generic_env_pairs(&captured_env);
    // `admit_layers` refuses a capture that hit its budget before it looks at
    // the parsed values; name the source without the variable's value.
    if captured_env.budget_error() || check_env_budget(&captured_env.values()).is_err() {
        return Some("environment: a THEGN_* value exceeds an admission size limit".into());
    }
    if let Some(error) = env_errors.first() {
        let (key, kind) = error.split_once(':').unwrap_or((error.as_str(), "value"));
        return Some(safe_message(&format!(
            "environment: {key} has an invalid {kind} value"
        )));
    }
    // Check `--set` against the candidate `admit_layers` checks it against
    // (defaults → base → profile → environment), so a map entry declared by a
    // file layer (`[env.<name>]`, `[host.<name>]`, …) resolves. Every file
    // layer passed validation above; if one still cannot be composed, fall
    // back to the defaults.
    let mut cli_candidate = composed_file_layers(inputs).unwrap_or_else(|| inputs.defaults.clone());
    let ((), _, duration_errors) = crate::config_diagnostics::capture_quiet(|| {
        crate::config::apply_env_overlay_checked(&mut cli_candidate, overlay)
    });
    if let Some(error) = duration_errors.first() {
        let (key, kind) = error.split_once(':').unwrap_or((error.as_str(), "value"));
        return Some(safe_message(&format!(
            "environment: {key} has an invalid {kind} value"
        )));
    }
    for pair in &generic_env {
        if validate_and_apply_overrides(&mut cli_candidate, std::slice::from_ref(pair)).is_err() {
            let key = pair.split_once('=').map_or(pair.as_str(), |(key, _)| key);
            return Some(safe_message(&format!(
                "environment: {} has an invalid value",
                crate::env_contract::generic_env_name(key)
            )));
        }
    }
    for override_value in inputs.overrides {
        let Some((key, value)) = override_value.split_once('=') else {
            return Some("--set: an override is not key=value".into());
        };
        if key.is_empty() {
            return Some("--set: an override has an empty key".into());
        }
        let key_name = crate::config_compat::canonical_key(key);
        if key_name.len() > config_budget::MAX_CONTEXT_BYTES {
            return Some(safe_message(&format!(
                "--set {key_name}: invalid value or key"
            )));
        }
        let applied = with_parked_non_finite_display_values(&mut cli_candidate, key, |cfg| {
            validate_cli_override_shape(cfg, key, value)?;
            let (result, _, _) = crate::config_diagnostics::capture_quiet(|| {
                Config::apply_override_str(cfg, key, value)
            });
            result.map_err(|_| ConfigAdmissionError::CliInvalid)
        });
        if applied.is_err() {
            return Some(safe_message(&format!(
                "--set {key_name}: invalid value or key"
            )));
        }
    }
    if let Some(error) = config_validate::typed_semantic_errors_with_paths(
        &cli_candidate,
        config_validate::SemanticMode::StopOnError,
        inputs.paths,
    )
    .first()
    {
        let error_key = config_validate::split_diagnostic_path(error).map(|(key, _)| key.trim());
        if let Some(key_name) = error_key.and_then(|error_key| {
            inputs.overrides.iter().rev().find_map(|override_value| {
                let (key, _) = override_value.split_once('=')?;
                let candidate_key = crate::config_compat::canonical_key(key);
                config_validate::same_diagnostic_path(error_key, &candidate_key)
                    .then_some(candidate_key)
            })
        }) {
            return Some(safe_message(&format!(
                "--set {key_name}: invalid value or key"
            )));
        }
        return Some(safe_message(&format!(
            "configuration: invalid semantic value for {}",
            error_key.unwrap_or("candidate")
        )));
    }
    None
}

/// Defaults with the base and selected profile overlays applied, exactly as
/// `admit_layers` composes them; `None` when a layer cannot be admitted.
fn composed_file_layers(inputs: &LayerInputs<'_>) -> Option<Config> {
    let mut cfg = inputs.defaults.clone();
    for (source, kind) in [
        (Some(inputs.base), LayerKind::Base),
        (inputs.profile, LayerKind::Profile),
    ] {
        let Some(source) = source else { continue };
        let bytes = source_bytes(&source, kind == LayerKind::Profile).ok()?;
        if let Some(layer) = parse_layer(&source, bytes, kind).ok()? {
            apply_layer_overlay(&mut cfg, &layer.normalized).ok()?;
        }
    }
    Some(cfg)
}

fn safe_validation_diagnostic(message: &str) -> String {
    if let Some((prefix, _)) = message.split_once(": ")
        && (prefix.starts_with("TOML syntax error") || prefix.starts_with("TOML source refused"))
    {
        return prefix.to_string();
    }
    let message = message
        .split_once("; ")
        .filter(|(prefix, _)| prefix.starts_with("config would be rejected on load"))
        .map_or(message, |(_, detail)| detail);
    let key =
        config_validate::split_diagnostic_path(message).map_or("configuration", |(key, _)| key);
    let key = key
        .chars()
        .flat_map(char::escape_default)
        .collect::<String>();
    let location = message
        .rsplit_once(" (line ")
        .filter(|(_, suffix)| suffix.ends_with(')'))
        .map_or(String::new(), |(_, suffix)| format!(" (line {suffix}"));
    format!("{key}: invalid value{location}")
}

impl AdmittedLayers {
    /// The admitted pre-host candidate: for installing its `[database]`
    /// policy before the state store is opened. Never authority.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Capture the normalized workspace path identities on the host's
    /// startup or reload worker, after pure admission and before publication.
    /// This may touch slow filesystems and must not run on the UI event loop.
    pub fn capture_workspace_repo_identities(&mut self) {
        crate::workspace_overlay::capture_repo_identities(&mut self.config.workspace);
    }

    /// Compose one strict host snapshot and finish admission.
    pub fn with_hosts(
        self,
        hosts: &HostDefinitionsSnapshot,
    ) -> Result<AdmittedConfig, ConfigAdmissionError> {
        let AdmittedLayers {
            config,
            normalized_bytes,
            mut entries,
            diagnostics,
            env_digest,
            overrides_digest,
            path_context_digest,
            paths,
            first_run_default,
        } = self;
        // Host composition revalidates schema + semantics after its bounded
        // merge; the layer candidate was already fully validated.
        let (cfg, final_bytes) = if hosts.definitions().is_empty() {
            (config, normalized_bytes)
        } else {
            let composed =
                crate::host_config_checked::compose_host_definitions_checked_with_paths(
                    &config, hosts, &paths,
                )
                .map_err(|_| ConfigAdmissionError::HostInvalid)?;
            let cfg = composed.config().clone();
            // compose_host_definitions_checked already schema-walked and
            // semantically validated the merged candidate.
            check_final_config(&cfg, false, &paths)
                .map_err(|_| ConfigAdmissionError::HostInvalid)?;
            let bytes = bounded_serialized_config(&cfg)?;
            (cfg, bytes)
        };

        let host_identity = host_identity(hosts)?;
        entries.push(LayerTraceEntry {
            layer: LayerKind::Hosts,
            source: host_identity.clone(),
            normalized_digest: host_identity.content_digest,
            diagnostics: Vec::new(),
        });
        let final_digest = digest(b"thegn/config-admission/final/v1", &[&final_bytes]);
        let final_identity = SourceIdentity {
            identity_digest: digest(
                b"thegn/config-admission/final-identity/v1",
                &[&final_digest],
            ),
            content_digest: final_digest,
            bytes: final_bytes.len(),
        };
        entries.push(LayerTraceEntry {
            layer: LayerKind::Final,
            source: final_identity,
            normalized_digest: final_digest,
            diagnostics: Vec::new(),
        });

        let base_identity = entries
            .iter()
            .find(|entry| entry.layer == LayerKind::Base)
            .map(|entry| entry.source.clone())
            .unwrap_or_else(|| synthetic_identity("base-absent", 0));
        let profile_identity = entries
            .iter()
            .find(|entry| entry.layer == LayerKind::Profile)
            .map(|entry| entry.source.clone());
        let sources = SourceIdentities {
            base: base_identity,
            profile: profile_identity,
            environment_digest: env_digest,
            overrides_digest,
            host_digest: host_identity.content_digest,
            path_context_digest,
        };
        let profile_identity_digest = sources
            .profile
            .as_ref()
            .map_or([0; 32], |profile| profile.identity_digest);
        let profile_content_digest = sources
            .profile
            .as_ref()
            .map_or([0; 32], |profile| profile.content_digest);
        let revision_digest = digest(
            b"thegn/config-admission/revision/v1",
            &[
                &final_digest,
                &sources.base.identity_digest,
                &sources.base.content_digest,
                &profile_identity_digest,
                &profile_content_digest,
                &sources.environment_digest,
                &sources.overrides_digest,
                &sources.host_digest,
                &path_context_digest,
            ],
        );
        let trace = LayerTrace {
            entries,
            diagnostics: bounded_diagnostics(diagnostics.into_iter()),
        };
        Ok(AdmittedConfig {
            config: cfg,
            trace,
            revision: ConfigRevision {
                generation: 0,
                digest: revision_digest,
                sources,
                normalization_version: NORMALIZATION_VERSION,
                host_schema: hosts.observed_schema(),
            },
            health: if first_run_default {
                AdmissionHealth::FirstRunDefault
            } else {
                AdmissionHealth::Healthy
            },
        })
    }
}

fn source_bytes<'a>(
    input: &SourceInput<'a>,
    profile: bool,
) -> Result<Option<&'a [u8]>, ConfigAdmissionError> {
    match input.content {
        SourceContent::Absent if input.explicit => Err(if profile {
            ConfigAdmissionError::ProfileInvalid
        } else {
            ConfigAdmissionError::ExplicitPathMissing
        }),
        SourceContent::Absent => Ok(None),
        SourceContent::Failure(SourceFailure::Unreadable) => Err(if profile {
            ConfigAdmissionError::ProfileInvalid
        } else {
            ConfigAdmissionError::Unreadable
        }),
        SourceContent::Failure(SourceFailure::InvalidUtf8) => Err(if profile {
            ConfigAdmissionError::ProfileInvalid
        } else {
            ConfigAdmissionError::InvalidUtf8
        }),
        SourceContent::Failure(SourceFailure::TransientIo) => {
            Err(ConfigAdmissionError::TransientIo)
        }
        SourceContent::Bytes(bytes) => {
            if bytes.len() > config_budget::MAX_SOURCE_BYTES {
                return Err(ConfigAdmissionError::Oversized);
            }
            std::str::from_utf8(bytes).map_err(|_| {
                if profile {
                    ConfigAdmissionError::ProfileInvalid
                } else {
                    ConfigAdmissionError::InvalidUtf8
                }
            })?;
            config_budget::scan(bytes).map_err(|_| ConfigAdmissionError::Oversized)?;
            Ok(Some(bytes))
        }
    }
}

fn validate_source_identity(input: &SourceInput<'_>) -> Result<(), ConfigAdmissionError> {
    if input.identity.len() > config_budget::MAX_CONTEXT_BYTES {
        Err(ConfigAdmissionError::Oversized)
    } else {
        Ok(())
    }
}

fn validate_path_context(paths: &PathExpansionContext) -> Result<[u8; 32], ConfigAdmissionError> {
    // Config path fields are UTF-8 strings. Refuse an unrepresentable captured
    // HOME instead of collapsing distinct OS paths to the same lossy identity.
    let home = paths
        .home()
        .to_str()
        .ok_or(ConfigAdmissionError::InvalidUtf8)?;
    if home.len() > config_budget::MAX_CONTEXT_BYTES {
        return Err(ConfigAdmissionError::Oversized);
    }
    Ok(digest(
        b"thegn/config-admission/path-context/v1",
        &[home.as_bytes()],
    ))
}

fn check_config_bounds(cfg: &Config) -> Result<(), ConfigAdmissionError> {
    crate::host_config_checked::check_config_bounds(cfg)
        .map_err(|_| ConfigAdmissionError::Oversized)
}

fn parse_layer(
    input: &SourceInput<'_>,
    bytes: Option<&[u8]>,
    layer: LayerKind,
) -> Result<Option<ParsedLayer>, ConfigAdmissionError> {
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let body = std::str::from_utf8(bytes).map_err(|_| ConfigAdmissionError::InvalidUtf8)?;
    let normalized = crate::config_compat::normalize_admission(body).map_err(|error| {
        layer_error(
            layer,
            if matches!(error, crate::config_compat::NormalizeError::Budget(_)) {
                ConfigAdmissionError::Oversized
            } else {
                ConfigAdmissionError::ParseInvalid
            },
        )
    })?;
    if normalized.body.len() > config_budget::MAX_NORMALIZED_BYTES {
        return Err(ConfigAdmissionError::Oversized);
    }
    let raw: toml::Value = toml::from_str(&normalized.body)
        .map_err(|_| layer_error(layer, ConfigAdmissionError::ParseInvalid))?;
    config_budget::check_toml_value(&raw)
        .map_err(|_| layer_error(layer, ConfigAdmissionError::Oversized))?;
    let mut json = serde_json::to_value(&raw)
        .map_err(|_| layer_error(layer, ConfigAdmissionError::ParseInvalid))?;
    if json
        .get("workflows")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|workflows| workflows.contains_key("pipeline"))
    {
        return Err(layer_error(layer, ConfigAdmissionError::SchemaInvalid));
    }
    normalize_metrics_aliases(&mut json);
    replace_non_finite_display_values(&mut json, &raw);
    // One shared config.toml is read by builds of different ages: an unknown
    // key in a security-relevant table refuses (an ignored policy key can
    // mean policy silently not applied), everywhere else it is an ignorable
    // warning so a newer build's key cannot brick an older build.
    let (schema_errors, unknown_keys) =
        config_validate::validate_config_layer_schema_value_for_admission(&json);
    if !schema_errors.is_empty() {
        return Err(layer_error(layer, ConfigAdmissionError::SchemaInvalid));
    }
    // Deserialize only after the raw schema walk has rejected unknown
    // security keys, invalid enums, and wrong shapes; serde's compatibility
    // fallback is never allowed to become an admitted value.
    let _: Config = toml::from_str(&normalized.body)
        .map_err(|_| layer_error(layer, ConfigAdmissionError::SchemaInvalid))?;
    if config_validate::has_invalid_deny_ref_patterns(&normalized.body) {
        return Err(layer_error(layer, ConfigAdmissionError::SchemaInvalid));
    }
    let diagnostics = bounded_diagnostics(
        normalized
            .diagnostics
            .into_iter()
            .map(|message| AdmissionDiagnostic {
                severity: DiagnosticSeverity::Warning,
                kind: DiagnosticKind::Compatibility,
                message: safe_message(&message),
            })
            .chain(unknown_keys.into_iter().map(|message| AdmissionDiagnostic {
                severity: DiagnosticSeverity::Warning,
                kind: DiagnosticKind::UnknownKey,
                message: safe_message(&message),
            })),
    );
    let identity = SourceIdentity {
        identity_digest: digest(
            b"thegn/config-admission/source-identity/v1",
            &[input.identity.as_bytes()],
        ),
        content_digest: digest(b"thegn/config-admission/source-bytes/v1", &[bytes]),
        bytes: bytes.len(),
    };
    Ok(Some(ParsedLayer {
        identity,
        normalized_digest: digest(
            b"thegn/config-admission/normalized/v1",
            &[normalized.body.as_bytes()],
        ),
        normalized: normalized.body,
        diagnostics,
    }))
}

fn apply_layer_overlay(cfg: &mut Config, normalized: &str) -> Result<(), ConfigAdmissionError> {
    let raw: toml::Value =
        toml::from_str(normalized).map_err(|_| ConfigAdmissionError::ParseInvalid)?;
    let mut value = serde_json::to_value(&raw).map_err(|_| ConfigAdmissionError::ParseInvalid)?;
    normalize_metrics_aliases(&mut value);
    replace_non_finite_display_values(&mut value, &raw);
    // `apply_json_overlay` round-trips the current config through JSON, which
    // has no NaN/Infinity: park an earlier layer's non-finite display values,
    // then put back the ones this layer does not set.
    let inherited = take_inherited_non_finite_display_values(cfg, &raw);
    let applied = crate::config::apply_json_overlay(cfg, value);
    restore_non_finite_display_values(cfg, &inherited);
    applied.map_err(|_| ConfigAdmissionError::SchemaInvalid)?;
    restore_non_finite_display_values(cfg, &raw);
    Ok(())
}

fn carry_non_finite(
    carry: &mut toml::map::Map<String, toml::Value>,
    raw: &toml::Value,
    section: &str,
    field: &str,
    value: f64,
) -> bool {
    if value.is_finite() {
        return false;
    }
    if raw
        .get(section)
        .and_then(|table| table.get(field))
        .is_none()
        && let toml::Value::Table(table) = carry
            .entry(section.to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
    {
        table.insert(field.to_string(), toml::Value::Float(value));
    }
    true
}

/// Zero the non-finite display values already admitted from earlier layers
/// and return the ones `raw` does not override, in `raw`'s TOML shape.
fn take_inherited_non_finite_display_values(cfg: &mut Config, raw: &toml::Value) -> toml::Value {
    let mut carry = toml::map::Map::new();
    if carry_non_finite(
        &mut carry,
        raw,
        "media",
        "volume_step",
        cfg.media.volume_step,
    ) {
        cfg.media.volume_step = 0.0;
    }
    if carry_non_finite(
        &mut carry,
        raw,
        "usage",
        "warn_percent",
        f64::from(cfg.usage.warn_percent),
    ) {
        cfg.usage.warn_percent = 0.0;
    }
    if carry_non_finite(
        &mut carry,
        raw,
        "usage",
        "crit_percent",
        f64::from(cfg.usage.crit_percent),
    ) {
        cfg.usage.crit_percent = 0.0;
    }
    if carry_non_finite(
        &mut carry,
        raw,
        "activity",
        "cpu_percent",
        cfg.activity.cpu_percent,
    ) {
        cfg.activity.cpu_percent = 0.0;
    }
    if carry_non_finite(
        &mut carry,
        raw,
        "activity",
        "runaway_core_fraction",
        cfg.activity.runaway_core_fraction,
    ) {
        cfg.activity.runaway_core_fraction = 0.0;
    }
    if cfg.stats.refresh_rates.iter().any(|rate| !rate.is_finite()) {
        if raw
            .get("stats")
            .and_then(|table| table.get("refresh_rates"))
            .is_none()
        {
            let rates = cfg
                .stats
                .refresh_rates
                .iter()
                .map(|rate| toml::Value::Float(*rate))
                .collect();
            let mut stats = toml::map::Map::new();
            stats.insert("refresh_rates".to_string(), toml::Value::Array(rates));
            carry.insert("stats".to_string(), toml::Value::Table(stats));
        }
        for rate in cfg
            .stats
            .refresh_rates
            .iter_mut()
            .filter(|rate| !rate.is_finite())
        {
            *rate = 0.0;
        }
    }
    toml::Value::Table(carry)
}

fn normalize_metrics_aliases(value: &mut serde_json::Value) {
    let Some(metrics) = value
        .get_mut("metrics")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    for (alias, canonical) in [
        ("interval-secs", "interval_secs"),
        ("timeout-ms", "timeout_ms"),
        ("max-body-bytes", "max_body_bytes"),
    ] {
        if let Some(value) = metrics.remove(alias) {
            metrics.entry(canonical).or_insert(value);
        }
    }
}

pub(crate) fn replace_non_finite_display_values(value: &mut serde_json::Value, raw: &toml::Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let Some(raw_object) = raw.as_table() else {
        return;
    };
    for (section, fields) in [
        ("media", &["volume_step"][..]),
        ("usage", &["warn_percent", "crit_percent"][..]),
        ("activity", &["cpu_percent", "runaway_core_fraction"][..]),
    ] {
        for field in fields {
            if raw_object
                .get(section)
                .and_then(toml::Value::as_table)
                .and_then(|table| table.get(*field))
                .and_then(toml::Value::as_float)
                .is_some_and(|number| !number.is_finite())
                && let Some(json) = object
                    .get_mut(section)
                    .and_then(serde_json::Value::as_object_mut)
                    .and_then(|table| table.get_mut(*field))
            {
                *json = serde_json::json!(0.0);
            }
        }
    }
    if let (Some(raw_rates), Some(json_rates)) = (
        raw_object
            .get("stats")
            .and_then(toml::Value::as_table)
            .and_then(|table| table.get("refresh_rates"))
            .and_then(toml::Value::as_array),
        object
            .get_mut("stats")
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|table| table.get_mut("refresh_rates"))
            .and_then(serde_json::Value::as_array_mut),
    ) {
        for (raw, json) in raw_rates.iter().zip(json_rates) {
            if raw.as_float().is_some_and(|number| !number.is_finite()) {
                *json = serde_json::json!(0.0);
            }
        }
    }
}

fn restore_non_finite_display_values(cfg: &mut Config, raw: &toml::Value) {
    let Some(root) = raw.as_table() else { return };
    if let Some(value) = root
        .get("media")
        .and_then(toml::Value::as_table)
        .and_then(|table| table.get("volume_step"))
        .and_then(toml::Value::as_float)
        .filter(|number| !number.is_finite())
    {
        cfg.media.volume_step = value;
    }
    if let Some(usage) = root.get("usage").and_then(toml::Value::as_table) {
        if let Some(value) = usage
            .get("warn_percent")
            .and_then(toml::Value::as_float)
            .filter(|number| !number.is_finite())
        {
            cfg.usage.warn_percent = value as f32;
        }
        if let Some(value) = usage
            .get("crit_percent")
            .and_then(toml::Value::as_float)
            .filter(|number| !number.is_finite())
        {
            cfg.usage.crit_percent = value as f32;
        }
    }
    if let Some(activity) = root.get("activity").and_then(toml::Value::as_table) {
        if let Some(value) = activity
            .get("cpu_percent")
            .and_then(toml::Value::as_float)
            .filter(|number| !number.is_finite())
        {
            cfg.activity.cpu_percent = value;
        }
        if let Some(value) = activity
            .get("runaway_core_fraction")
            .and_then(toml::Value::as_float)
            .filter(|number| !number.is_finite())
        {
            cfg.activity.runaway_core_fraction = value;
        }
    }
    if let Some(values) = root
        .get("stats")
        .and_then(toml::Value::as_table)
        .and_then(|table| table.get("refresh_rates"))
        .and_then(toml::Value::as_array)
    {
        for (index, value) in values.iter().enumerate() {
            if let Some(number) = value.as_float().filter(|number| !number.is_finite())
                && let Some(value) = cfg.stats.refresh_rates.get_mut(index)
            {
                *value = number;
            }
        }
    }
}

fn layer_error(layer: LayerKind, error: ConfigAdmissionError) -> ConfigAdmissionError {
    if layer == LayerKind::Profile {
        ConfigAdmissionError::ProfileInvalid
    } else {
        error
    }
}

fn map_profile_error(error: ConfigAdmissionError) -> ConfigAdmissionError {
    match error {
        ConfigAdmissionError::ExplicitPathMissing
        | ConfigAdmissionError::Unreadable
        | ConfigAdmissionError::InvalidUtf8
        | ConfigAdmissionError::Oversized
        | ConfigAdmissionError::ParseInvalid
        | ConfigAdmissionError::SchemaInvalid
        | ConfigAdmissionError::SemanticInvalid => ConfigAdmissionError::ProfileInvalid,
        // `TransientIo` passes through: a read race on the overlay stays
        // retryable, as it is for the base file.
        other => other,
    }
}

fn check_env_budget(values: &BTreeMap<String, String>) -> Result<(), ConfigAdmissionError> {
    let mut aggregate = 0usize;
    for (key, value) in values {
        let entry = key
            .len()
            .checked_add(value.len())
            .ok_or(ConfigAdmissionError::Oversized)?;
        if value.len() > config_budget::MAX_ENV_VALUE_BYTES {
            return Err(ConfigAdmissionError::Oversized);
        }
        aggregate = aggregate
            .checked_add(entry)
            .ok_or(ConfigAdmissionError::Oversized)?;
    }
    config_budget::check_entries(
        values.len(),
        aggregate,
        values.values().map(String::len),
        config_budget::MAX_ENV_ENTRIES,
        config_budget::MAX_ENV_VALUE_BYTES,
        config_budget::MAX_ENV_BYTES,
    )
    .map_err(|_| ConfigAdmissionError::Oversized)
}

fn validate_and_apply_overrides(
    cfg: &mut Config,
    overrides: &[String],
) -> Result<SourceIdentity, ConfigAdmissionError> {
    if overrides.len() > config_budget::MAX_CLI_ENTRIES {
        return Err(ConfigAdmissionError::Oversized);
    }
    let mut total = 0usize;
    for override_value in overrides {
        if override_value.len() > config_budget::MAX_CLI_ENTRY_BYTES {
            return Err(ConfigAdmissionError::Oversized);
        }
        total = total
            .checked_add(override_value.len())
            .ok_or(ConfigAdmissionError::Oversized)?;
        let Some((key, value)) = override_value.split_once('=') else {
            return Err(ConfigAdmissionError::CliInvalid);
        };
        let canonical_key = crate::config_compat::canonical_key(key);
        if canonical_key == "workflows.pipeline" || canonical_key.starts_with("workflows.pipeline.")
        {
            return Err(ConfigAdmissionError::CliInvalid);
        }
        if key.is_empty() {
            return Err(ConfigAdmissionError::CliInvalid);
        }
        if key.len() > config_budget::MAX_CONTEXT_BYTES
            || key.split('.').count() > config_budget::MAX_DEPTH
        {
            return Err(ConfigAdmissionError::Oversized);
        }
        let trimmed = value.trim();
        let bracketed = (trimmed.starts_with('[') && trimmed.ends_with(']'))
            || (trimmed.starts_with('{') && trimmed.ends_with('}'));
        if bracketed {
            let mut source = String::with_capacity(trimmed.len() + 4);
            source.push_str("v = ");
            source.push_str(trimmed);
            config_budget::scan(source.as_bytes()).map_err(|_| ConfigAdmissionError::Oversized)?;
            let parsed: toml::Value =
                toml::from_str(&source).map_err(|_| ConfigAdmissionError::CliInvalid)?;
            config_budget::check_toml_value(&parsed)
                .map_err(|_| ConfigAdmissionError::Oversized)?;
        }
    }
    if total > config_budget::MAX_CLI_BYTES {
        return Err(ConfigAdmissionError::Oversized);
    }

    // Every structural/aggregate budget is now proven before the first
    // serde-json conversion or mutation of the candidate.
    for override_value in overrides {
        let (key, value) = override_value
            .split_once('=')
            .ok_or(ConfigAdmissionError::CliInvalid)?;
        with_parked_non_finite_display_values(cfg, key, |cfg| {
            validate_cli_override_shape(cfg, key, value)?;
            check_config_bounds(cfg)?;
            let (result, _warnings, _) = crate::config_diagnostics::capture_quiet(|| {
                Config::apply_override_str(cfg, key, value)
            });
            result.map_err(|_| ConfigAdmissionError::CliInvalid)
        })?;
        if key == "workflows" && cfg.workflows.contains_key("pipeline") {
            return Err(ConfigAdmissionError::CliInvalid);
        }
        check_config_bounds(cfg)?;
    }
    Ok(synthetic_identity_from_strings("cli", overrides))
}

/// Run one `--set` step with the candidate's non-finite display values
/// parked. Both the shape check and the assignment round-trip the candidate
/// through JSON, which has no NaN/Infinity, so a value a file layer kept
/// (`activity.cpu_percent = nan` loads with a warning) would otherwise refuse
/// every override. The parked values are put back afterwards, except the ones
/// `key` itself assigns.
fn with_parked_non_finite_display_values<T>(
    cfg: &mut Config,
    key: &str,
    step: impl FnOnce(&mut Config) -> T,
) -> T {
    let assigned = cli_assigned_display_values(key);
    let parked = take_inherited_non_finite_display_values(cfg, &assigned);
    let outcome = step(cfg);
    restore_non_finite_display_values(cfg, &parked);
    outcome
}

/// The display values a `--set` key assigns, in the TOML shape the parking
/// helpers read: the named field for `section.field`, and every field for a
/// whole-section assignment (which replaces the section).
fn cli_assigned_display_values(key: &str) -> toml::Value {
    let key = crate::config_compat::canonical_key(key);
    let mut parts = key.split('.');
    let section = parts.next().unwrap_or_default();
    let field = parts.next();
    let mut root = toml::map::Map::new();
    for (name, fields) in [
        ("media", &["volume_step"][..]),
        ("usage", &["warn_percent", "crit_percent"][..]),
        ("activity", &["cpu_percent", "runaway_core_fraction"][..]),
        ("stats", &["refresh_rates"][..]),
    ] {
        if name != section {
            continue;
        }
        let mut table = toml::map::Map::new();
        for candidate in fields {
            if field.is_none_or(|field| field == *candidate) {
                table.insert((*candidate).to_string(), toml::Value::Boolean(true));
            }
        }
        root.insert(name.to_string(), toml::Value::Table(table));
    }
    toml::Value::Table(root)
}

/// Validate a raw CLI assignment against the same generated schema used for
/// file admission before serde gets a chance to warn-and-default an enum or
/// discard an unknown leaf.  The legacy coercion function is shared so quoted
/// strings, arrays, inline tables, booleans, numbers, and custom map keys keep
/// their established meanings.
fn validate_cli_override_shape(
    cfg: &Config,
    key: &str,
    raw_value: &str,
) -> Result<(), ConfigAdmissionError> {
    let key = crate::config_compat::canonical_key(key);
    let mut tree = bounded_json_value(cfg)?;
    let parts: Vec<&str> = key.split('.').collect();
    let value = if key == "apps.tab_order" && !raw_value.trim().starts_with('[') {
        serde_json::Value::Array(
            raw_value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| serde_json::Value::String(value.to_string()))
                .collect(),
        )
    } else {
        Config::coerce_override_value_for(&tree, &key, raw_value)
    };
    let mut current = &mut tree;
    for (index, part) in parts.iter().enumerate() {
        if index == parts.len() - 1 {
            if !current.is_object() {
                return Err(ConfigAdmissionError::CliInvalid);
            }
            current[*part] = value.clone();
        } else {
            current = current
                .get_mut(*part)
                .ok_or(ConfigAdmissionError::CliInvalid)?;
            if !current.is_object() {
                return Err(ConfigAdmissionError::CliInvalid);
            }
        }
    }
    // `--set` is a supplied value on the authority path, but it is checked
    // against the same layer policy: an unknown non-security key is ignored
    // by this build rather than refused.
    if config_validate::validate_config_layer_schema_value_for_admission(&tree)
        .0
        .is_empty()
    {
        Ok(())
    } else {
        Err(ConfigAdmissionError::CliInvalid)
    }
}

fn check_normalized_candidate(cfg: &Config) -> Result<Vec<u8>, ConfigAdmissionError> {
    check_config_bounds(cfg)?;
    let bytes = bounded_serialized_config(cfg)?;
    if bytes.len() > config_budget::MAX_NORMALIZED_BYTES {
        return Err(ConfigAdmissionError::Oversized);
    }
    Ok(bytes)
}

/// Prove the path replacements fit the normalized serialization budget before
/// `post_process_pure` allocates those replacement strings. The serialized
/// input is already bounded; account for its exact JSON string lengths and a
/// conservative separator for each `~/...` path joined to the captured home.
fn check_path_expansion_budget(
    cfg: &Config,
    paths: &PathExpansionContext,
) -> Result<(), ConfigAdmissionError> {
    if projected_path_expansion_size(cfg, paths)? > config_budget::MAX_NORMALIZED_BYTES {
        return Err(ConfigAdmissionError::Oversized);
    }
    Ok(())
}

fn projected_path_expansion_size(
    cfg: &Config,
    paths: &PathExpansionContext,
) -> Result<usize, ConfigAdmissionError> {
    let home = paths
        .home()
        .to_str()
        .ok_or(ConfigAdmissionError::InvalidUtf8)?;
    let serialized_bytes = bounded_serialized_config(cfg)?.len();
    let mut old_path_bytes = 0usize;
    let mut new_path_bytes = 0usize;

    let mut account = |path: &str, replaces_existing: bool| -> Result<(), ConfigAdmissionError> {
        let Some(expanded) = expanded_path_json_len(path, home)? else {
            return Ok(());
        };
        if replaces_existing {
            old_path_bytes = old_path_bytes
                .checked_add(json_string_content_len(path)?)
                .ok_or(ConfigAdmissionError::Oversized)?;
        }
        new_path_bytes = new_path_bytes
            .checked_add(expanded)
            .ok_or(ConfigAdmissionError::Oversized)?;
        Ok(())
    };

    for pin in &cfg.pins {
        if let Some(cwd) = &pin.cwd {
            account(cwd, true)?;
        }
    }
    account(&cfg.worktrees_dir, true)?;
    account(&cfg.workspaces_dir, true)?;
    // An unset `repo_roots` stays empty (no implicit root is added).
    for root in &cfg.repo_roots {
        account(root, true)?;
    }

    projected_serialized_size(serialized_bytes, old_path_bytes, new_path_bytes)
}

fn projected_serialized_size(
    serialized_bytes: usize,
    old_path_bytes: usize,
    new_path_bytes: usize,
) -> Result<usize, ConfigAdmissionError> {
    serialized_bytes
        .checked_sub(old_path_bytes)
        .and_then(|bytes| bytes.checked_add(new_path_bytes))
        .ok_or(ConfigAdmissionError::Oversized)
}

/// Return encoded JSON content bytes for the replacement, if `path` expands.
/// For `~/...`, the separator is counted even when the home already ends in a
/// separator, making this a safe upper bound without constructing a PathBuf.
fn expanded_path_json_len(path: &str, home: &str) -> Result<Option<usize>, ConfigAdmissionError> {
    let Some(rest) = path.strip_prefix('~') else {
        return Ok(None);
    };
    if rest.is_empty() {
        return Ok(Some(json_string_content_len(home)?));
    }
    let Some(rest) = rest.strip_prefix('/') else {
        return Ok(None);
    };
    let home_bytes = json_string_content_len(home)?;
    let rest_bytes = json_string_content_len(rest)?;
    let separator_bytes = if std::path::MAIN_SEPARATOR == '\\' {
        2
    } else {
        1
    };
    home_bytes
        .checked_add(separator_bytes)
        .and_then(|bytes| bytes.checked_add(rest_bytes))
        .map(Some)
        .ok_or(ConfigAdmissionError::Oversized)
}

fn json_string_content_len(value: &str) -> Result<usize, ConfigAdmissionError> {
    value.chars().try_fold(0usize, |bytes, ch| {
        let encoded = match ch {
            '"' | '\\' | '\u{0008}' | '\u{000c}' | '\n' | '\r' | '\t' => 2,
            '\u{0000}'..='\u{001f}' => 6,
            _ => ch.len_utf8(),
        };
        bytes
            .checked_add(encoded)
            .ok_or(ConfigAdmissionError::Oversized)
    })
}

fn check_final_config(
    cfg: &Config,
    schema_walk: bool,
    paths: &PathExpansionContext,
) -> Result<(), ConfigAdmissionError> {
    if schema_walk {
        // `bounded_json_value` bounds the serialization itself; the strict
        // host structure limits are enforced by `check_normalized_candidate`.
        let value = bounded_json_value(cfg)?;
        if !config_validate::validate_config_layer_schema_value_for_admission(&value)
            .0
            .is_empty()
        {
            return Err(ConfigAdmissionError::SchemaInvalid);
        }
    }
    if !crate::config_duration::errors_for_config(cfg).is_empty() {
        return Err(ConfigAdmissionError::SchemaInvalid);
    }
    if !config_validate::typed_semantic_errors_with_paths(
        cfg,
        SemanticMode::StopOnError,
        paths,
    )
    .is_empty()
    {
        return Err(ConfigAdmissionError::SemanticInvalid);
    }
    Ok(())
}

/// Values the runtime normalizer has always clamped, dropped, or replaced
/// with a default. They are display/telemetry settings, not authority, so
/// admission keeps that compatibility behavior — but names each one as a
/// warning (key path only, never the value — except the float display ranges
/// of `config_validate::FLOAT_KEY_RANGES`, whose numbers are named) instead of
/// hiding it.
fn pre_process_warnings(cfg: &Config) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut warn = |key: &str, action: &str| {
        warnings.push(format!("{key}: value is out of range and {action}"));
    };
    if cfg.metrics.interval_secs < 1.0 {
        warn("metrics.interval_secs", "is clamped to 1");
    }
    if cfg.metrics.timeout_ms < 100 || cfg.metrics.timeout_ms > 30_000 {
        warn("metrics.timeout_ms", "is clamped to 100..=30000");
    }
    if cfg.metrics.max_body_bytes == 0 {
        warn("metrics.max_body_bytes", "is raised to 1");
    }
    for target in &cfg.metrics.targets {
        if (target.kind == crate::config::MetricsTargetKind::Command
            && target.command_argv().is_none())
            || (target.kind == crate::config::MetricsTargetKind::Prometheus
                && target.url.trim().is_empty())
        {
            warn("metrics.targets", "an unusable target is dropped");
        }
    }
    if cfg.preview.fetch_timeout_ms < crate::config_preview::MIN_FETCH_TIMEOUT_MS
        || cfg.preview.fetch_timeout_ms > crate::config_preview::MAX_FETCH_TIMEOUT_MS
    {
        warn("preview.fetch_timeout_ms", "is clamped");
    }
    if cfg.preview.max_body_bytes == 0
        || cfg.preview.max_body_bytes > crate::config_preview::MAX_PREVIEW_BODY_BYTES
    {
        warn("preview.max_body_bytes", "is clamped");
    }
    if cfg.preview.ports.contains(&0) {
        warn("preview.ports", "port 0 is ignored");
    }
    if cfg.clipboard.max_image_bytes == 0 {
        warn("clipboard.max_image_bytes", "falls back to the default");
    }
    if cfg.clipboard.keep_hours == 0 {
        warn("clipboard.keep_hours", "is raised to 1");
    }
    if cfg.clipboard.remote_dir.trim().is_empty() {
        warn("clipboard.remote_dir", "falls back to the default");
    }
    if crate::config::validate_strftime(&cfg.bars.date_format).is_err() {
        warn("bars.date_format", "falls back to the default");
    }
    if crate::config::validate_strftime(&cfg.bars.clock_format).is_err() {
        warn("bars.clock_format", "falls back to the default");
    }
    // Float display ranges name the value too (a number, never a secret).
    warnings.extend(config_validate::float_range_warnings(cfg));
    warnings
}

fn bounded_serialized_config(cfg: &Config) -> Result<Vec<u8>, ConfigAdmissionError> {
    bounded_json_bytes(cfg)
}

fn host_identity(hosts: &HostDefinitionsSnapshot) -> Result<SourceIdentity, ConfigAdmissionError> {
    let bytes = bounded_json_bytes(&(hosts.observed_schema(), hosts.definitions()))
        .map_err(|_| ConfigAdmissionError::HostInvalid)?;
    Ok(SourceIdentity {
        identity_digest: digest(
            b"thegn/config-admission/host-identity/v1",
            &[b"state-hosts"],
        ),
        content_digest: digest(b"thegn/config-admission/host-bytes/v1", &[&bytes]),
        bytes: bytes.len(),
    })
}

fn bounded_json_bytes<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, ConfigAdmissionError> {
    struct Limited {
        bytes: Vec<u8>,
        limit: usize,
    }

    impl io::Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let remaining = self.limit.saturating_sub(self.bytes.len());
            if bytes.len() > remaining {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "serialization budget",
                ));
            }
            let needed = self.bytes.len() + bytes.len();
            if needed > self.bytes.capacity() {
                // `try_reserve_exact` takes additional capacity, not the
                // desired final capacity.  Grow geometrically, but clamp the
                // requested final capacity to the logical limit so a write
                // can never retain more than the admitted budget.
                let mut capacity = self.bytes.capacity().max(1);
                while capacity < needed {
                    capacity = capacity.saturating_mul(2).min(self.limit);
                    if capacity < needed && capacity == self.limit {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "serialization budget",
                        ));
                    }
                }
                let additional = capacity - self.bytes.len();
                self.bytes
                    .try_reserve_exact(additional)
                    .map_err(|_| io::Error::other("serialization allocation"))?;
                if self.bytes.capacity() > self.limit {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "serialization capacity budget",
                    ));
                }
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut output = Limited {
        bytes: Vec::with_capacity(config_budget::MAX_NORMALIZED_BYTES.min(4096)),
        limit: config_budget::MAX_NORMALIZED_BYTES,
    };
    serde_json::to_writer(&mut output, value).map_err(|error| {
        if error.is_io() {
            ConfigAdmissionError::Oversized
        } else {
            ConfigAdmissionError::SchemaInvalid
        }
    })?;
    Ok(output.bytes)
}

fn bounded_json_value<T: serde::Serialize>(
    value: &T,
) -> Result<serde_json::Value, ConfigAdmissionError> {
    let bytes = bounded_json_bytes(value)?;
    serde_json::from_slice(&bytes).map_err(|_| ConfigAdmissionError::SchemaInvalid)
}

fn trace_entry(layer: LayerKind, parsed: &ParsedLayer) -> LayerTraceEntry {
    LayerTraceEntry {
        layer,
        source: parsed.identity.clone(),
        normalized_digest: parsed.normalized_digest,
        diagnostics: parsed.diagnostics.clone(),
    }
}

fn synthetic_identity(label: &str, bytes: usize) -> SourceIdentity {
    SourceIdentity {
        identity_digest: digest(
            b"thegn/config-admission/synthetic-identity/v1",
            &[label.as_bytes()],
        ),
        content_digest: digest(
            b"thegn/config-admission/synthetic-content/v1",
            &[label.as_bytes()],
        ),
        bytes,
    }
}

fn synthetic_identity_from_pairs(label: &str, pairs: &BTreeMap<String, String>) -> SourceIdentity {
    let mut parts = Vec::new();
    for (key, value) in pairs {
        parts.push(key.as_bytes());
        parts.push(value.as_bytes());
    }
    let refs: Vec<&[u8]> = parts;
    SourceIdentity {
        identity_digest: digest(
            b"thegn/config-admission/pairs-identity/v1",
            &[label.as_bytes()],
        ),
        content_digest: digest(b"thegn/config-admission/pairs-content/v1", &refs),
        bytes: pairs
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum(),
    }
}

fn synthetic_identity_from_strings(label: &str, values: &[String]) -> SourceIdentity {
    let refs: Vec<&[u8]> = values.iter().map(String::as_bytes).collect();
    SourceIdentity {
        identity_digest: digest(
            b"thegn/config-admission/strings-identity/v1",
            &[label.as_bytes()],
        ),
        content_digest: digest(b"thegn/config-admission/strings-content/v1", &refs),
        bytes: values.iter().map(String::len).sum(),
    }
}

fn safe_message(message: &str) -> String {
    let redacted = crate::log_redact::redact_text_line(message);
    let limit = config_budget::MAX_DIAGNOSTIC_BYTES;
    if redacted.len() <= limit {
        return redacted;
    }
    let mut end = limit;
    while end > 0 && !redacted.is_char_boundary(end) {
        end -= 1;
    }
    redacted[..end].to_string()
}

fn bounded_diagnostics(
    diagnostics: impl Iterator<Item = AdmissionDiagnostic>,
) -> Vec<AdmissionDiagnostic> {
    diagnostics.take(config_budget::MAX_DIAGNOSTICS).collect()
}

fn digest(domain: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain.len().to_le_bytes());
    hasher.update(domain);
    for part in parts {
        hasher.update(part.len().to_le_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
}

#[cfg(test)]
#[path = "config_admission_tests.rs"]
mod tests;
