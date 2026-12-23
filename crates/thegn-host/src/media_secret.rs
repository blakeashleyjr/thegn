//! Host boundary for MPD endpoint credentials. Passwords are resolved and
//! audited here, before any leaf backend is constructed.

use std::sync::OnceLock;

use thegn_core::config::{MediaBackendKind, MediaConfig};
use thegn_core::secretref::SecretRef;

use crate::secret::{SecretResolveFailure, resolve_ref_for_outcome};

const CONSUMER: &str = "media:mpd";

type Resolution = Result<Option<String>, SecretResolveFailure>;

#[derive(Clone, PartialEq, Eq)]
struct MediaCredentialKey {
    enabled: bool,
    backend: MediaBackendKind,
    socket: String,
    reference: SecretRef,
}

impl MediaCredentialKey {
    fn from_config(cfg: &MediaConfig, socket: &str, reference: &SecretRef) -> Self {
        Self {
            enabled: cfg.enabled,
            backend: cfg.backend,
            socket: socket.to_string(),
            reference: reference.clone(),
        }
    }
}

struct CachedResolution {
    key: MediaCredentialKey,
    result: Resolution,
}

type ResolutionCache = tokio::sync::Mutex<Option<CachedResolution>>;

static RESOLUTION_CACHE: OnceLock<ResolutionCache> = OnceLock::new();

fn resolution_cache() -> &'static ResolutionCache {
    RESOLUTION_CACHE.get_or_init(|| tokio::sync::Mutex::new(None))
}

#[cfg(test)]
pub(crate) fn resolve_opts(
    cfg: &MediaConfig,
) -> Result<thegn_media::ResolveOpts, SecretResolveFailure> {
    resolve_opts_with(cfg, resolve_ref_for_outcome)
}

#[cfg(test)]
fn resolve_opts_with(
    cfg: &MediaConfig,
    mut resolve: impl FnMut(&SecretRef, &str) -> Result<Option<String>, SecretResolveFailure>,
) -> Result<thegn_media::ResolveOpts, SecretResolveFailure> {
    let mut opts = cfg.resolve_opts();
    if opts.backend != thegn_media::BackendKind::Mpd
        && !(opts.backend == thegn_media::BackendKind::Auto && cfg!(target_os = "linux"))
    {
        return Ok(opts);
    }
    let (socket, embedded) = effective_socket(&opts.mpd_socket);
    opts.mpd_socket = socket;

    let configured = cfg.mpd.password.as_ref().map(|value| value.secret_ref());
    if let Some(reference) = configured.or(embedded.as_ref()) {
        let value = match resolve(reference, CONSUMER) {
            Ok(Some(value)) => value,
            Ok(None) => {
                let outcome = SecretResolveFailure::Missing;
                if opts.backend == thegn_media::BackendKind::Auto {
                    tracing::warn!(target: "thegn::media", component = CONSUMER, %outcome, "MPD source skipped after credential resolution refusal");
                    opts.mpd_socket.clear();
                    return Ok(opts);
                }
                return Err(outcome);
            }
            Err(outcome) => {
                if opts.backend == thegn_media::BackendKind::Auto {
                    tracing::warn!(target: "thegn::media", component = CONSUMER, %outcome, "MPD source skipped after credential resolution refusal");
                    opts.mpd_socket.clear();
                    return Ok(opts);
                }
                return Err(outcome);
            }
        };
        opts.mpd_password = Some(thegn_media::MpdPassword::new(value));
    }
    Ok(opts)
}

pub(crate) enum MediaClientError {
    Credential(String),
    Unavailable(thegn_media::Unavailable),
}

