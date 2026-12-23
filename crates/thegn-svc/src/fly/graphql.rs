//! Fly.io **GraphQL** request/response shaping — **pure** functions only, for the
//! one capability the Machines REST API does not cover: allocating a public
//! **dedicated IPv4** to an app so thegn can reach the machine's sshd over the
//! Fly proxy (the CLI-free equivalent of `fly ips allocate-v4`).
//!
//! ⚠ **This is Fly's GraphQL API** (`https://api.fly.io/graphql`); Fly documents
//! it as less stable than the Machines REST API. thegn only reaches for it
//! because IP allocation is absent from Machines REST. The shaping here is
//! unit-tested; the live calls are exercised by `fly_live`.

use anyhow::{Result, anyhow};

pub const DEFAULT_GRAPHQL_URL: &str = "https://api.fly.io/graphql";

/// Whether `address` is a dotted-quad IPv4 literal (never a hostname, option
/// text, or IPv6 address). Remote, cached, and persisted addresses are all
/// validated through this predicate before they can reach SSH or a ledger.
pub(crate) fn is_ipv4_literal(address: &str) -> bool {
    address.parse::<std::net::Ipv4Addr>().is_ok()
}

/// A GraphQL request body (`{ query, variables }`).
pub fn request(query: &str, variables: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "query": query, "variables": variables })
}

/// Extract `data`, surfacing a safe diagnostic for GraphQL errors (GraphQL
/// returns 200 with an `errors` array on failure).
pub fn data(resp: &serde_json::Value) -> Result<&serde_json::Value> {
    if let Some(errs) = resp.get("errors").and_then(|e| e.as_array())
        && !errs.is_empty()
    {
        // GraphQL messages can reflect credentials or control characters.
        // Keep only safe structural information in errors propagated to users.
        return Err(anyhow!(
            "fly graphql response contained {} error(s)",
            errs.len()
        ));
    }
    resp.get("data")
        .ok_or_else(|| anyhow!("fly graphql: no data in response"))
}

const APP_IPS_QUERY: &str = "\
query($name: String!) {\n\
  app(name: $name) { ipAddresses { nodes { address type } } }\n\
}";

/// Query an app's IP addresses (to reuse an existing v4 on re-create instead of
/// allocating a second one).
pub fn app_ips_query(app: &str) -> serde_json::Value {
    request(APP_IPS_QUERY, serde_json::json!({ "name": app }))
}

/// The first dedicated-IPv4 (`type == "v4"`) already on the app, if any.
///
/// A GraphQL `errors` response or malformed address list is an `Err`, never
/// "no IPv4": the caller allocates a new billed address on `Ok(None)`.
pub fn parse_app_ipv4(resp: &serde_json::Value) -> Result<Option<String>> {
    let nodes = data(resp)?
        .pointer("/app/ipAddresses/nodes")
        .and_then(|nodes| nodes.as_array())
        .ok_or_else(|| anyhow!("fly graphql: malformed app IPv4 address list"))?;
    let mut malformed_row = false;
    for node in nodes {
        let Some(kind) = node.get("type").and_then(|kind| kind.as_str()) else {
            malformed_row = true;
            continue;
        };
        let Some(address) = node
            .get("address")
            .and_then(|address| address.as_str())
            .filter(|address| !address.is_empty())
        else {
            malformed_row = true;
            continue;
        };
        if kind == "v4" {
            if is_ipv4_literal(address) {
                return Ok(Some(address.to_string()));
            }
            malformed_row = true;
        }
    }
    if malformed_row {
        return Err(anyhow!("fly graphql: malformed app IPv4 address row"));
    }
    Ok(None)
}

const ALLOCATE_IPV4_MUTATION: &str = "\
mutation($input: AllocateIPAddressInput!) {\n\
  allocateIpAddress(input: $input) { ipAddress { id address type } }\n\
}";

/// Allocate a dedicated public IPv4 to `app` (`appId` is the app name in Fly's
/// GraphQL). Billed ~$2/mo, prorated hourly, released when the app is deleted.
pub fn allocate_ipv4(app: &str) -> serde_json::Value {
    request(
        ALLOCATE_IPV4_MUTATION,
        serde_json::json!({ "input": { "appId": app, "type": "v4" } }),
    )
}

