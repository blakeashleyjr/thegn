//! OpenAPI 3.1 projection of the registered control API.
//!
//! Callers provide the 2020-12 schemars output for the registered wire types.
use serde_json::{Map, Value, json};
use thegn_core::capability::{lookup, scope_of};

use super::route_docs::{OPEN_NOTES, stability};
use super::route_types::{PUBLIC_ROUTES, route_types_for};
use super::routes::{API_CALLS, ROUTES};

/// Registered wire schemas and their referenced definitions.
#[derive(Debug, Clone)]
pub struct OpenApiInputs {
    /// Type name to schema returned by `subschema_for`.
    pub types: Map<String, Value>,
    /// Definitions returned by the 2020-12 generator.
    pub definitions: Map<String, Value>,
}

/// Render the control API as an OpenAPI 3.1 document.
pub fn render_openapi(inputs: &OpenApiInputs) -> Value {
    let mut schemas = inputs.definitions.clone();
    for (name, schema) in &inputs.types {
        if schema.get("$ref").is_none() {
            schemas.insert(name.clone(), schema.clone());
        }
    }
    let mut paths = Map::new();
    let mut entries = Vec::new();
    for (cap, method, path) in API_CALLS {
        entries.push(((*path).to_owned(), (*method).to_owned(), (*cap).to_owned()));
        if *cap == "events.subscribe" {
            entries.push((
                "/v1/events/sse".to_owned(),
                "SSE".to_owned(),
                (*cap).to_owned(),
            ));
        }
    }
    for route in ROUTES.iter().filter(|route| route.caps.is_empty()) {
        let (method, _, _) = OPEN_NOTES
            .iter()
            .find(|(_, path, _)| *path == route.path)
            .unwrap_or_else(|| {
                panic!("unauthenticated route {} has no OPEN_NOTES row", route.path)
            });
        entries.push((route.path.to_owned(), (*method).to_owned(), String::new()));
    }
    entries.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    for (path, method, cap) in entries {
        let (request, response) = if cap.is_empty() {
            PUBLIC_ROUTES
                .iter()
                .find(|(m, p, _, _)| *m == method && *p == path)
                .map(|(_, _, req, res)| (*req, *res))
                .unwrap_or_else(|| panic!("open route {method} {path} missing PUBLIC_ROUTES row"))
        } else {
            route_types_for(&cap).unwrap_or_else(|| panic!("ROUTE_TYPES missing {cap}"))
        };
        let mut op = operation(&cap, &method, &path, request, response, &schemas, inputs);
        if path == "/v1/events/sse" {
            op["operationId"] = json!("events_subscribe_sse");
            op["responses"] = json!({"200": {"description": "OK", "content": {"text/event-stream": {"schema": {"type": "string"}}}}});
            op["responses"]["default"] = json!({"$ref": "#/components/responses/Error"});
        }
        let method_key = if method == "WS" || method == "SSE" {
            "get".to_owned()
        } else {
            method.to_ascii_lowercase()
        };
        let path_item = paths
            .entry(path)
            .or_insert_with(|| Value::Object(Map::new()));
        path_item[method_key.as_str()] = op;
    }
    json!({
        "openapi": "3.1.0",
        "info": {"title": "thegn control API", "version": "1"},
        "jsonSchemaDialect": "https://json-schema.org/draft/2020-12/schema",
        "security": [{"bearerAuth": []}],
        "paths": paths,
        "components": {
            "securitySchemes": {
                "bearerAuth": {"type": "http", "scheme": "bearer", "description": "Paired-device or control token (Authorization: Bearer …)"},
                "wsTicket": {"type": "apiKey", "in": "header", "name": "Sec-WebSocket-Protocol", "description": "Browser WebSocket ticket from POST /v1/auth/ws-ticket: `thegn.v1, thegn.ticket.<ticket>`"}
            },
            "schemas": schemas,
            "responses": {"Error": {"description": "Control error envelope", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/ErrorBody"}}}}}
        }
    })
}

pub fn operation_id(cap: &str) -> String {
    cap.replace('.', "_")
}

fn operation(
    cap: &str,
    method: &str,
    path: &str,
    request: &str,
    response: &str,
    schemas: &Map<String, Value>,
    inputs: &OpenApiInputs,
) -> Value {
    let open = cap.is_empty();
    let ws = method == "WS";
    let mut parameters = path_parameters(path);
    let mut client_message = None;
    if !open
        && matches!(method, "GET" | "DELETE" | "WS" | "SSE")
        && request != "—"
        && let Some(schema) = schemas.get(request).or_else(|| {
            inputs.types.get(request).and_then(|ty| {
                ty.get("$ref")
                    .and_then(Value::as_str)
                    .and_then(|reference| reference.strip_prefix("#/components/schemas/"))
                    .and_then(|name| schemas.get(name))
            })
        })
    {
        if ws {
            client_message = Some(json!({"$ref": format!("#/components/schemas/{request}")}));
        } else if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            let required = schema.get("required").and_then(Value::as_array);
            // serde_json's map order depends on the `preserve_order` feature,
            // which another crate in the build can turn on. `parameters` is an
            // array, so sort by name to keep the document the same either way.
            let mut properties: Vec<_> = properties.iter().collect();
            properties.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (name, prop) in properties {
                parameters.push(json!({"name": name, "in": "query", "required": required.is_some_and(|r| r.iter().any(|v| v.as_str() == Some(name.as_str()))), "schema": prop}));
            }
        } else {
            panic!("query-string route {method} {path} request schema {request} has no properties");
        }
    } else if !open && matches!(method, "GET" | "DELETE" | "WS" | "SSE") && request != "—" {
        panic!("query-string route {method} {path} has unresolved request schema {request}");
    }
    let responses = if ws {
        json!({"101": {"description": "Switching Protocols (WebSocket stream)"}})
    } else if open && path == "/pair" {
        json!({"200": {"description": "OK", "content": {"text/html": {"schema": {"type": "string"}}}}})
    } else if response == "—" {
        json!({"200": {"description": "OK"}})
    } else if response.starts_with('{') {
        json!({"200": {"description": "OK", "content": {"application/json": {"schema": {"type": "object", "description": response}}}}})
    } else {
        json!({"200": {"description": "OK", "content": {"application/json": {"schema": {"$ref": format!("#/components/schemas/{response}")}}}}})
    };
    let mut out = json!({"operationId": if open { path.trim_start_matches('/').replace('/', "_") } else { operation_id(cap) }, "parameters": parameters, "responses": responses});
    if let Some(message) = client_message {
        out["x-thegn-client-message"] = message;
    }
    if open {
        let summary = OPEN_NOTES
            .iter()
            .find(|(_, p, _)| *p == path)
            .map(|(_, _, note)| *note)
            .unwrap_or("");
        out["summary"] = json!(summary);
        out["security"] = json!([]);
        if path == "/v1/pair" {
            out["responses"]["default"] = json!({"$ref": "#/components/responses/Error"});
        }
    } else if let Some(capability) = lookup(cap) {
        out["summary"] = json!(capability.summary);
        out["tags"] = json!([cap.split('.').next().unwrap_or(cap)]);
        out["x-thegn-capability"] = json!(cap);
        out["x-thegn-scope"] = json!(scope_of(capability).as_str());
        out["x-thegn-stability"] = json!(stability(cap));
        if capability.deprecated.is_some() {
            out["deprecated"] = json!(true);
        }
        if ws {
            out["x-thegn-transport"] = json!("websocket");
            out["security"] = json!([{"bearerAuth": []}, {"wsTicket": []}]);
        }
        out["responses"]["default"] = json!({"$ref": "#/components/responses/Error"});
    }
    if !open && !ws && method == "POST" && request != "—" {
        let schema = if schemas.contains_key(request) {
            json!({"$ref": format!("#/components/schemas/{request}")})
        } else {
            json!({"type": "object", "description": request})
        };
        out["requestBody"] =
            json!({"required": true, "content": {"application/json": {"schema": schema}}});
    }
    if open && path == "/v1/pair" && request != "—" {
        out["requestBody"] = json!({"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/PairBody"}}}});
    }
    out
}

