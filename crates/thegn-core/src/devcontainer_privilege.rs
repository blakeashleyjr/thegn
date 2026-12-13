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
    // Host namespace sharing is a container escape surface: express each as
    // the `docker run` flag that would request it, so it needs the same
    // explicit grant as a declared `runArgs` entry.
    for (field, flag) in [
        ("PidMode", "--pid"),
        ("IpcMode", "--ipc"),
        ("NetworkMode", "--network"),
        ("UsernsMode", "--userns"),
        ("UTSMode", "--uts"),
    ] {
        if host.get(field).and_then(Value::as_str) == Some("host") {
            requests.push(PrivilegeRequest::RunArg(format!("{flag}=host")));
        }
    }
    if let Some(device_requests) = host.get("DeviceRequests").and_then(Value::as_array) {
        for device_request in device_requests {
            requests.push(PrivilegeRequest::RunArg(format!(
                "--gpus={}",
                device_request_arg(device_request)
            )));
        }
    }
    push_strings(host.get("DeviceCgroupRules"), |rule| {
        requests.push(PrivilegeRequest::RunArg(format!(
            "--device-cgroup-rule={rule}"
        )));
    });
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

/// The `--gpus` value for one inspected `DeviceRequests` entry: the CLI's
/// shorthand (`all`, a count, or `device=<ids>`) for a plain GPU request, and
/// the raw JSON otherwise, so an unusual request never matches a plain grant.
fn device_request_arg(request: &Value) -> String {
    let driver = request.get("Driver").and_then(Value::as_str).unwrap_or("");
    let plain_gpu = matches!(driver, "" | "nvidia")
        && request
            .get("Capabilities")
            .is_none_or(|caps| caps.is_null() || *caps == serde_json::json!([["gpu"]]))
        && request.get("Options").is_none_or(|options| {
            options.is_null() || options.as_object().is_some_and(|o| o.is_empty())
        });
    let ids: Vec<&str> = request
        .get("DeviceIDs")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let count = request.get("Count").and_then(Value::as_i64).unwrap_or(0);
    if plain_gpu {
        if !ids.is_empty() && count == 0 {
            return format!("device={}", ids.join(","));
        }
        if ids.is_empty() && count == -1 {
            return "all".into();
        }
        if ids.is_empty() && count > 0 {
            return count.to_string();
        }
    }
    request.to_string()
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
    fn inspect_host_namespaces_and_device_requests_are_refused() {
        let inspect = json!({ "HostConfig": {
            "PidMode": "host",
            "IpcMode": "host",
            "NetworkMode": "host",
            "UsernsMode": "host",
            "UTSMode": "host",
            "DeviceRequests": [{ "Driver": "nvidia", "Count": -1, "Capabilities": [["gpu"]] }],
            "DeviceCgroupRules": ["c 189:* rmw"]
        }});
        let requests = requests_from_inspect(&inspect, &[]).unwrap();
        for arg in [
            "--pid=host",
            "--ipc=host",
            "--network=host",
            "--userns=host",
            "--uts=host",
            "--device-cgroup-rule=c 189:* rmw",
        ] {
            assert!(
                requests.contains(&PrivilegeRequest::RunArg(arg.into())),
                "{arg} missing from {requests:?}"
            );
        }
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, PrivilegeRequest::RunArg(a) if a.starts_with("--gpus=")))
        );
        for request in &requests {
            assert_eq!(
                compare(std::slice::from_ref(request), &[]),
                PrivilegeVerdict::Refused
            );
        }
    }

    #[test]
    fn inspect_default_namespace_modes_are_not_requests() {
        let inspect = json!({ "HostConfig": {
            "PidMode": "",
            "IpcMode": "private",
            "NetworkMode": "bridge",
            "UsernsMode": "",
            "DeviceRequests": null,
            "DeviceCgroupRules": null
        }});
        assert_eq!(requests_from_inspect(&inspect, &[]), Ok(vec![]));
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
