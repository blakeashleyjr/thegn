//! Host boundary for MPD endpoint credentials. Passwords are resolved and
//! audited here, before any leaf backend is constructed.

use thegn_core::config::MediaConfig;
use thegn_core::secretref::SecretRef;

use crate::secret::{SecretResolveFailure, resolve_ref_for_outcome};

const CONSUMER: &str = "media:mpd";

pub(crate) fn resolve_opts(
    cfg: &MediaConfig,
) -> Result<thegn_media::ResolveOpts, SecretResolveFailure> {
    resolve_opts_with(cfg, resolve_ref_for_outcome)
}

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

async fn resolve_opts_off_worker(
    cfg: MediaConfig,
    resolve: impl FnOnce(&MediaConfig) -> Result<thegn_media::ResolveOpts, SecretResolveFailure>
    + Send
    + 'static,
) -> Result<Result<thegn_media::ResolveOpts, SecretResolveFailure>, tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || resolve(&cfg)).await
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
    let opts = match resolve_opts_off_worker(cfg.clone(), resolve_opts).await {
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

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_skips_mpd_for_every_credential_resolution_failure() {
        let mut cfg = MediaConfig::default();
        cfg.mpd.password = Some("env:TG_MPD_SECRET_DEFINITELY_UNSET".into());
        for outcome in [
            SecretResolveFailure::Missing,
            SecretResolveFailure::Unavailable,
            SecretResolveFailure::Denied,
            SecretResolveFailure::OutcomeUnknown,
        ] {
            let opts = resolve_opts_with(&cfg, |_, _| Err(outcome.clone())).unwrap();
            assert_eq!(opts.backend, thegn_media::BackendKind::Auto);
            assert!(opts.mpd_socket.is_empty(), "{outcome}");
            assert!(opts.mpd_password.is_none(), "{outcome}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_skips_mpd_when_credential_resolution_returns_no_value() {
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
        let result = resolve_opts_off_worker(MediaConfig::default(), move |_| {
            assert_ne!(std::thread::current().id(), runtime_thread);
            Err(SecretResolveFailure::Missing)
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(SecretResolveFailure::Missing)));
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