fn path_parameters(path: &str) -> Vec<Value> {
    let mut params = Vec::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('}') else { break };
        params.push(json!({"name": &rest[..end], "in": "path", "required": true, "schema": {"type": "string"}}));
        rest = &rest[end + 1..];
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_id_replaces_dots() {
        assert_eq!(operation_id("sessions.open"), "sessions_open");
    }

    #[test]
    fn path_params_are_extracted() {
        assert_eq!(
            path_parameters("/v1/sessions/{s}/layout/apply"),
            vec![json!({"name":"s","in":"path","required":true,"schema":{"type":"string"}})]
        );
    }

    #[test]
    fn ws_routes_get_websocket_transport_and_ticket_auth() {
        let inputs = OpenApiInputs {
            types: Map::new(),
            definitions: Map::new(),
        };
        let op = operation(
            "sessions.attach",
            "WS",
            "/v1/sessions/{s}/attach",
            "—",
            "{stream}",
            &Map::new(),
            &inputs,
        );
        assert_eq!(op["x-thegn-transport"], "websocket");
        assert_eq!(
            op["security"],
            json!([{"bearerAuth": []}, {"wsTicket": []}])
        );
        assert!(op["responses"].get("101").is_some());
    }

    #[test]
    #[should_panic(expected = "has unresolved request schema MissingQuery")]
    fn unresolved_query_schema_panics() {
        let inputs = OpenApiInputs {
            types: Map::new(),
            definitions: Map::new(),
        };
        operation(
            "example.query",
            "GET",
            "/v1/example",
            "MissingQuery",
            "ExampleReply",
            &Map::new(),
            &inputs,
        );
    }
}
