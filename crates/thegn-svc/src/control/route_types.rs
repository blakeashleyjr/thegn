//! Request/response type per control capability: the data source for the
//! route reference's Request/Response columns (THE-192).

macro_rules! route_types {
    ($($name:ident [$($param:ident)*] $method:ident $cap:literal $path:literal,
        $req:ty => $req_cell:literal, $reply:ty => $reply_cell:literal;)*) => {
        /// (capability id, request, response). A cell is a wire type name that
        /// exists in docs/api/control-v1.json (`types` or `definitions`), an
        /// inline JSON shape starting with `{` (ad-hoc replies, or a Rust type
        /// the wire snapshot does not pin), or `—` (none). For query-string
        /// routes the request cell names the query type. The cells are edited
        /// in [`thegn_core::control_routes`], which `thegn-client` shares.
        pub static ROUTE_TYPES: &[(&str, &str, &str)] =
            &[$(($cap, $req_cell, $reply_cell)),*];
    };
}

thegn_core::for_each_control_route!(route_types);

/// Routes that sit outside the capability catalog (THE-3969): `(method, path,
/// request, response)`. `/v1/events/sse` is a second path of the
/// `events.subscribe` capability, so it has no `API_CALLS` row of its own.
/// Cells follow the same rules as [`ROUTE_TYPES`]; the pairing HTML page and
/// the event stream have no JSON body, so they are `—`. `/health` replies
/// with `{"ok": true}`.
pub static PUBLIC_ROUTES: &[(&str, &str, &str, &str)] = &[
    ("GET", "/health", "—", "{ok}"),
    ("GET", "/pair", "—", "—"),
    ("POST", "/v1/pair", "PairBody", "PairReply"),
    ("GET", "/v1/events/sse", "EventsQuery", "—"),
];

/// Render one request/reply cell for the committed schema: `null` for `—`,
/// `{"inline": shape}` for an inline JSON shape, otherwise a `$ref` into the
/// snapshot's `types` (preferred) or `definitions`. `None` when a named type
/// is in neither map.
pub fn cell_schema(
    cell: &str,
    types: &serde_json::Map<String, serde_json::Value>,
    definitions: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    if cell == "—" {
        return Some(serde_json::Value::Null);
    }
    if cell.starts_with('{') {
        return Some(serde_json::json!({ "inline": cell }));
    }
    let section = if types.contains_key(cell) {
        "types"
    } else if definitions.contains_key(cell) {
        "definitions"
    } else {
        return None;
    };
    Some(serde_json::json!({ "$ref": format!("#/{section}/{cell}") }))
}

/// How many [`ROUTE_TYPES`] cells are inline `{...}` shapes rather than a
/// named wire type.
pub fn inline_shape_count() -> usize {
    ROUTE_TYPES
        .iter()
        .flat_map(|(_, req, resp)| [req, resp])
        .filter(|cell| cell.starts_with('{'))
        .count()
}

/// The `(request, response)` cells for a capability, if it has a row.
pub fn route_types_for(cap: &str) -> Option<(&'static str, &'static str)> {
    ROUTE_TYPES
        .iter()
        .find(|(c, _, _)| *c == cap)
        .map(|(_, req, resp)| (*req, *resp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::routes::API_CALLS;
    use std::collections::BTreeSet;

    fn wire_type_names() -> BTreeSet<String> {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/api/control-v1.json");
        let text = std::fs::read_to_string(&path).expect("read control-v1.json");
        let doc: serde_json::Value = serde_json::from_str(&text).expect("parse control-v1.json");
        let mut names = BTreeSet::new();
        for key in ["types", "definitions"] {
            if let Some(map) = doc.get(key).and_then(|v| v.as_object()) {
                names.extend(map.keys().cloned());
            }
        }
        names
    }

    #[test]
    fn route_types_cover_every_api_call_exactly_once() {
        let mut have: Vec<&str> = ROUTE_TYPES.iter().map(|(c, _, _)| *c).collect();
        have.sort_unstable();
        let mut want: Vec<&str> = API_CALLS.iter().map(|(c, _, _)| *c).collect();
        want.sort_unstable();
        let missing: Vec<&&str> = want.iter().filter(|c| !have.contains(c)).collect();
        let extra: Vec<&&str> = have.iter().filter(|c| !want.contains(c)).collect();
        assert_eq!(
            have, want,
            "ROUTE_TYPES must have exactly one row per API_CALLS capability; missing {missing:?}, extra/duplicate {extra:?}"
        );
    }

    #[test]
    fn route_type_names_resolve_in_the_wire_snapshot() {
        let names = wire_type_names();
        for (cap, req, resp) in ROUTE_TYPES {
            for cell in [req, resp] {
                if *cell == "—" || cell.starts_with('{') {
                    continue;
                }
                assert!(
                    names.contains(*cell),
                    "{cap}: `{cell}` is not a type in docs/api/control-v1.json"
                );
            }
        }
    }

    #[test]
    fn route_type_inline_shapes_are_balanced() {
        for (cap, req, resp) in ROUTE_TYPES {
            for cell in [req, resp] {
                if !cell.starts_with('{') {
                    continue;
                }
                let count = |c: char| cell.chars().filter(|x| *x == c).count();
                assert_eq!(count('{'), count('}'), "{cap}: unbalanced braces in {cell}");
                assert_eq!(
                    count('['),
                    count(']'),
                    "{cap}: unbalanced brackets in {cell}"
                );
                assert!(
                    !cell.contains('`') && !cell.contains('|'),
                    "{cap}: {cell} would break a Markdown table cell"
                );
            }
        }
    }

    /// Shrink-only ratchet (THE-3969): replacing an inline shape with a named
    /// wire type lowers the count, so lower this pin in the same change. A new
    /// inline string raises the count and fails the test: add a DTO instead.
    const INLINE_SHAPE_PIN: usize = 56;

    #[test]
    fn inline_shape_count_is_pinned_and_shrink_only() {
        let count = inline_shape_count();
        assert!(
            count <= INLINE_SHAPE_PIN,
            "ROUTE_TYPES has {count} inline shapes, pin is {INLINE_SHAPE_PIN}: \
             add a named DTO to the wire snapshot instead of a new inline string"
        );
        assert_eq!(
            count, INLINE_SHAPE_PIN,
            "inline shapes shrank to {count}: lower INLINE_SHAPE_PIN to match; never raise it"
        );
    }

    #[test]
    fn cell_schema_renders_null_inline_and_refs() {
        let mut types = serde_json::Map::new();
        types.insert("A".to_owned(), serde_json::json!({}));
        let mut defs = serde_json::Map::new();
        defs.insert("B".to_owned(), serde_json::json!({}));
        assert_eq!(
            cell_schema("—", &types, &defs),
            Some(serde_json::Value::Null)
        );
        assert_eq!(
            cell_schema("{x}", &types, &defs),
            Some(serde_json::json!({ "inline": "{x}" }))
        );
        assert_eq!(
            cell_schema("A", &types, &defs),
            Some(serde_json::json!({ "$ref": "#/types/A" }))
        );
        assert_eq!(
            cell_schema("B", &types, &defs),
            Some(serde_json::json!({ "$ref": "#/definitions/B" }))
        );
        assert_eq!(cell_schema("C", &types, &defs), None);
    }

    #[test]
    fn route_types_for_looks_up_by_capability() {
        assert!(matches!(
            route_types_for("git.commit"),
            Some(("CommitBody", _))
        ));
        assert_eq!(route_types_for("nope.nope"), None);
    }
}
