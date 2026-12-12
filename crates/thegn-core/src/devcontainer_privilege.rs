//! Canonical privilege requests declared by devcontainer inputs.

use std::path::PathBuf;

use serde_json::Value;

/// A devcontainer capability that must be covered by an explicit privilege grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivilegeRequest {
    Privileged,
    CapAdd(String),
    SecurityOpt(String),
    Device(String),
    EngineSocket(PathBuf),
    Init,
    RunArg(String),
    Entrypoint(String),
}

/// Where a privilege request originated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestOrigin {
    RepoFile,
    Feature(String),
    ImageLabel,
    ComposeService(String),
    CreatedContainer,
}

/// The result of checking privilege requests against the explicitly approved
/// set. `Init` is benign in W1 and is therefore always allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeVerdict {
    Allowed,
    Refused,
}

/// Input the privilege parsers could not interpret. Callers must treat it as
/// a refusal: an unreadable merge or inspect result is never "no requests".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeParseError {
    /// `read-configuration` output has no `mergedConfiguration` object.
    MissingMergedConfiguration,
    /// `inspect` output is not exactly one object with a `HostConfig` object.
    MissingHostConfig,
}

/// Extract privilege requests from the CLI's
/// `read-configuration --include-merged-configuration` output.
/// `sockets` also carries the thegn control paths supplied by the host.
pub fn requests_from_merged(
    merged: &Value,
    sockets: &[PathBuf],
) -> Result<Vec<(PrivilegeRequest, RequestOrigin)>, PrivilegeParseError> {
    let config = merged
        .get("mergedConfiguration")
        .filter(|value| value.is_object())
        .ok_or(PrivilegeParseError::MissingMergedConfiguration)?;
    let repo = merged.get("configuration").and_then(Value::as_object);
    // RepoFile only when the repo file itself declares this exact value;
    // anything else came from feature or image-label metadata.
    let origin = |key: &str, item: Option<&str>| {
        if repo.is_some_and(|repo| declares(repo.get(key), item)) {
            RequestOrigin::RepoFile
        } else {
            RequestOrigin::Feature("merged metadata".into())
        }
    };
    let mut requests = Vec::new();
    if config.get("privileged").and_then(Value::as_bool) == Some(true) {
        requests.push((PrivilegeRequest::Privileged, origin("privileged", None)));
    }
    push_strings(config.get("capAdd"), |value| {
        let origin = origin("capAdd", Some(value.as_str()));
        requests.push((PrivilegeRequest::CapAdd(value), origin));
    });
    push_strings(config.get("securityOpt"), |value| {
        let origin = origin("securityOpt", Some(value.as_str()));
        requests.push((PrivilegeRequest::SecurityOpt(value), origin));
    });
    if config.get("init").and_then(Value::as_bool) == Some(true) {
        requests.push((PrivilegeRequest::Init, origin("init", None)));
    }
    // The CLI merges per-feature `entrypoint` values into `entrypoints`.
    for key in ["entrypoint", "entrypoints"] {
        push_strings(config.get(key), |value| {
            let origin = origin("entrypoint", Some(value.as_str()));
            requests.push((PrivilegeRequest::Entrypoint(value), origin));
        });
    }
    if let Some(run_args) = config.get("runArgs").and_then(Value::as_array) {
        for value in run_args.iter().filter_map(Value::as_str) {
            requests.push((
                PrivilegeRequest::RunArg(value.into()),
                origin("runArgs", Some(value)),
            ));
        }
    }
    if let Some(mounts) = config.get("mounts").and_then(Value::as_array) {
        for mount in mounts {
            if let Some(source) = mount_source(mount)
                && protected_source(&source, sockets)
            {
                let in_repo = repo
                    .and_then(|repo| repo.get("mounts"))
                    .and_then(Value::as_array)
                    .is_some_and(|mounts| {
                        mounts
                            .iter()
                            .any(|m| mount_source(m).as_ref() == Some(&source))
                    });
                let origin = if in_repo {
                    RequestOrigin::RepoFile
                } else {
                    RequestOrigin::Feature("merged metadata".into())
                };
                requests.push((PrivilegeRequest::EngineSocket(source), origin));
            }
        }
    }
    Ok(requests)
}