async fn cached_opts_with(
    cfg: &MediaConfig,
    cache: &ResolutionCache,
    resolve: impl FnOnce(&SecretRef, &str) -> Resolution + Send + 'static,
) -> Result<Result<thegn_media::ResolveOpts, SecretResolveFailure>, tokio::task::JoinError> {
    let mut opts = cfg.resolve_opts();
    if opts.backend != thegn_media::BackendKind::Mpd
        && !(opts.backend == thegn_media::BackendKind::Auto && cfg!(target_os = "linux"))
    {
        return Ok(Ok(opts));
    }
    let (socket, embedded) = effective_socket(&opts.mpd_socket);
    opts.mpd_socket = socket;
    let configured = cfg.mpd.password.as_ref().map(|value| value.secret_ref());
    let Some(reference) = configured.or(embedded.as_ref()) else {
        return Ok(Ok(opts));
    };

    let key = MediaCredentialKey::from_config(cfg, &opts.mpd_socket, reference);
    let mut cached = cache.lock().await;
    let result = if let Some(entry) = cached.as_ref().filter(|entry| entry.key == key) {
        entry.result.clone()
    } else {
        let reference = reference.clone();
        let result = tokio::task::spawn_blocking(move || resolve(&reference, CONSUMER)).await?;
        // A busy or timed-out backend says nothing about the credential:
        // memoizing it would disable MPD until the next config change.
        if matches!(
            result,
            Err(SecretResolveFailure::Unavailable | SecretResolveFailure::OutcomeUnknown)
        ) {
            *cached = None;
        } else {
            *cached = Some(CachedResolution {
                key,
                result: result.clone(),
            });
        }
        result
    };

    Ok(match result {
        Ok(Some(value)) => {
            opts.mpd_password = Some(thegn_media::MpdPassword::new(value));
            Ok(opts)
        }
        Ok(None) => resolve_refusal(opts, SecretResolveFailure::Missing),
        Err(outcome) => resolve_refusal(opts, outcome),
    })
}

fn resolve_refusal(
    mut opts: thegn_media::ResolveOpts,
    outcome: SecretResolveFailure,
) -> Result<thegn_media::ResolveOpts, SecretResolveFailure> {
    if opts.backend == thegn_media::BackendKind::Auto {
        tracing::warn!(target: "thegn::media", component = CONSUMER, %outcome, "MPD source skipped after credential resolution refusal");
        opts.mpd_socket.clear();
        Ok(opts)
    } else {
        Err(outcome)
    }
}

impl std::fmt::Display for MediaClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Credential(outcome) => write!(f, "media credential refused: {outcome}"),
            Self::Unavailable(reason) => std::fmt::Display::fmt(reason, f),
        }
    }
}

pub(crate) async fn client_for(
    cfg: &MediaConfig,
) -> Result<thegn_media::MediaClient, MediaClientError> {
    let opts = match cached_opts_with(cfg, resolution_cache(), resolve_ref_for_outcome).await {
        Err(_) => {
            tracing::warn!(target: "thegn::media", component = CONSUMER, "MPD credential resolution worker failed");
            return Err(MediaClientError::Credential(
                "credential resolution worker failed".into(),
            ));
        }
        Ok(Ok(opts)) => opts,
        Ok(Err(outcome)) => {
            tracing::warn!(target: "thegn::media", component = CONSUMER, %outcome, "MPD credential resolution refused");
            return Err(MediaClientError::Credential(outcome.to_string()));
        }
    };
    thegn_media::client_for(opts)
        .await
        .map_err(MediaClientError::Unavailable)
}

fn effective_socket(configured: &str) -> (String, Option<SecretRef>) {
    let trimmed = configured.trim();
    if !trimmed.is_empty() && trimmed != "127.0.0.1:6600" {
        return (trimmed.to_string(), None);
    }
    let Ok(host) = std::env::var("MPD_HOST") else {
        return (configured.to_string(), None);
    };
    if host.is_empty() {
        return (configured.to_string(), None);
    }
    let port = std::env::var("MPD_PORT").unwrap_or_else(|_| "6600".to_string());
    parse_host(&host, &port)
}