/// The allocated IPv4 address from an `allocateIpAddress` response.
pub fn parse_allocated_ipv4(resp: &serde_json::Value) -> Result<String> {
    data(resp)?
        .pointer("/allocateIpAddress/ipAddress/address")
        .and_then(|a| a.as_str())
        .filter(|s| is_ipv4_literal(s))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("fly graphql: no allocated IPv4 in response"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_surfaces_graphql_errors() {
        let ok = serde_json::json!({ "data": { "x": 1 } });
        assert_eq!(data(&ok).unwrap(), &serde_json::json!({ "x": 1 }));
        let err = serde_json::json!({ "errors": [ { "message": "nope" } ] });
        assert_eq!(
            data(&err).unwrap_err().to_string(),
            "fly graphql response contained 1 error(s)"
        );
    }

    #[test]
    fn graphql_error_diagnostic_does_not_echo_remote_text() {
        let canary = "credential-canary\u{1b}[31m\r\n";
        let err = serde_json::json!({ "errors": [{ "message": canary }] });
        let rendered = data(&err).unwrap_err().to_string();
        assert!(!rendered.contains("credential-canary"), "{rendered:?}");
        assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
        assert!(!rendered.contains('\r'), "{rendered:?}");
        assert!(!rendered.contains('\n'), "{rendered:?}");
    }

    #[test]
    fn app_ips_query_and_parse_picks_v4() {
        let req = app_ips_query("tg-app");
        assert!(req["query"].as_str().unwrap().contains("ipAddresses"));
        assert_eq!(req["variables"]["name"], "tg-app");
        let resp = serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [
            { "address": "2a09:8280::1", "type": "v6" },
            { "address": "137.66.60.73", "type": "v4" }
        ]}}}});
        assert_eq!(
            parse_app_ipv4(&resp).unwrap().as_deref(),
            Some("137.66.60.73")
        );
        // No v4 present ⇒ None (caller allocates one).
        let none = serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [] } } } });
        assert!(parse_app_ipv4(&none).unwrap().is_none());
        for malformed in [
            serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": null } } } }),
            serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": {} } } } }),
            serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [{}] } } } }),
            serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [
                { "type": "v4" }
            ] } } } }),
            serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [
                { "type": "v4", "address": "" }
            ] } } } }),
            serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [
                { "type": "v4", "address": "evil.example" }
            ] } } } }),
            serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [
                { "type": "v4", "address": "2a09:8280::1" }
            ] } } } }),
            serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [
                { "type": "v4", "address": "-oProxyCommand=evil" }
            ] } } } }),
        ] {
            assert!(parse_app_ipv4(&malformed).is_err(), "{malformed}");
        }
        let malformed_then_valid = serde_json::json!({ "data": { "app": { "ipAddresses": { "nodes": [
            { "type": "v4" },
            { "type": "v4", "address": "137.66.60.73" }
        ] } } } });
        assert_eq!(
            parse_app_ipv4(&malformed_then_valid).unwrap().as_deref(),
            Some("137.66.60.73")
        );
    }

    #[test]
    fn app_ipv4_query_errors_are_not_an_empty_address_list() {
        // An errored lookup must not read as "no v4", or the caller allocates
        // a second billed IPv4 for an app that may already have one.
        let err = serde_json::json!({ "data": null, "errors": [ { "message": "unauthorized" } ] });
        assert!(parse_app_ipv4(&err).is_err());
        assert!(parse_app_ipv4(&serde_json::json!({})).is_err());
    }

    #[test]
    fn allocate_ipv4_request_and_parse() {
        let req = allocate_ipv4("tg-app");
        assert!(req["query"].as_str().unwrap().contains("allocateIpAddress"));
        assert_eq!(req["variables"]["input"]["appId"], "tg-app");
        assert_eq!(req["variables"]["input"]["type"], "v4");
        let resp = serde_json::json!({ "data": { "allocateIpAddress": { "ipAddress": {
            "id": "ip_x", "address": "137.66.60.73", "type": "v4"
        }}}});
        assert_eq!(parse_allocated_ipv4(&resp).unwrap(), "137.66.60.73");
        assert!(parse_allocated_ipv4(&serde_json::json!({"data":{}})).is_err());
        for malformed in [
            serde_json::json!({ "data": { "allocateIpAddress": { "ipAddress": {
                "address": ""
            }}} }),
            serde_json::json!({ "data": { "allocateIpAddress": { "ipAddress": {
                "address": "evil.example"
            }}} }),
            serde_json::json!({ "data": { "allocateIpAddress": { "ipAddress": {
                "address": "2a09:8280::1"
            }}} }),
            serde_json::json!({ "data": { "allocateIpAddress": { "ipAddress": {
                "address": "-oProxyCommand=evil"
            }}} }),
        ] {
            assert!(parse_allocated_ipv4(&malformed).is_err(), "{malformed}");
        }
    }
}
