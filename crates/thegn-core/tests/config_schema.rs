//! `docs/api/config-v1.json` is the published `config.toml` schema. It must
//! match the schema generated from `Config`; after a config change, regenerate
//! and review it:
//!
//! ```sh
//! THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-core --test config_schema
//! ```

use thegn_core::config_schema::{PUBLISHED_URL, published};

fn repo_file(path: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

#[test]
fn published_schema_matches_the_committed_snapshot() {
    let path = repo_file("docs/api/config-v1.json");
    let schema = published();
    if std::env::var_os("THEGN_UPDATE_SNAPSHOTS").is_some() {
        let mut text = serde_json::to_string_pretty(&schema).expect("render schema");
        text.push('\n');
        std::fs::write(&path, text).expect("write snapshot");
        return;
    }
    let committed = std::fs::read_to_string(&path).expect("read docs/api/config-v1.json");
    let committed: serde_json::Value =
        serde_json::from_str(&committed).expect("parse docs/api/config-v1.json");
    // Not `assert_eq!`: a failure would print both half-megabyte documents.
    assert!(
        committed == schema,
        "the config schema drifted from docs/api/config-v1.json; regenerate it with \
         THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-core --test config_schema"
    );
}

#[test]
fn example_and_starter_point_editors_at_the_published_schema() {
    assert!(PUBLISHED_URL.ends_with("/docs/api/config-v1.json"));
    let directive = format!("#:schema {PUBLISHED_URL}");
    for file in ["config/config.toml.example", "config/starter.toml"] {
        let body = std::fs::read_to_string(repo_file(file)).expect(file);
        // Taplo reads directives only from the leading comment block.
        assert!(
            body.lines()
                .take_while(|line| line.starts_with('#'))
                .any(|line| line == directive),
            "{file}: missing `{directive}` in its header comment"
        );
    }
}
