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

/// Extract privilege requests from the CLI's `mergedConfiguration` result.
/// `sockets` also carries the thegn control paths supplied by the host.
pub fn requests_from_merged(
    merged: &Value,
    sockets: &[PathBuf],
) -> Vec<(PrivilegeRequest, RequestOrigin)> {
    let Some(config) = merged
        .get("mergedConfiguration")
        .filter(|value| value.is_object())
        .or_else(|| merged.as_object().map(|_| merged))
    else {
        return Vec::new();
    };
    let repo = merged.get("configuration").and_then(Value::as_object);
    let origin = |key: &str| {
        if repo.is_some_and(|repo| repo.contains_key(key)) {
            RequestOrigin::RepoFile
        } else {
            RequestOrigin::Feature("merged metadata".into())
        }
    };
    let mut requests = Vec::new();
    if config.get("privileged").and_then(Value::as_bool) == Some(true) {
        requests.push((PrivilegeRequest::Privileged, origin("privileged")));
    }
    push_strings(config.get("capAdd"), |value| {
        requests.push((PrivilegeRequest::CapAdd(value), origin("capAdd")));
    });
    push_strings(config.get("securityOpt"), |value| {
        requests.push((PrivilegeRequest::SecurityOpt(value), origin("securityOpt")));
    });
    if config.get("init").and_then(Value::as_bool) == Some(true) {
        requests.push((PrivilegeRequest::Init, origin("init")));
    }
    push_strings(config.get("entrypoint"), |value| {
        requests.push((PrivilegeRequest::Entrypoint(value), origin("entrypoint")));
    });
    if let Some(run_args) = config.get("runArgs").and_then(Value::as_array) {
        for value in run_args.iter().filter_map(Value::as_str) {
            requests.push((PrivilegeRequest::RunArg(value.into()), origin("runArgs")));
        }
    }
    if let Some(mounts) = config.get("mounts").and_then(Value::as_array) {
        for mount in mounts {
            if let Some(source) = mount_source(mount)
                && protected_source(&source, sockets)
            {
                requests.push((PrivilegeRequest::EngineSocket(source), origin("mounts")));
            }
        }
    }
    requests
}

/// Extract privilege requests from Docker-compatible `inspect` JSON.
pub fn requests_from_inspect(inspect: &Value, sockets: &[PathBuf]) -> Vec<PrivilegeRequest> {
    let Some(host) = inspect.get("HostConfig") else {
        return Vec::new();
    };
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
    requests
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
    value.split(',').find_map(|part| {
        part.strip_prefix("source=")
            .or_else(|| part.strip_prefix("src="))
            .map(PathBuf::from)
    })
}

fn protected_source(source: &std::path::Path, sockets: &[PathBuf]) -> bool {
    sockets.iter().any(|protected| {
        source == protected || protected.starts_with(source) || source.starts_with(protected)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merged_privileged_from_feature_refused() {
        let merged = json!({
            "configuration": { "image": "example" },
            "mergedConfiguration": { "privileged": true }
        });
        let requests = requests_from_merged(&merged, &[]);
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
        let requests = requests_from_merged(&merged, std::slice::from_ref(&socket));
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
    fn merged_capadd_sys_ptrace_needs_grant() {
        let merged = json!({ "mergedConfiguration": { "capAdd": ["SYS_PTRACE"] } });
        let requests = requests_from_merged(&merged, &[]);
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
        let requests = requests_from_merged(&json!({ "configuration": {} }), &[]);
        assert!(requests.is_empty());
        assert!(requests_from_merged(&json!(null), &[]).is_empty());
    }

    #[test]
    fn inspect_privileged_and_device_requests_are_refused() {
        let inspect = json!({ "HostConfig": {
            "Privileged": true,
            "Devices": [{ "PathOnHost": "/dev/kvm" }]
        }});
        let requests = requests_from_inspect(&inspect, &[]);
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
