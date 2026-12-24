use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn rust_files(path: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

fn feature_registry(root: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(root.join("crates/thegn-proto/src/features.rs"))
        .expect("read feature registry")
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("pub const FEATURE_")?;
            let (name, value) = rest.split_once(": &str = \"")?;
            let value = value.split_once('"')?.0;
            Some((format!("FEATURE_{name}"), value.to_owned()))
        })
        .collect()
}

fn feature_literals(source: &str, registry: &BTreeMap<String, String>) -> BTreeSet<String> {
    let mut features: BTreeSet<String> = source
        .split('"')
        .skip(1)
        .step_by(2)
        .filter(|literal| literal.ends_with(".v1"))
        .map(str::to_owned)
        .collect();
    for (constant, feature) in registry {
        if source.contains(constant) {
            features.insert(feature.clone());
        }
    }
    features
}

#[test]
fn hello_features_and_gui_feature_checks_are_pinned_and_documented() {
    let root = root();
    let registry = feature_registry(&root);
    let mut daemon = BTreeSet::new();
    for relative in [
        "crates/thegn-proto/src/features.rs",
        "crates/thegn-host/src/daemon/views.rs",
        "crates/thegn-host/src/daemon/service.rs",
    ] {
        let source = fs::read_to_string(root.join(relative))
            .unwrap_or_else(|e| panic!("read {relative}: {e}"));
        daemon.extend(feature_literals(&source, &registry));
    }
    let mut gui_paths = Vec::new();
    rust_files(&root.join("gui/thegn-gui/src"), &mut gui_paths);
    let mut gui = BTreeSet::new();
    for path in gui_paths {
        let source =
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        gui.extend(feature_literals(&source, &registry));
    }
    let table = fs::read_to_string(root.join("test/features.tsv")).expect("read feature contract");
    let mut pinned_daemon = BTreeSet::new();
    let mut pinned_gui = BTreeSet::new();
    for line in table
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
    {
        let (side, feature) = line
            .split_once('\t')
            .unwrap_or_else(|| panic!("expected side<TAB>feature: {line}"));
        let target = match side {
            "daemon" => &mut pinned_daemon,
            "gui" => &mut pinned_gui,
            _ => panic!("unknown feature side {side}"),
        };
        assert!(
            target.insert(feature.to_owned()),
            "duplicate feature row: {line}"
        );
    }
    assert_eq!(
        daemon, pinned_daemon,
        "daemon-advertised .v1 features changed; update test/features.tsv and control-api.md"
    );
    assert_eq!(
        gui, pinned_gui,
        "GUI .v1 feature checks changed; update test/features.tsv and ensure daemon support"
    );
    for feature in &gui {
        assert!(
            daemon.contains(feature),
            "GUI checks {feature}, but the daemon cannot advertise it; implement daemon support or remove the check"
        );
    }
    let docs = fs::read_to_string(root.join("docs/superpowers/specs/control-api.md"))
        .expect("read control API feature docs");
    for feature in &daemon {
        assert!(
            docs.contains(feature),
            "control-api.md must explain what daemon feature {feature} gates"
        );
    }
}
