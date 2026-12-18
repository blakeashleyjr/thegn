//! Canonical privilege requests declared by devcontainer inputs.

use std::collections::BTreeMap;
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
    DeviceRequest(GpuDeviceRequest),
    Entrypoint(String),
}

/// A GPU request normalized to Docker's `--gpus` request semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuDeviceRequest {
    pub driver: String,
    pub device_ids: Vec<String>,
    pub count: i64,
    pub capabilities: Vec<Vec<String>>,
    pub options: BTreeMap<String, String>,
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
    /// A privilege-bearing field in `mergedConfiguration` has the wrong JSON type.
    InvalidMergedConfiguration,
    /// `inspect` output is not exactly one object with a `HostConfig` object.
    MissingHostConfig,
    /// A privilege-bearing field in `inspect` has an unsupported JSON type.
    InvalidInspect,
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
    for key in ["privileged", "init"] {
        if config.get(key).is_some_and(|value| !value.is_boolean()) {
            return Err(PrivilegeParseError::InvalidMergedConfiguration);
        }
    }
    for key in [
        "capAdd",
        "securityOpt",
        "entrypoint",
        "entrypoints",
        "runArgs",
        "mounts",
    ] {
        if let Some(value) = config.get(key)
            && !valid_merged_field(key, value)
        {
            return Err(PrivilegeParseError::InvalidMergedConfiguration);
        }
    }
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
        let mut index = 0;
        while index < run_args.len() {
            let Some(value) = run_args[index].as_str() else {
                index += 1;
                continue;
            };
            let (gpu_value, consumed) = if let Some(gpu_value) = value.strip_prefix("--gpus=") {
                (Some(gpu_value), 1)
            } else if value == "--gpus" {
                (run_args.get(index + 1).and_then(Value::as_str), 2)
            } else {
                (None, 1)
            };
            if let Some(gpu_value) = gpu_value {
                if let Some(request) = parse_gpu_request(gpu_value) {
                    requests.push((
                        PrivilegeRequest::DeviceRequest(request),
                        origin("runArgs", Some(value)),
                    ));
                } else {
                    requests.push((
                        PrivilegeRequest::RunArg(value.into()),
                        origin("runArgs", Some(value)),
                    ));
                }
                index += consumed;
            } else {
                requests.push((
                    PrivilegeRequest::RunArg(value.into()),
                    origin("runArgs", Some(value)),
                ));
                index += 1;
            }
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

fn valid_merged_field(key: &str, value: &Value) -> bool {
    if matches!(key, "capAdd" | "securityOpt" | "entrypoint" | "entrypoints") && value.is_string() {
        return true;
    }
    let Some(items) = value.as_array() else {
        return false;
    };
    items.iter().all(|item| match key {
        "mounts" => item.is_string() || item.is_object(),
        _ => item.is_string(),
    })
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
    // Docker-compatible engines report these fields in inspect responses.
    // Privilege-bearing fields must be present so an incomplete capture cannot
    // be mistaken for a safe default. Init is nullable on supported engines.
    for key in [
        "Privileged",
        "CapAdd",
        "SecurityOpt",
        "Devices",
        "DeviceRequests",
        "DeviceCgroupRules",
        "PidMode",
        "IpcMode",
        "NetworkMode",
        "UsernsMode",
        "UTSMode",
    ] {
        if host.get(key).is_none() {
            return Err(PrivilegeParseError::InvalidInspect);
        }
    }
    if host.get("Init").is_none() {
        return Err(PrivilegeParseError::InvalidInspect);
    }
    if !host.get("Privileged").is_some_and(Value::is_boolean) {
        return Err(PrivilegeParseError::InvalidInspect);
    }
    for key in ["PidMode", "IpcMode", "NetworkMode", "UsernsMode", "UTSMode"] {
        if !host.get(key).is_some_and(Value::is_string) {
            return Err(PrivilegeParseError::InvalidInspect);
        }
    }
    if !inspect.get("Mounts").is_some_and(Value::is_array) {
        return Err(PrivilegeParseError::InvalidInspect);
    }
    for key in ["Privileged", "Init"] {
        if host
            .get(key)
            .is_some_and(|value| !value.is_null() && !value.is_boolean())
        {
            return Err(PrivilegeParseError::InvalidInspect);
        }
    }
    for key in [
        "CapAdd",
        "SecurityOpt",
        "DeviceRequests",
        "DeviceCgroupRules",
    ] {
        if host.get(key).is_some_and(|value| {
            !value.is_null()
                && !value.as_array().is_some_and(|items| match key {
                    "DeviceRequests" => items.iter().all(Value::is_object),
                    _ => items.iter().all(Value::is_string),
                })
        }) {
            return Err(PrivilegeParseError::InvalidInspect);
        }
    }
    if host.get("Devices").is_some_and(|value| {
        !value.is_null()
            && !value.as_array().is_some_and(|devices| {
                devices.iter().all(|device| {
                    device.is_object()
                        && device
                            .get("PathOnHost")
                            .or_else(|| device.get("DevicePath"))
                            .is_some_and(Value::is_string)
                })
            })
    }) {
        return Err(PrivilegeParseError::InvalidInspect);
    }
    if inspect.get("Mounts").is_some_and(|value| {
        !value.is_null()
            && !value.as_array().is_some_and(|mounts| {
                mounts.iter().all(|mount| {
                    mount.is_object()
                        && mount.get("Source").is_some_and(|source| source.is_string())
                })
            })
    }) {
        return Err(PrivilegeParseError::InvalidInspect);
    }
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
            requests.push(PrivilegeRequest::DeviceRequest(inspect_gpu_request(
                device_request,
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

fn inspect_gpu_request(request: &Value) -> GpuDeviceRequest {
    GpuDeviceRequest {
        driver: request
            .get("Driver")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into(),
        device_ids: request
            .get("DeviceIDs")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        count: request.get("Count").and_then(Value::as_i64).unwrap_or(0),
        capabilities: request
            .get("Capabilities")
            .and_then(Value::as_array)
            .map(|sets| {
                sets.iter()
                    .map(|set| {
                        set.as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default(),
        options: request
            .get("Options")
            .and_then(Value::as_object)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.into()))
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Parse the single CSV record accepted by Docker's `--gpus` option.
fn parse_gpu_request(value: &str) -> Option<GpuDeviceRequest> {
    let fields = parse_csv_record(value)?;
    let mut driver = String::new();
    let mut device_ids = Vec::new();
    let mut count = None;
    let mut capabilities = None;
    let mut options = BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    for field in fields {
        let (key, raw, has_value) = match field.split_once('=') {
            Some((key, raw)) => (key, raw, true),
            None => (field.as_str(), "", false),
        };
        if !seen.insert(key.to_owned()) {
            return None;
        }
        match key {
            "driver" if has_value => driver = raw.into(),
            "device" if has_value => {
                device_ids = raw.split(',').map(str::to_owned).collect();
            }
            "count" if has_value => count = Some(parse_gpu_count(raw)?),
            "capabilities" if has_value => {
                let mut required: Vec<String> = raw.split(',').map(str::to_owned).collect();
                required.push("gpu".into());
                capabilities = Some(vec![required]);
            }
            "options" if has_value => {
                for option in parse_csv_record(raw)? {
                    let (key, value) = option.split_once('=')?;
                    options.insert(key.to_owned(), value.to_owned());
                }
            }
            value if !has_value => count = Some(parse_gpu_count(value)?),
            _ => return None,
        }
    }
    let count = count.unwrap_or(if device_ids.is_empty() { 1 } else { 0 });
    Some(GpuDeviceRequest {
        driver,
        device_ids,
        count,
        capabilities: capabilities.unwrap_or_else(|| vec![vec!["gpu".into()]]),
        options,
    })
}

fn parse_gpu_count(value: &str) -> Option<i64> {
    if value == "all" {
        Some(-1)
    } else {
        value.parse().ok()
    }
}

fn parse_csv_record(value: &str) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut chars = value.chars().peekable();
    let mut quoted = false;
    let mut closed_quote = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            '"' if !quoted && field.is_empty() && !closed_quote => quoted = true,
            '"' if quoted => {
                quoted = false;
                closed_quote = true;
            }
            ',' if !quoted => {
                fields.push(std::mem::take(&mut field));
                closed_quote = false;
            }
            _ if closed_quote => return None,
            _ => field.push(ch),
        }
    }
    if quoted {
        return None;
    }
    fields.push(field);
    Some(fields)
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
    fn inspect_malformed_privilege_field_fails_closed() {
        for inspect in [
            json!([{
                "Id": "0123456789abcdef",
                "HostConfig": { "Privileged": "true" },
                "Mounts": []
            }]),
            json!([{
                "Id": "0123456789abcdef",
                "HostConfig": { "Devices": [{}] },
                "Mounts": []
            }]),
        ] {
            assert_eq!(
                requests_from_inspect(&inspect, &[]),
                Err(PrivilegeParseError::InvalidInspect)
            );
        }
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
    fn malformed_privilege_field_fails_closed() {
        let merged = json!({ "mergedConfiguration": { "capAdd": 123 } });
        assert_eq!(
            requests_from_merged(&merged, &[]),
            Err(PrivilegeParseError::InvalidMergedConfiguration)
        );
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
    fn pinned_cli_070_read_configuration_golden_refuses_feature_privileges() {
        let merged: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/devcontainer/cli/0.70.0/read-configuration.json"
        ))
        .unwrap();
        let requests = requests_from_merged(&merged, &[]).unwrap();
        assert!(requests.contains(&(
            PrivilegeRequest::Privileged,
            RequestOrigin::Feature("merged metadata".into())
        )));
        assert!(requests.contains(&(
            PrivilegeRequest::CapAdd("SYS_PTRACE".into()),
            RequestOrigin::Feature("merged metadata".into())
        )));
        assert!(requests.contains(&(
            PrivilegeRequest::Init,
            RequestOrigin::Feature("merged metadata".into())
        )));
        assert!(requests.contains(&(
            PrivilegeRequest::RunArg("--unsupported-option".into()),
            RequestOrigin::Feature("merged metadata".into())
        )));
        let requests: Vec<_> = requests
            .iter()
            .map(|(request, _)| request.clone())
            .collect();
        assert_eq!(compare(&requests, &[]), PrivilegeVerdict::Refused);
        assert_eq!(
            compare(&[PrivilegeRequest::Init], &[]),
            PrivilegeVerdict::Allowed
        );
    }

    #[test]
    fn inspect_array_output_is_parsed_and_malformed_is_error() {
        let inspect = json!([{ "HostConfig": { "Privileged": true, "CapAdd": [], "SecurityOpt": [], "Devices": [], "DeviceRequests": [], "DeviceCgroupRules": [], "Init": null, "PidMode": "", "IpcMode": "private", "NetworkMode": "bridge", "UsernsMode": "", "UTSMode": "" }, "Mounts": [] }]);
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
    fn inspect_rejects_missing_security_fields_even_for_matching_identity() {
        let incomplete = json!([{"Id":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "HostConfig": {}, "Mounts": []}]);
        assert_eq!(
            requests_from_inspect(&incomplete, &[]),
            Err(PrivilegeParseError::InvalidInspect)
        );
    }

    #[test]
    fn inspect_privileged_and_device_requests_are_refused() {
        let inspect = json!({ "HostConfig": {
            "Privileged": true, "CapAdd": [], "SecurityOpt": [],
            "Devices": [{ "PathOnHost": "/dev/kvm" }],
            "DeviceRequests": [], "DeviceCgroupRules": [], "Init": null, "PidMode": "", "IpcMode": "private", "NetworkMode": "bridge", "UsernsMode": "", "UTSMode": ""
        }, "Mounts": [] });
        let requests = requests_from_inspect(&inspect, &[]).unwrap();
        assert!(requests.contains(&PrivilegeRequest::Privileged));
        assert!(requests.contains(&PrivilegeRequest::Device("/dev/kvm".into())));
        assert_eq!(compare(&requests, &[]), PrivilegeVerdict::Refused);
    }

    #[test]
    fn inspect_host_namespaces_and_device_requests_are_refused() {
        let inspect = json!({ "HostConfig": {
            "Privileged": false, "CapAdd": [], "SecurityOpt": [], "Devices": [], "Init": null,
            "PidMode": "host",
            "IpcMode": "host",
            "NetworkMode": "host",
            "UsernsMode": "host",
            "UTSMode": "host",
            "DeviceRequests": [{ "Driver": "nvidia", "Count": -1, "Capabilities": [["gpu"]] }],
            "DeviceCgroupRules": ["c 189:* rmw"]
        }, "Mounts": [] });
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
                .any(|r| matches!(r, PrivilegeRequest::DeviceRequest(_)))
        );
        for request in &requests {
            assert_eq!(
                compare(std::slice::from_ref(request), &[]),
                PrivilegeVerdict::Refused
            );
        }
    }

    #[test]
    fn inspected_gpu_requests_match_csv_grants_and_preserve_driver_and_devices() {
        let inspect = json!({"HostConfig": {"Privileged": false, "CapAdd": [], "SecurityOpt": [], "Devices": [], "DeviceCgroupRules": [], "Init": null, "PidMode": "", "IpcMode": "private", "NetworkMode": "bridge", "UsernsMode": "", "UTSMode": "", "DeviceRequests": [{
            "Driver": "nvidia",
            "DeviceIDs": ["GPU-0", "GPU-1"],
            "Count": 0,
            "Capabilities": [["gpu"]],
            "Options": {}
        }]}, "Mounts": []});
        let requests = requests_from_inspect(&inspect, &[]).unwrap();
        let merged_grant = |value: &str| {
            let merged = json!({
                "configuration": { "runArgs": [value] },
                "mergedConfiguration": { "runArgs": [value] }
            });
            requests_from_merged(&merged, &[]).unwrap().remove(0).0
        };
        let exact_grant = merged_grant("--gpus=driver=nvidia,\"device=GPU-0,GPU-1\"");
        assert_eq!(requests, vec![exact_grant.clone()]);
        assert_eq!(
            compare(&requests, &[exact_grant]),
            PrivilegeVerdict::Allowed
        );

        let automatic_driver = json!({"HostConfig": {"Privileged": false, "CapAdd": [], "SecurityOpt": [], "Devices": [], "DeviceCgroupRules": [], "Init": null, "PidMode": "", "IpcMode": "private", "NetworkMode": "bridge", "UsernsMode": "", "UTSMode": "", "DeviceRequests": [{
            "Driver": "",
            "DeviceIDs": ["GPU-0", "GPU-1"],
            "Count": 0,
            "Capabilities": [["gpu"]],
            "Options": {}
        }]}, "Mounts": []});
        let changed_driver = requests_from_inspect(&automatic_driver, &[]).unwrap();
        assert_eq!(
            compare(&changed_driver, &requests),
            PrivilegeVerdict::Refused
        );

        let changed_devices = merged_grant("--gpus=driver=nvidia,\"device=GPU-0,GPU-2\"");
        assert_eq!(
            compare(&requests, &[changed_devices]),
            PrivilegeVerdict::Refused
        );
    }

    #[test]
    fn inspect_default_namespace_modes_are_not_requests() {
        let inspect = json!({ "HostConfig": {
            "Privileged": false, "CapAdd": [], "SecurityOpt": [], "Devices": [], "Init": null,
            "PidMode": "",
            "IpcMode": "private",
            "NetworkMode": "bridge",
            "UsernsMode": "",
            "DeviceRequests": null,
            "DeviceCgroupRules": null
        }, "Mounts": [] });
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