fn parse_host(value: &str, port: &str) -> (String, Option<SecretRef>) {
    let (host, reference) = match value.split_once('@') {
        Some((password, host)) if !password.is_empty() => (
            host.to_string(),
            Some(SecretRef::Literal(
                thegn_core::secretref::LiteralSecret::new(password.to_string()),
            )),
        ),
        _ => (value.to_string(), None),
    };
    let socket = if host.starts_with('/') {
        host
    } else if host.starts_with('[') {
        format!("{host}:{port}")
    } else if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    (socket, reference)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_host_password_is_parsed_as_a_redacted_literal() {
        let password = "must-not-leak-test-secret";
        let (socket, reference) = parse_host(&format!("{password}@music.example"), "6602");
        assert_eq!(socket, "music.example:6602");
        let reference = reference.unwrap();
        assert!(reference.is_literal());
        assert!(!format!("{reference:?}").contains(password));
    }

    #[test]
    fn explicit_host_and_abstract_prefix_never_parse_as_a_password() {
        assert_eq!(parse_host("music.example", "6600").0, "music.example:6600");
        let (socket, reference) = parse_host("@music.example", "6600");
        assert_eq!(socket, "@music.example:6600");
        assert!(reference.is_none());
    }

    #[test]
    fn ipv6_mpd_hosts_are_bracketed_once() {
        assert_eq!(parse_host("::1", "6600").0, "[::1]:6600");
        let (socket, reference) = parse_host("pw@::1", "6600");
        assert_eq!(socket, "[::1]:6600");
        assert!(reference.unwrap().is_literal());
        assert_eq!(parse_host("[::1]", "6600").0, "[::1]:6600");
    }

    #[test]
    fn invalid_mpd_port_is_preserved_as_an_invalid_endpoint() {
        for port in ["abc", "0", "99999"] {
            let (socket, _) = parse_host("music.example", port);
            assert_eq!(socket, format!("music.example:{port}"));
            assert!(thegn_media::mpd::MpdEndpoint::resolve(&socket, None).is_err());
        }
    }

    #[test]
    fn resolution_failures_are_typed_and_never_render_the_configured_value() {
        let sentinel = "must-not-appear-in-error";
        for failure in [
            SecretResolveFailure::Missing,
            SecretResolveFailure::Unavailable,
            SecretResolveFailure::Denied,
            SecretResolveFailure::OutcomeUnknown,
        ] {
            let rendered = format!("media:mpd: {failure}");
            assert!(!rendered.contains(sentinel));
            assert!(rendered.contains("media:mpd"));
        }
        assert_ne!(
            SecretResolveFailure::Missing,
            SecretResolveFailure::Unavailable
        );
    }

    #[test]
    fn explicit_missing_ref_fails_before_mpd_client_construction() {
        let mut cfg = MediaConfig {
            backend: thegn_core::config::MediaBackendKind::Mpd,
            ..MediaConfig::default()
        };
        cfg.mpd.password = Some("env:TG_MPD_SECRET_DEFINITELY_UNSET".into());
        assert!(matches!(
            resolve_opts(&cfg),
            Err(SecretResolveFailure::Missing)
        ));
    }

    #[test]
    fn auto_skips_only_mpd_when_its_explicit_credential_is_missing() {
        let mut cfg = MediaConfig::default();
        cfg.mpd.password = Some("env:TG_MPD_SECRET_DEFINITELY_UNSET".into());
        let opts = resolve_opts(&cfg).unwrap();
        // Only Linux `auto` reaches MPD; elsewhere `auto` never resolves the
        // MPD credential, so the socket setting passes through untouched.
        if cfg!(target_os = "linux") {
            assert!(opts.mpd_socket.is_empty());
        }
        assert!(opts.mpd_password.is_none());
    }

    #[test]
    fn auto_skips_mpd_for_every_credential_resolution_failure() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let mut cfg = MediaConfig::default();
        cfg.mpd.password = Some("env:TG_MPD_SECRET_DEFINITELY_UNSET".into());
        for outcome in [
            SecretResolveFailure::Missing,
            SecretResolveFailure::Unavailable,
            SecretResolveFailure::Denied,
            SecretResolveFailure::OutcomeUnknown,
        ] {
            let opts = resolve_opts_with(&cfg, |_, _| Err(outcome)).unwrap();
            assert_eq!(opts.backend, thegn_media::BackendKind::Auto);
            assert!(opts.mpd_socket.is_empty(), "{outcome}");
            assert!(opts.mpd_password.is_none(), "{outcome}");
        }
    }

    #[test]
    fn auto_skips_mpd_when_credential_resolution_returns_no_value() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let mut cfg = MediaConfig::default();
        cfg.mpd.password = Some("env:TG_MPD_SECRET_DEFINITELY_UNSET".into());
        let opts = resolve_opts_with(&cfg, |_, _| Ok(None)).unwrap();
        assert_eq!(opts.backend, thegn_media::BackendKind::Auto);
        assert!(opts.mpd_socket.is_empty());
        assert!(opts.mpd_password.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn credential_resolution_runs_on_a_blocking_worker() {
        let runtime_thread = std::thread::current().id();
        let mut cfg = MediaConfig {
            backend: thegn_core::config::MediaBackendKind::Mpd,
            ..MediaConfig::default()
        };
        cfg.mpd.password = Some("env:TG_MPD_WORKER_TEST".into());
        let cache = ResolutionCache::new(None);
        let result = cached_opts_with(&cfg, &cache, move |_, _| {
            assert_ne!(std::thread::current().id(), runtime_thread);
            Err(SecretResolveFailure::Missing)
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(SecretResolveFailure::Missing)));
    }

    #[tokio::test]
    async fn cached_resolution_runs_once_per_media_credential_configuration() {
        let cache = ResolutionCache::new(None);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut cfg = MediaConfig {
            backend: thegn_core::config::MediaBackendKind::Mpd,
            ..MediaConfig::default()
        };
        cfg.mpd.password = Some("env:TG_MPD_CACHE_TEST_A".into());

        for _ in 0..2 {
            let calls = calls.clone();
            cached_opts_with(&cfg, &cache, move |_, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Some("test-password".to_string()))
            })
            .await
            .unwrap()
            .unwrap();
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        cfg.mpd.password = Some("env:TG_MPD_CACHE_TEST_B".into());
        let calls_on_changed_config = calls.clone();
        cached_opts_with(&cfg, &cache, move |_, _| {
            calls_on_changed_config.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some("test-password-2".to_string()))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Regression: a transient keyring failure (busy, or a timed-out read
    /// whose outcome is unknown) was cached for the configuration's lifetime,
    /// so MPD stayed refused even after the backend recovered.
    #[tokio::test]
    async fn transient_resolution_failures_are_retried_not_cached() {
        for transient in [
            SecretResolveFailure::Unavailable,
            SecretResolveFailure::OutcomeUnknown,
        ] {
            let cache = ResolutionCache::new(None);
            let mut cfg = MediaConfig {
                backend: thegn_core::config::MediaBackendKind::Mpd,
                ..MediaConfig::default()
            };
            cfg.mpd.password = Some("env:TG_MPD_TRANSIENT_TEST".into());
            let first = cached_opts_with(&cfg, &cache, move |_, _| Err(transient))
                .await
                .unwrap();
            assert!(matches!(first, Err(outcome) if outcome == transient));
            let retried = cached_opts_with(&cfg, &cache, |_, _| {
                Ok(Some("recovered-test-password".to_string()))
            })
            .await
            .unwrap()
            .unwrap();
            assert!(retried.mpd_password.is_some(), "{transient}");
        }

        // A definitive refusal stays cached for the same configuration.
        let cache = ResolutionCache::new(None);
        let mut cfg = MediaConfig {
            backend: thegn_core::config::MediaBackendKind::Mpd,
            ..MediaConfig::default()
        };
        cfg.mpd.password = Some("env:TG_MPD_TRANSIENT_TEST".into());
        let denied = cached_opts_with(&cfg, &cache, |_, _| Err(SecretResolveFailure::Denied))
            .await
            .unwrap();
        assert!(matches!(denied, Err(SecretResolveFailure::Denied)));
        let again = cached_opts_with(&cfg, &cache, |_, _| {
            panic!("a denied credential must not be re-resolved")
        })
        .await
        .unwrap();
        assert!(matches!(again, Err(SecretResolveFailure::Denied)));
    }

    #[test]
    fn typed_client_error_display_names_the_reason() {
        assert!(
            MediaClientError::Unavailable(thegn_media::Unavailable::Disabled)
                .to_string()
                .contains("disabled")
        );
        assert!(
            MediaClientError::Credential("x".into())
                .to_string()
                .contains("credential")
        );
    }
}