/// Extract privilege requests from Docker-compatible `inspect` JSON. Accepts
/// the engine's one-element array or the bare object.
pub fn requests_from_inspect(
    inspect: &Value,
    sockets: &[PathBuf],
) -> Result<Vec<PrivilegeRequest>, PrivilegeParseError> {
    let inspect = match inspect {
        Value::Array(items) if items.len() == 1 => &items[0],
        Value::Array(_) => return Err(PrivilegeParseError::MissingHostConfig),
        other => other,
    };
    let host = inspect
        .get("HostConfig")
        .filter(|value| value.is_object())
        .ok_or(PrivilegeParseError::MissingHostConfig)?;
    let mut requests = Vec::new();
    if host.get("Privileged").and_then(Value::as_bool) == Some(true) {
        requests.push(PrivilegeRequest::Privileged);
    }
    push_strings(host.get("CapAdd"), |value| {
        requests.push(PrivilegeRequest::CapAdd(value));
    });
    push_strings(host.get("SecurityOpt"), |value| {
        requests.push(PrivilegeRequest::SecurityOpt(value));
    });
    if host.get("Init").and_then(Value::as_bool) == Some(true) {
        requests.push(PrivilegeRequest::Init);
    }
    if let Some(devices) = host.get("Devices").and_then(Value::as_array) {
        for device in devices {
            if let Some(path) = device
                .get("PathOnHost")
                .or_else(|| device.get("DevicePath"))
                .and_then(Value::as_str)
            {
                requests.push(PrivilegeRequest::Device(path.into()));
            }
        }
    }
    if let Some(mounts) = inspect.get("Mounts").and_then(Value::as_array) {
        for mount in mounts {
            if let Some(source) = mount.get("Source").and_then(Value::as_str) {
                let source = PathBuf::from(source);
                if protected_source(&source, sockets) {
                    requests.push(PrivilegeRequest::EngineSocket(source));
                }
            }
        }
    }
    Ok(requests)
}

/// Refuse every request outside the approved set, with W1's benign `Init`
/// exception. Exact equality prevents a broad grant from covering a new value.
pub fn compare(requests: &[PrivilegeRequest], approved: &[PrivilegeRequest]) -> PrivilegeVerdict {
    if requests
        .iter()
        .all(|request| *request == PrivilegeRequest::Init || approved.contains(request))
    {
        PrivilegeVerdict::Allowed
    } else {
        PrivilegeVerdict::Refused
    }
}

fn declares(repo_value: Option<&Value>, item: Option<&str>) -> bool {
    match (repo_value, item) {
        (Some(Value::Bool(true)), None) => true,
        (Some(Value::String(value)), Some(item)) => value == item,
        (Some(Value::Array(values)), Some(item)) => {
            values.iter().any(|value| value.as_str() == Some(item))
        }
        _ => false,
    }
}

fn push_strings(value: Option<&Value>, mut push: impl FnMut(String)) {
    match value {
        Some(Value::String(value)) => push(value.clone()),
        Some(Value::Array(values)) => {
            for value in values.iter().filter_map(Value::as_str) {
                push(value.into());
            }
        }
        _ => {}
    }
}

fn mount_source(mount: &Value) -> Option<PathBuf> {
    if let Some(source) = mount.get("source").and_then(Value::as_str) {
        return Some(PathBuf::from(source));
    }
    let value = mount.as_str()?;
    // The engine's `--mount` parser lower-cases keys and trims fields, so
    // `Source=` / ` src=` name the same host path.
    value.split(',').find_map(|part| {
        let (key, val) = part.split_once('=')?;
        matches!(key.trim().to_ascii_lowercase().as_str(), "source" | "src")
            .then(|| PathBuf::from(val.trim()))
    })
}

