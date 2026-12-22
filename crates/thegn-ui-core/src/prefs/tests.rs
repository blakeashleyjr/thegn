//! Document-level behaviour: round trips, compatibility in both directions,
//! bounds on load, and the store seam.

use std::cell::RefCell;

use super::*;

fn sample() -> ClientPrefs {
    let mut p = ClientPrefs::default();
    p.sidebar.set_key("pin:app/main", "1");
    p.sidebar.set_key("collapse:lib", "1");
    p.sidebar.set_key("sidebar_cols", "44");
    p.sidebar.set_key("sidebar_mode", "rail");
    p.sidebar.set_key("other_open:app", "0");
    p.panel.open = Some("git".into());
    p.panel.cols = Some(60);
    p.panel.set_files_collapsed("src", true);
    p.panel.set_section_width("git", "half");
    p.palette.bump("open-panel", 1_700_000_000);
    p.monitor.set("cpu.style", "line");
    p.keymap.preset = Some("vim".into());
    p.registers.set('a', "yanked");
    p.mark_migrated("sidebar");
    p
}

#[test]
fn a_document_round_trips_exactly() {
    let original = sample();
    let json = original.to_json().unwrap();
    assert_eq!(ClientPrefs::from_json(json.as_bytes()).unwrap(), original);
}

#[test]
fn an_empty_object_is_the_defaults() {
    assert_eq!(
        ClientPrefs::from_json(b"{}").unwrap(),
        ClientPrefs::default()
    );
}

/// The pre-first-frame read must stay one small read: a fresh document is
/// well under a kilobyte, and a heavily used one stays in the low kilobytes.
#[test]
fn a_fresh_document_is_small() {
    let fresh = ClientPrefs::default().to_json().unwrap();
    assert!(fresh.len() < 1024, "{} bytes", fresh.len());
    let used = sample().to_json().unwrap();
    assert!(used.len() < 4096, "{} bytes", used.len());
}

#[test]
fn defaults_serialize_with_the_current_version() {
    let v: serde_json::Value =
        serde_json::from_str(&ClientPrefs::default().to_json().unwrap()).unwrap();
    assert_eq!(v["version"], SCHEMA_VERSION);
}

/// An older client reading a newer document must write every key it did not
/// understand back, at every nesting level it owns, and keep the higher
/// version.
#[test]
fn unknown_fields_and_a_newer_version_survive_a_round_trip() {
    let newer = r#"{
        "version": 7,
        "top_level_future": {"a": [1, 2, 3]},
        "sidebar": {"pins": ["x"], "sidebar_tint": "teal"},
        "panel": {"cols": 50, "future_panel": true},
        "palette": {"usage": {"k": {"count": 2, "last_used": 5, "weight": 0.5}}, "pinned": ["k"]},
        "monitor": {"cpu.style": "line", "gpu.future": "x"},
        "keymap": {"preset": "vim", "layers": 2},
        "registers": {"values": {"a": "t"}, "history": []},
        "migrated": ["sidebar"]
    }"#;
    let loaded = ClientPrefs::from_json(newer.as_bytes()).unwrap();
    assert_eq!(loaded.version, 7);
    assert_eq!(loaded.sidebar.pins, ["x"]);
    assert_eq!(loaded.panel.cols, Some(50));

    let saved: serde_json::Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    let original: serde_json::Value = serde_json::from_str(newer).unwrap();
    assert_eq!(saved["version"], 7);
    assert_eq!(saved["top_level_future"], original["top_level_future"]);
    assert_eq!(saved["sidebar"]["sidebar_tint"], "teal");
    assert_eq!(saved["panel"]["future_panel"], true);
    assert_eq!(saved["palette"]["pinned"], original["palette"]["pinned"]);
    assert_eq!(saved["palette"]["usage"]["k"]["weight"], 0.5);
    assert_eq!(saved["monitor"]["gpu.future"], "x");
    assert_eq!(saved["keymap"]["layers"], 2);
    assert_eq!(
        saved["registers"]["history"],
        original["registers"]["history"]
    );
}

/// A newer client reading an older document (fields missing) gets defaults for
/// everything the old file lacks and keeps what it has.
#[test]
fn a_document_missing_newer_fields_loads_with_defaults() {
    let older = r#"{"version": 1, "sidebar": {"pins": ["a"], "cols": 30}}"#;
    let p = ClientPrefs::from_json(older.as_bytes()).unwrap();
    assert_eq!(p.sidebar.pins, ["a"]);
    assert_eq!(p.sidebar.cols, Some(30));
    assert_eq!(p.panel, PanelPrefs::default());
    assert_eq!(p.palette, PalettePrefs::default());
    assert!(p.migrated.is_empty());
}

