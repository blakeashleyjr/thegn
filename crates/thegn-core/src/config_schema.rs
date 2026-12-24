//! The published `config.toml` JSON schema: `thegn config schema` prints it and
//! `docs/api/config-v1.json` commits it for editors (`#:schema`).
//!
//! It is the schema generated from [`Config`] with two corrections that matter
//! only once the document leaves the process:
//!
//! - path defaults are spelled with `~`, because the generated ones embed the
//!   generating user's home directory;
//! - each `config_enum!` node lists its aliases in `enum`, because a generic
//!   validator does not read the `x-thegn-enum` marker and would reject a
//!   spelling the loader accepts.

use serde_json::Value;

use crate::config::Config;
use crate::config_validate::ENUM_MARKER;

/// Where the committed schema is served; the `#:schema` line of the example
/// and starter configs. Absolute, because those files are copied to the
/// user's config directory, where a relative path would not resolve.
pub const PUBLISHED_URL: &str =
    "https://raw.githubusercontent.com/blakeashleyjr/thegn/main/docs/api/config-v1.json";

/// Path defaults that `Config::default` resolves against the environment
/// (`HOME`, `THEGN_DIR`), with their documented spelling.
const PATH_DEFAULTS: &[(&str, &str)] = &[
    ("worktrees_dir", "~/.thegn/worktrees"),
    ("projects_dir", "~/code"),
];

/// Generate the published schema. The result does not depend on the
/// environment of the calling process.
pub fn published() -> Value {
    let mut schema = Value::from(
        schemars::generate::SchemaSettings::draft07()
            .into_generator()
            .into_root_schema_for::<Config>(),
    );
    for (key, default) in PATH_DEFAULTS {
        if let Some(slot) = schema.pointer_mut(&format!("/properties/{key}/default")) {
            *slot = Value::from(*default);
        }
    }
    accept_enum_aliases(&mut schema);
    schema
}

fn accept_enum_aliases(node: &mut Value) {
    match node {
        Value::Object(map) => {
            let aliases = map
                .get(ENUM_MARKER)
                .and_then(|marker| marker.get("aliases"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(accepted) = map.get_mut("enum").and_then(Value::as_array_mut) {
                for alias in aliases {
                    if !accepted.contains(&alias) {
                        accepted.push(alias);
                    }
                }
            }
            map.values_mut().for_each(accept_enum_aliases);
        }
        Value::Array(items) => items.iter_mut().for_each(accept_enum_aliases),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_nodes_accept_aliases_as_well_as_canonical_values() {
        let schema = published();
        // `""` is a declared alias of `off`, and the example config uses it.
        assert_eq!(
            schema["definitions"]["IsolationFloor"]["enum"],
            serde_json::json!([
                "off",
                "shared-kernel",
                "userspace-kernel",
                "guest-kernel",
                ""
            ])
        );
    }

    #[test]
    fn path_defaults_do_not_embed_the_environment() {
        let _env = crate::testenv::EnvGuard::set(&[
            ("HOME", "/schema-probe-home"),
            ("THEGN_DIR", "/schema-probe-dir"),
        ]);
        let schema = published();
        for (key, default) in PATH_DEFAULTS {
            assert_eq!(schema["properties"][*key]["default"], *default, "{key}");
        }
        assert!(!schema.to_string().contains("schema-probe"));
    }
}