/// Whether a host `source` equals, contains, or lies inside a protected path.
/// Both sides are resolved (`..`, symlinks) first so `/run/x/../docker.sock` or
/// a symlinked alias cannot slip past a literal comparison. Relative sources
/// are volume names, not host paths.
fn protected_source(source: &std::path::Path, sockets: &[PathBuf]) -> bool {
    // `has_root` accepts engine paths such as `/run/docker.sock` on Windows,
    // where they have a root directory but no drive prefix. Relative strings
    // (including empty volume names) remain non-host volume sources.
    if !source.has_root() {
        return false;
    }
    let source = crate::sandbox_runtime_escape::canonical_or_normalized(source);
    sockets.iter().any(|protected| {
        let protected = crate::sandbox_runtime_escape::canonical_or_normalized(protected);
        source == protected || protected.starts_with(&source) || source.starts_with(&protected)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merged_privileged_from_feature_refused() {
        let merged = json!({
            "configuration": { "image": "example", "privileged": false },
            "mergedConfiguration": { "privileged": true }
        });
        let requests = requests_from_merged(&merged, &[]).unwrap();
        assert_eq!(requests[0].0, PrivilegeRequest::Privileged);
        assert!(matches!(requests[0].1, RequestOrigin::Feature(_)));
        assert_eq!(
            compare(&[requests[0].0.clone()], &[]),
            PrivilegeVerdict::Refused
        );
    }

    #[test]
    fn merged_docker_socket_mount_refused() {
        let socket = PathBuf::from("/run/docker.sock");
        let merged = json!({
            "mergedConfiguration": {
                "mounts": ["type=bind,source=/run/docker.sock,target=/var/run/docker.sock"]
            }
        });
        let requests = requests_from_merged(&merged, std::slice::from_ref(&socket)).unwrap();
        assert!(
            requests
                .iter()
                .any(|(request, _)| { *request == PrivilegeRequest::EngineSocket(socket.clone()) })
        );
        assert_eq!(
            compare(&[PrivilegeRequest::EngineSocket(socket)], &[]),
            PrivilegeVerdict::Refused
        );
    }

    #[test]
    fn merged_socket_mount_spellings_are_refused() {
        let socket = PathBuf::from("/run/docker.sock");
        for mount in [
            json!("type=bind,source=/run/thegn-test-missing/../docker.sock,target=/s"),
            json!("type=bind,Source=/run/docker.sock,target=/s"),
            json!("type=bind, src=/run/docker.sock,target=/s"),
            json!({ "source": "/run//docker.sock/", "target": "/s" }),
        ] {
            let merged = json!({ "mergedConfiguration": { "mounts": [mount.clone()] } });
            let requests = requests_from_merged(&merged, std::slice::from_ref(&socket)).unwrap();
            assert!(
                requests
                    .iter()
                    .any(|(request, _)| matches!(request, PrivilegeRequest::EngineSocket(_))),
                "{mount}"
            );
        }
        let volume =
            json!({ "mergedConfiguration": { "mounts": ["type=volume,source=,target=/s"] } });
        assert!(
            requests_from_merged(&volume, std::slice::from_ref(&socket))
                .unwrap()
                .is_empty()
        );
        let relative_volume =
            json!({ "mergedConfiguration": { "mounts": ["type=volume,source=cache,target=/s"] } });
        assert!(
            requests_from_merged(&relative_volume, std::slice::from_ref(&socket))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn merged_capadd_sys_ptrace_needs_grant() {
        let merged = json!({ "mergedConfiguration": { "capAdd": ["SYS_PTRACE"] } });
        let requests = requests_from_merged(&merged, &[]).unwrap();
        assert_eq!(requests[0].0, PrivilegeRequest::CapAdd("SYS_PTRACE".into()));
        assert_eq!(
            compare(&[requests[0].0.clone()], &[]),
            PrivilegeVerdict::Refused
        );
        assert_eq!(
            compare(&[requests[0].0.clone()], &[requests[0].0.clone()]),
            PrivilegeVerdict::Allowed
        );
    }

    #[test]
    fn merged_unparseable_makes_cli_ineligible() {
        // Output without a merged object (old CLI lacking the flag, or
        // garbage) must be an error, never "no requests".
        for merged in [
            json!({ "configuration": { "privileged": false } }),
            json!({ "mergedConfiguration": "privileged" }),
            json!(null),
        ] {
            assert_eq!(
                requests_from_merged(&merged, &[]),
                Err(PrivilegeParseError::MissingMergedConfiguration)
            );
        }
    }

    #[test]
    fn merged_entrypoints_from_features_are_requests() {
        let merged = json!({ "mergedConfiguration": { "entrypoints": ["/feature/start.sh"] } });
        let requests = requests_from_merged(&merged, &[]).unwrap();
        assert_eq!(
            requests[0].0,
            PrivilegeRequest::Entrypoint("/feature/start.sh".into())
        );
    }

    #[test]
    fn inspect_array_output_is_parsed_and_malformed_is_error() {
        let inspect = json!([{ "HostConfig": { "Privileged": true } }]);
        assert_eq!(
            requests_from_inspect(&inspect, &[]),
            Ok(vec![PrivilegeRequest::Privileged])
        );
        for bad in [json!([]), json!([{}, {}]), json!({}), json!(null)] {
            assert_eq!(
                requests_from_inspect(&bad, &[]),
                Err(PrivilegeParseError::MissingHostConfig)
            );
        }
    }

    #[test]
    fn inspect_privileged_and_device_requests_are_refused() {
        let inspect = json!({ "HostConfig": {
            "Privileged": true,
            "Devices": [{ "PathOnHost": "/dev/kvm" }]
        }});
        let requests = requests_from_inspect(&inspect, &[]).unwrap();
        assert!(requests.contains(&PrivilegeRequest::Privileged));
        assert!(requests.contains(&PrivilegeRequest::Device("/dev/kvm".into())));
        assert_eq!(compare(&requests, &[]), PrivilegeVerdict::Refused);
    }

    #[test]
    fn init_is_benign_but_other_inspected_requests_are_not() {
        assert_eq!(
            compare(&[PrivilegeRequest::Init], &[]),
            PrivilegeVerdict::Allowed
        );
        assert_eq!(
            compare(
                &[PrivilegeRequest::SecurityOpt("seccomp=unconfined".into())],
                &[]
            ),
            PrivilegeVerdict::Refused
        );
    }
}