#[test]
fn a_version_below_the_current_is_lifted_and_never_lowered() {
    let p = ClientPrefs::from_json(br#"{"version": 0}"#).unwrap();
    assert_eq!(p.version, SCHEMA_VERSION);
    let mut q = ClientPrefs {
        version: SCHEMA_VERSION + 4,
        ..ClientPrefs::default()
    };
    q.normalize();
    assert_eq!(q.version, SCHEMA_VERSION + 4);
}

#[test]
fn unreadable_bytes_are_corrupt_not_a_panic() {
    for bytes in [
        &b"not json"[..],
        b"[1, 2]",
        b"",
        b"{\"sidebar\": 3}",
        b"{\"version\": \"one\"}",
        b"\xff\xfe",
    ] {
        assert!(
            matches!(ClientPrefs::from_json(bytes), Err(PrefsError::Corrupt(_))),
            "{:?}",
            String::from_utf8_lossy(bytes)
        );
    }
}

#[test]
fn an_oversized_document_is_refused_before_parsing() {
    let big = vec![b' '; MAX_DOCUMENT_BYTES + 1];
    assert_eq!(
        ClientPrefs::from_json(&big),
        Err(PrefsError::TooLarge(MAX_DOCUMENT_BYTES + 1))
    );
}

#[test]
fn bounds_are_enforced_on_load() {
    let pins: Vec<String> = (0..MAX_KEYS + 50).map(|i| format!("p{i}")).collect();
    let doc = serde_json::json!({
        "sidebar": { "pins": pins },
        "migrated": (0..MAX_KEYS + 5).map(|i| format!("g{i}")).chain([String::new()]).collect::<Vec<_>>(),
    });
    let p = ClientPrefs::from_json(doc.to_string().as_bytes()).unwrap();
    assert_eq!(p.sidebar.pins.len(), MAX_KEYS);
    assert_eq!(p.migrated.len(), MAX_KEYS);
    assert!(!p.migrated.contains(""));
}

#[test]
fn migration_marks_are_idempotent_and_bounded_input_only() {
    let mut p = ClientPrefs::default();
    assert!(!p.is_migrated("sidebar"));
    p.mark_migrated("sidebar");
    p.mark_migrated("sidebar");
    p.mark_migrated("");
    assert!(p.is_migrated("sidebar"));
    assert_eq!(p.migrated.len(), 1);
}

#[test]
fn errors_describe_themselves() {
    for (e, needle) in [
        (PrefsError::Corrupt("eof".into()), "unreadable: eof"),
        (PrefsError::TooLarge(9), "9 bytes"),
        (PrefsError::Encode("x".into()), "encoded: x"),
        (PrefsError::Io("disk full".into()), "disk full"),
    ] {
        assert!(e.to_string().contains(needle), "{e}");
    }
    let boxed: Box<dyn std::error::Error> = Box::new(PrefsError::Io("x".into()));
    assert!(boxed.to_string().contains("store failed"));
}

/// An in-memory store with scripted failures, standing in for a file or
/// `localStorage`.
#[derive(Default)]
struct MemStore {
    doc: RefCell<Option<String>>,
    fail_load: bool,
    saves: RefCell<u32>,
}

impl PrefsStore for MemStore {
    fn load(&self) -> Result<Option<ClientPrefs>, PrefsError> {
        if self.fail_load {
            return Err(PrefsError::Io("denied".into()));
        }
        self.doc
            .borrow()
            .as_ref()
            .map(|s| ClientPrefs::from_json(s.as_bytes()))
            .transpose()
    }

    fn save(&self, prefs: &ClientPrefs) -> Result<(), PrefsError> {
        *self.saves.borrow_mut() += 1;
        *self.doc.borrow_mut() = Some(prefs.to_json()?);
        Ok(())
    }
}

#[test]
fn load_or_default_distinguishes_first_run_stored_and_broken() {
    let store = MemStore::default();
    let first = load_or_default(&store);
    assert!(first.first_run);
    assert_eq!(first.error, None);
    assert_eq!(first.prefs, ClientPrefs::default());

    store.save(&sample()).unwrap();
    let stored = load_or_default(&store);
    assert!(!stored.first_run);
    assert_eq!(stored.prefs, sample());

    *store.doc.borrow_mut() = Some("garbage".into());
    let corrupt = load_or_default(&store);
    assert!(!corrupt.first_run, "a broken file is not a first run");
    assert!(matches!(corrupt.error, Some(PrefsError::Corrupt(_))));
    assert_eq!(corrupt.prefs, ClientPrefs::default());

    let denied = load_or_default(&MemStore {
        fail_load: true,
        ..MemStore::default()
    });
    assert_eq!(denied.error, Some(PrefsError::Io("denied".into())));
    assert_eq!(denied.prefs, ClientPrefs::default());
}

/// The debounce policy composes with a store the way an owner uses it: many
/// changes inside a window cost one save, a clean state costs none.
#[test]
fn a_burst_of_changes_costs_one_save() {
    let store = MemStore::default();
    let mut schedule = WriteSchedule::new(100);
    let mut prefs = ClientPrefs::default();
    for (t, cols) in [(0u64, 40u32), (10, 41), (20, 42), (95, 43)] {
        prefs.sidebar.cols = Some(cols);
        schedule.mark_dirty(t);
        assert!(!schedule.take_if_due(t));
    }
    assert!(schedule.take_if_due(100));
    store.save(&prefs).unwrap();
    assert!(!schedule.take_if_due(10_000), "clean means no further save");
    assert_eq!(*store.saves.borrow(), 1);
    assert_eq!(store.load().unwrap().unwrap().sidebar.cols, Some(43));
}
