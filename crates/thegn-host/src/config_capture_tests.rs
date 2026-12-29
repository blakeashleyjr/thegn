use super::*;
use crate::state_host_capture::{StateHostCapture, StateHostReadError};
use std::cell::RefCell;

#[cfg(target_os = "linux")]
use rusqlite::Connection;

struct Sources {
    bodies: BTreeMap<PathBuf, Result<Option<Vec<u8>>, ConfigFileReadError>>,
    reads: RefCell<Vec<PathBuf>>,
}

impl Sources {
    fn empty() -> Self {
        Self {
            bodies: BTreeMap::new(),
            reads: RefCell::new(Vec::new()),
        }
    }
}

impl ConfigSourceReader for Sources {
    fn read_bounded(&self, path: &Path, _: usize) -> Result<Option<Vec<u8>>, ConfigFileReadError> {
        self.reads.borrow_mut().push(path.to_owned());
        self.bodies.get(path).cloned().unwrap_or(Ok(None))
    }
}

fn seed(values: &[(&str, &str)], overrides: &[String]) -> ConfigCaptureSeed {
    let cwd = std::env::temp_dir().join("thegn-capture-test-cwd");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let mut vars: BTreeMap<String, OsString> = [
        (keys.home.to_owned(), cwd.join("home").into_os_string()),
        (keys.config.to_owned(), cwd.join("config").into_os_string()),
        (keys.state.to_owned(), cwd.join("state").into_os_string()),
        ("THEGN_DIR".to_owned(), cwd.join("app").into_os_string()),
    ]
    .into_iter()
    .collect();
    vars.extend(
        values
            .iter()
            .map(|(key, value)| ((*key).to_owned(), OsString::from(*value))),
    );
    ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: None,
            profile_paths: None,
            overrides,
        },
        cwd,
        |key| vars.get(key).cloned(),
        Config::default,
    )
    .unwrap()
}

fn load_empty(
    seed: &ConfigCaptureSeed,
    sources: &Sources,
) -> Result<CapturedConfig, CaptureFailure> {
    seed.load_with(sources, || Ok(StateHostCapture::Absent))
}

#[test]
fn second_instance_merges_overlay_over_shared_config() {
    let dev = std::env::temp_dir()
        .join("thegn-capture-test-cwd")
        .join("config")
        .join("thegn-dev");
    let seed = seed(&[("THEGN_CONFIG_DIR", dev.to_str().unwrap())], &[]);
    let (shared, overlay) = seed.instance_overlay.clone().expect("second instance");
    let mut sources = Sources::empty();
    // The dev instance's own full config is ignored once an overlay exists.
    sources.bodies.insert(
        seed.base.path.clone(),
        Ok(Some(b"branch_prefix = 'stale/'\n".to_vec())),
    );
    sources.bodies.insert(
        shared,
        Ok(Some(
            b"branch_prefix = 'shared/'\n[serve]\nbind = \"127.0.0.1:5380\"\n".to_vec(),
        )),
    );
    sources.bodies.insert(
        overlay,
        Ok(Some(b"[serve]\nbind = \"127.0.0.1:5381\"\n".to_vec())),
    );
    let admitted = load_empty(&seed, &sources).unwrap();
    // A shared key reaches the instance; the overlay key wins.
    assert_eq!(admitted.config().branch_prefix, "shared/");
    assert_eq!(admitted.config().serve.bind, "127.0.0.1:5381");
}

#[test]
fn second_instance_without_overlay_reads_its_own_config_and_stable_has_none() {
    assert!(seed(&[], &[]).instance_overlay.is_none());
    let dev = std::env::temp_dir()
        .join("thegn-capture-test-cwd")
        .join("config")
        .join("thegn-dev");
    let seed = seed(&[("THEGN_CONFIG_DIR", dev.to_str().unwrap())], &[]);
    let mut sources = Sources::empty();
    sources.bodies.insert(
        seed.base.path.clone(),
        Ok(Some(b"branch_prefix = 'own/'\n".to_vec())),
    );
    let admitted = load_empty(&seed, &sources).unwrap();
    assert_eq!(admitted.config().branch_prefix, "own/");
}

#[cfg(unix)]
#[test]
fn host_capture_resolves_captured_home_binding_before_overlay_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let captured_home = cwd.join("captured-home");
    let checkout = captured_home.join("foo");
    std::fs::create_dir_all(&checkout).unwrap();
    let keys = crate::platform::config_file_capture::native_path_keys();
    let vars: BTreeMap<String, OsString> = [
        (keys.home.to_owned(), captured_home.clone().into_os_string()),
        (keys.config.to_owned(), cwd.join("config").into_os_string()),
        (keys.state.to_owned(), cwd.join("state").into_os_string()),
        ("THEGN_DIR".to_owned(), cwd.join("app").into_os_string()),
    ]
    .into_iter()
    .collect();
    let seed = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: None,
            profile_paths: None,
            overrides: &[],
        },
        cwd,
        |key| vars.get(key).cloned(),
        || {
            let mut cfg = Config::default();
            cfg.workspace.entry("foo".into()).or_default().repo_path = Some("~/foo".into());
            cfg
        },
    )
    .unwrap();

    let admitted = load_empty(&seed, &Sources::empty()).unwrap();
    let cfg = admitted.config();
    assert_eq!(
        cfg.workspace["foo"].repo_path_normalized.as_deref(),
        Some(checkout.as_path())
    );
    assert_eq!(
        cfg.workspace["foo"].repo_identity.as_deref(),
        Some(checkout.canonicalize().unwrap().as_path())
    );
    assert!(matches!(
        cfg.workspace_overlay(&checkout),
        thegn_core::workspace_overlay::WorkspaceOverlay::Selected { key: "foo", .. }
    ));
}

/// The frozen environment only answers for names the capture probed, so the
/// daemon and compositor see a generic variable only because of that probe.
#[test]
fn generic_env_names_survive_the_frozen_environment() {
    let seed = seed(&[("THEGN__THEME__ACCENT", "cyan")], &[]);
    let admitted = load_empty(&seed, &Sources::empty()).unwrap();
    assert_eq!(admitted.config().theme.accent, "cyan");
}

#[test]
fn frozen_profile_environment_paths_and_cli_are_not_reread() {
    let cwd = std::env::temp_dir().join("thegn-capture-frozen-cwd");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let values = RefCell::new(BTreeMap::from([
        (keys.home.to_owned(), OsString::from("home")),
        (keys.config.to_owned(), OsString::from("config")),
        (keys.state.to_owned(), OsString::from("state")),
        ("THEGN_DIR".to_owned(), OsString::from("app")),
        ("THEGN_PROFILE".to_owned(), OsString::from("work")),
        ("THEGN_BASE_BRANCH".to_owned(), OsString::from("captured")),
    ]));
    let reads = RefCell::new(BTreeMap::<String, usize>::new());
    let overrides = vec!["base_branch=cli".to_owned()];
    let captured = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: None,
            profile_paths: None,
            overrides: &overrides,
        },
        cwd,
        |key| {
            *reads.borrow_mut().entry(key.to_owned()).or_default() += 1;
            values.borrow().get(key).cloned()
        },
        Config::default,
    )
    .unwrap();
    values.borrow_mut().clear();

    let mut sources = Sources::empty();
    sources.bodies.insert(
        captured.base.path.clone(),
        Ok(Some(b"branch_prefix = 'captured/'\n".to_vec())),
    );
    sources.bodies.insert(
        captured.profile.as_ref().unwrap().path.clone(),
        Ok(Some(Vec::new())),
    );
    let admitted = load_empty(&captured, &sources).unwrap();
    assert_eq!(admitted.config().base_branch, "cli");
    assert_eq!(admitted.profile_name(), "work");
    assert!(reads.borrow().values().all(|count| *count == 1));
    assert_eq!(sources.reads.borrow().len(), 2);
}

#[test]
fn only_absent_implicit_base_selects_first_run_defaults() {
    let captured = seed(&[], &[]);
    let sources = Sources::empty();
    let admitted = load_empty(&captured, &sources).unwrap();
    assert_eq!(
        admitted.health(),
        thegn_core::config_admission::AdmissionHealth::FirstRunDefault
    );

    let cwd = tempfile::tempdir().unwrap();
    let explicit = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: Some(Path::new("explicit.toml")),
            profile: None,
            profile_paths: None,
            overrides: &[],
        },
        cwd.path().to_path_buf(),
        |_| None,
        Config::default,
    )
    .unwrap();
    assert!(matches!(
        load_empty(&explicit, &Sources::empty()),
        Err(CaptureFailure::Admission(
            ConfigAdmissionError::ExplicitPathMissing,
            _
        ))
    ));
}

/// A named profile needs no overlay file: nothing creates one, and every
/// child of a named-profile session inherits THEGN_PROFILE. Absent is an
/// empty layer; the selection still changes the admitted revision.
#[test]
fn selected_profile_without_an_overlay_file_is_an_empty_layer() {
    let captured = seed(&[("THEGN_PROFILE", "work")], &[]);
    let mut sources = Sources::empty();
    sources.bodies.insert(
        captured.base.path.clone(),
        Ok(Some(b"branch_prefix = 'base/'\n".to_vec())),
    );
    let admitted = load_empty(&captured, &sources).expect("absent overlay admits");
    assert_eq!(admitted.profile_name(), "work");
    assert_eq!(admitted.config().branch_prefix, "base/");

    let default = seed(&[], &[]);
    let mut default_sources = Sources::empty();
    default_sources.bodies.insert(
        default.base.path.clone(),
        Ok(Some(b"branch_prefix = 'base/'\n".to_vec())),
    );
    let default_admitted = load_empty(&default, &default_sources).unwrap();
    assert_ne!(
        admitted.into_admitted().revision(),
        default_admitted.into_admitted().revision(),
        "the profile selection is part of the revision"
    );
}

#[test]
fn absolute_thegn_config_dir_moves_the_base_and_profile_sources() {
    let dir = std::env::temp_dir().join("thegn-capture-config-dir");
    let dir_str = dir.to_str().expect("temp dir is UTF-8").to_string();
    let captured = seed(
        &[
            (thegn_core::util::THEGN_CONFIG_DIR_ENV, dir_str.as_str()),
            ("THEGN_PROFILE", "work"),
        ],
        &[],
    );
    assert_eq!(captured.base.path, dir.join("config.toml"));
    assert_eq!(
        captured.profile.as_ref().map(|source| source.path.clone()),
        Some(dir.join("profiles").join("work").join("config.toml"))
    );

    let default_base = seed(&[], &[]).base.path;
    for ignored in ["relative/config", ""] {
        let captured = seed(&[(thegn_core::util::THEGN_CONFIG_DIR_ENV, ignored)], &[]);
        assert_eq!(captured.base.path, default_base, "{ignored:?} is ignored");
    }
}

#[test]
fn selected_empty_profile_is_distinct_from_missing_and_reaches_admission() {
    let captured = seed(&[("THEGN_PROFILE", "work")], &[]);
    let mut sources = Sources::empty();
    sources.bodies.insert(
        captured.base.path.clone(),
        Ok(Some(b"branch_prefix = 'base/'\n".to_vec())),
    );
    sources.bodies.insert(
        captured.profile.as_ref().unwrap().path.clone(),
        Ok(Some(Vec::new())),
    );
    let state_reads = Cell::new(0);
    let admitted = captured
        .load_with(&sources, || {
            state_reads.set(state_reads.get() + 1);
            Ok(StateHostCapture::Absent)
        })
        .unwrap();
    assert_eq!(admitted.profile_name(), "work");
    assert_eq!(admitted.config().branch_prefix, "base/");
    assert_eq!(state_reads.get(), 1);
}

#[test]
fn selected_profile_read_error_refuses_before_sqlite_capture() {
    let captured = seed(&[("THEGN_PROFILE", "work")], &[]);
    let mut sources = Sources::empty();
    sources.bodies.insert(
        captured.base.path.clone(),
        Ok(Some(b"branch_prefix = 'base/'\n".to_vec())),
    );
    sources.bodies.insert(
        captured.profile.as_ref().unwrap().path.clone(),
        Err(ConfigFileReadError::Unavailable),
    );
    let state_reads = Cell::new(0);
    let result = captured.load_with(&sources, || {
        state_reads.set(state_reads.get() + 1);
        Ok(StateHostCapture::Absent)
    });
    assert!(matches!(
        result,
        Err(CaptureFailure::SourceAt(
            ConfigFileReadError::Unavailable,
            _
        ))
    ));
    assert_eq!(state_reads.get(), 0);
}

#[test]
fn malformed_profile_diagnostic_keeps_profile_path_when_base_has_tolerated_key() {
    let captured = seed(&[("THEGN_PROFILE", "work")], &[]);
    let profile = captured.profile.as_ref().unwrap().path.clone();
    let mut sources = Sources::empty();
    sources.bodies.insert(
        captured.base.path.clone(),
        Ok(Some(b"future_display_option = true\n".to_vec())),
    );
    sources.bodies.insert(
        profile.clone(),
        Ok(Some(
            b"# profile header\n[sandbox]\nprofile = \"invalid\"\n".to_vec(),
        )),
    );
    let error = load_empty(&captured, &sources).unwrap_err();
    let CaptureFailure::Admission(_, Some(detail)) = error else {
        panic!("malformed profile must report its own admission detail");
    };
    assert!(detail.contains(&profile.display().to_string()), "{detail}");
    assert!(detail.contains("line 3"), "{detail}");
    assert!(
        !detail.contains(&captured.base.path.display().to_string()),
        "{detail}"
    );
}

#[test]
fn invalid_process_profile_slug_is_refused_instead_of_selecting_default() {
    let cwd = std::env::temp_dir().join("thegn-capture-invalid-profile");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let vars = BTreeMap::from([
        (keys.home.to_owned(), cwd.join("home").into_os_string()),
        (keys.config.to_owned(), cwd.join("config").into_os_string()),
        (keys.state.to_owned(), cwd.join("state").into_os_string()),
        ("THEGN_DIR".to_owned(), cwd.join("app").into_os_string()),
    ]);
    let result = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: Some("!!!"),
            profile_paths: None,
            overrides: &[],
        },
        cwd.clone(),
        |key| vars.get(key).cloned(),
        Config::default,
    );
    assert!(matches!(
        result,
        Err(CaptureInputError::ProfileSelector(
            thegn_core::profile::ProfileSelectorError::EmptyNormalized
        ))
    ));
    assert!(
        !cwd.join("app").exists() && !cwd.join("config").exists() && !cwd.join("state").exists(),
        "selector refusal must not create or reroot storage roots"
    );
}

#[test]
fn invalid_environment_process_profile_is_typed_and_redacted() {
    let cwd = std::env::temp_dir().join("thegn-capture-invalid-env-profile");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let vars = BTreeMap::from([
        (keys.home.to_owned(), cwd.join("home").into_os_string()),
        (keys.config.to_owned(), cwd.join("config").into_os_string()),
        (keys.state.to_owned(), cwd.join("state").into_os_string()),
        ("THEGN_DIR".to_owned(), cwd.join("app").into_os_string()),
        ("THEGN_PROFILE".to_owned(), OsString::from("!!!")),
    ]);
    let result = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: None,
            profile_paths: None,
            overrides: &[],
        },
        cwd.clone(),
        |key| vars.get(key).cloned(),
        Config::default,
    );
    let error = match result {
        Ok(_) => panic!("invalid environment selector unexpectedly admitted"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        CaptureInputError::ProfileSelector(
            thegn_core::profile::ProfileSelectorError::EmptyNormalized
        )
    ));
}

#[test]
fn cli_profile_wins_and_pre_resolved_roots_are_not_double_rerooted() {
    let cwd = std::env::temp_dir().join("thegn-capture-profile-contract");
    let base = cwd.join("app");
    let selected_root = base.join("profiles/cli");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let vars = BTreeMap::from([
        (keys.home.to_owned(), OsString::from(cwd.join("home"))),
        (keys.config.to_owned(), OsString::from(cwd.join("config"))),
        (keys.state.to_owned(), OsString::from(cwd.join("state"))),
        (
            "THEGN_DIR".to_owned(),
            selected_root.clone().into_os_string(),
        ),
        ("THEGN_PROFILE".to_owned(), OsString::from("environment")),
    ]);
    let overrides = [];
    let profile_paths = thegn_core::profile::ProfilePaths {
        name: "cli".to_owned(),
        root: selected_root.clone(),
    };
    let captured = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: Some("cli"),
            profile_paths: Some(&profile_paths),
            overrides: &overrides,
        },
        cwd,
        |key| vars.get(key).cloned(),
        Config::default,
    )
    .unwrap();
    assert_eq!(captured.profile_name, "cli");
    assert_eq!(captured.app_root, selected_root);
    assert_eq!(
        captured.state_db,
        captured.app_root.join("state/thegn/thegn.db")
    );
    assert!(!captured.app_root.ends_with("profiles/cli/profiles/cli"));
}

#[test]
fn pre_resolved_profile_mismatch_is_refused_without_using_the_frozen_root() {
    let cwd = std::env::temp_dir().join("thegn-capture-profile-mismatch");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let vars = BTreeMap::from([
        (keys.home.to_owned(), OsString::from(cwd.join("home"))),
        (keys.config.to_owned(), OsString::from(cwd.join("config"))),
        (keys.state.to_owned(), OsString::from(cwd.join("state"))),
        ("THEGN_DIR".to_owned(), OsString::from(cwd.join("app"))),
    ]);
    let frozen = thegn_core::profile::ProfilePaths {
        name: "work".to_owned(),
        root: cwd.join("app/profiles/work"),
    };
    let result = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: Some("other"),
            profile_paths: Some(&frozen),
            overrides: &[],
        },
        cwd,
        |key| vars.get(key).cloned(),
        Config::default,
    );
    assert!(matches!(
        result,
        Err(CaptureInputError::ProfileBindingMismatch)
    ));
}

#[test]
fn pre_resolved_legacy_capped_profile_is_bound_through_startup_marker() {
    let cwd = std::env::temp_dir().join("thegn-capture-profile-legacy-marker");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let long = format!("{}-{}", "a".repeat(24), "b".repeat(20));
    let legacy =
        thegn_core::profile::legacy_cap_name(&long, thegn_core::profile::MAX_NEW_PROFILE_NAME)
            .expect("cut follows a dash");
    let selected_root = cwd.join("app/profiles").join(&legacy);
    let vars = BTreeMap::from([
        (keys.home.to_owned(), OsString::from(cwd.join("home"))),
        (keys.config.to_owned(), OsString::from(cwd.join("config"))),
        (keys.state.to_owned(), OsString::from(cwd.join("state"))),
        (
            "THEGN_DIR".to_owned(),
            selected_root.clone().into_os_string(),
        ),
        ("THEGN_PROFILE".to_owned(), OsString::from(legacy.as_str())),
    ]);
    let profile_paths = thegn_core::profile::ProfilePaths {
        name: legacy.clone(),
        root: selected_root.clone(),
    };
    let captured = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: None,
            profile_paths: Some(&profile_paths),
            overrides: &[],
        },
        cwd,
        |key| vars.get(key).cloned(),
        Config::default,
    )
    .unwrap();
    assert_eq!(captured.profile_name, legacy);
    assert_eq!(captured.app_root, selected_root);
}

#[test]
fn pre_resolved_legacy_capped_profile_is_bound_for_full_cli_selector() {
    let cwd = std::env::temp_dir().join("thegn-capture-profile-legacy-cli");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let long = format!("{}-{}", "a".repeat(24), "b".repeat(20));
    let legacy =
        thegn_core::profile::legacy_cap_name(&long, thegn_core::profile::MAX_NEW_PROFILE_NAME)
            .expect("cut follows a dash");
    let selected_root = cwd.join("app/profiles").join(&legacy);
    let vars = BTreeMap::from([
        (keys.home.to_owned(), OsString::from(cwd.join("home"))),
        (keys.config.to_owned(), OsString::from(cwd.join("config"))),
        (keys.state.to_owned(), OsString::from(cwd.join("state"))),
        (
            "THEGN_DIR".to_owned(),
            selected_root.clone().into_os_string(),
        ),
        ("THEGN_PROFILE".to_owned(), OsString::from(legacy.as_str())),
    ]);
    let profile_paths = thegn_core::profile::ProfilePaths {
        name: legacy.clone(),
        root: selected_root.clone(),
    };
    let captured = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: Some(long.as_str()),
            profile_paths: Some(&profile_paths),
            overrides: &[],
        },
        cwd,
        |key| vars.get(key).cloned(),
        Config::default,
    )
    .unwrap();
    assert_eq!(captured.profile_name, legacy);
    assert_eq!(captured.app_root, selected_root);
}

#[test]
fn keybind_profile_override_does_not_change_captured_storage_profile() {
    let overrides = vec!["profile=vim".to_owned()];
    let captured = seed(&[("THEGN_PROFILE", "work")], &overrides);
    let mut sources = Sources::empty();
    sources.bodies.insert(
        captured.base.path.clone(),
        Ok(Some(b"branch_prefix = 'base/'\n".to_vec())),
    );
    sources.bodies.insert(
        captured.profile.as_ref().unwrap().path.clone(),
        Ok(Some(Vec::new())),
    );

    let admitted = load_empty(&captured, &sources).unwrap();
    assert_eq!(admitted.profile_name(), "work");
    assert_eq!(admitted.config().profile, "vim");
    assert!(captured.app_root.ends_with("profiles/work"));
}

#[test]
fn selected_profile_path_bound_is_checked_after_join() {
    let cwd = std::env::temp_dir().join("thegn-capture-profile-bounds");
    let keys = crate::platform::config_file_capture::native_path_keys();
    let long_config = cwd.join("config");
    let selected_root = cwd.join("app");
    let vars = BTreeMap::from([
        (keys.home.to_owned(), OsString::from(cwd.join("home"))),
        (keys.config.to_owned(), long_config.clone().into_os_string()),
        (keys.state.to_owned(), OsString::from(cwd.join("state"))),
        (
            "THEGN_DIR".to_owned(),
            selected_root.clone().into_os_string(),
        ),
        ("THEGN_PROFILE".to_owned(), OsString::from("work")),
    ]);
    let long_root = PathBuf::from(format!("/{}", "p".repeat(MAX_PATH_BYTES - 5)));
    let profile_paths = thegn_core::profile::ProfilePaths {
        name: "work".to_owned(),
        root: long_root,
    };
    let result = ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: Some("work"),
            profile_paths: Some(&profile_paths),
            overrides: &[],
        },
        cwd,
        |key| vars.get(key).cloned(),
        Config::default,
    );
    // The complete joined path, rather than only XDG_CONFIG_HOME, is the
    // retained identity bound.  Keep this assertion source-only and exact at
    // the accepted path budget boundary.
    assert!(matches!(result, Err(CaptureInputError::InvalidPath)));
}

#[cfg(target_os = "linux")]
fn native_linux_seed(dir: &tempfile::TempDir) -> ConfigCaptureSeed {
    let keys = crate::platform::config_file_capture::native_path_keys();
    let config = dir.path().join("config");
    let state = dir.path().join("state");
    let home = dir.path().join("home");
    let app = dir.path().join("app");
    std::fs::create_dir_all(config.join("thegn")).unwrap();
    std::fs::create_dir_all(state.join("thegn")).unwrap();
    let vars = BTreeMap::from([
        (keys.home.to_owned(), home.clone().into_os_string()),
        (keys.config.to_owned(), config.clone().into_os_string()),
        (keys.state.to_owned(), state.clone().into_os_string()),
        ("THEGN_DIR".to_owned(), app.clone().into_os_string()),
    ]);
    ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: None,
            profile_paths: None,
            overrides: &[],
        },
        dir.path().to_owned(),
        |key| vars.get(key).cloned(),
        Config::default,
    )
    .unwrap()
}

#[cfg(target_os = "linux")]
fn native_fixture() -> tempfile::TempDir {
    // The production DB adapter checks every ancestor from /. A shared /tmp
    // or /dev/shm fixture must be refused, even when its leaf is private.
    // Keep this real integration fixture below the user's private home. An
    // unsupported home filesystem is a visible test failure, not fake coverage.
    let home = std::env::var_os("HOME").expect("Linux integration fixture needs HOME");
    tempfile::Builder::new()
        .prefix(".thegn-config-integration-")
        .tempdir_in(home)
        .expect("create private configuration integration fixture")
}

#[cfg(target_os = "linux")]
fn create_host_db(path: &Path, wal: bool) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(&format!(
            "PRAGMA user_version={}; CREATE TABLE hosts(host_id TEXT PRIMARY KEY,name TEXT,config_json TEXT);",
            thegn_core::db::SCHEMA_VERSION
        ))
        .unwrap();
    if wal {
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT INTO hosts VALUES ('id','integration-host','{}');",
            )
            .unwrap();
    }
    connection
}

#[cfg(target_os = "linux")]
#[test]
fn load_once_uses_private_config_and_wal_fixtures_and_fails_closed() {
    let dir = native_fixture();
    let seed = native_linux_seed(&dir);
    std::fs::write(&seed.base.path, b"branch_prefix = 'captured/'\n").unwrap();
    let writer = create_host_db(&seed.state_db, true);
    let admitted = seed.load_once().unwrap();
    assert_eq!(admitted.config().branch_prefix, "captured/");
    assert!(admitted.config().host.contains_key("integration-host"));
    drop(writer);

    // Every failure below travels through the real ConfigCaptureSeed::load_once
    // path. None can be reclassified as an absent/empty host snapshot.
    for suffix in ["-wal", "-shm", "-journal"] {
        std::fs::remove_file(seed.state_db.with_extension(format!("db{suffix}")))
            .unwrap_or_default(); // best-effort: fixture cleanup; never hides an expected refusal
    }
    std::fs::write(&seed.state_db, b"not sqlite").unwrap();
    assert!(matches!(
        seed.load_once(),
        Err(CaptureFailure::State(StateHostReadError::Database(_)))
    ));

    std::fs::remove_file(&seed.state_db).unwrap_or_default(); // best-effort: fixture cleanup; refusal is asserted below
    let wrong = Connection::open(&seed.state_db).unwrap();
    wrong
        .execute_batch(
            "PRAGMA user_version=67; CREATE TABLE hosts(host_id TEXT PRIMARY KEY,name TEXT,config_json TEXT);",
        )
        .unwrap();
    drop(wrong);
    assert!(matches!(
        seed.load_once(),
        Err(CaptureFailure::State(StateHostReadError::Database(_)))
    ));

    std::fs::remove_file(&seed.state_db).unwrap_or_default(); // best-effort: fixture cleanup; refusal is asserted below
    std::fs::write(seed.state_db.with_extension("db-wal"), b"orphan").unwrap();
    assert!(matches!(
        seed.load_once(),
        Err(CaptureFailure::State(StateHostReadError::OrphanedSidecar))
    ));

    std::fs::remove_file(seed.state_db.with_extension("db-wal")).unwrap_or_default(); // best-effort: fixture cleanup; orphan refusal is already asserted
    std::fs::remove_file(&seed.state_db).unwrap_or_default(); // best-effort: fixture cleanup; busy refusal is asserted below
    let locked = create_host_db(&seed.state_db, false);
    locked.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(matches!(
        seed.load_once(),
        Err(CaptureFailure::State(StateHostReadError::Database(_)))
    ));
    locked.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn invalid_utf8_oversized_and_source_failures_are_typed() {
    let captured = seed(&[], &[]);
    let mut sources = Sources::empty();
    sources
        .bodies
        .insert(captured.base.path.clone(), Ok(Some(vec![0xff])));
    assert!(matches!(
        load_empty(&captured, &sources),
        Err(CaptureFailure::Admission(
            ConfigAdmissionError::InvalidUtf8,
            _
        ))
    ));
    sources.bodies.insert(
        captured.base.path.clone(),
        Err(ConfigFileReadError::TooLarge),
    );
    assert!(matches!(
        load_empty(&captured, &sources),
        Err(CaptureFailure::SourceAt(ConfigFileReadError::TooLarge, _))
    ));
}

#[test]
fn final_link_refusal_is_actionable_but_does_not_disclose_source_contents() {
    let error = CaptureFailure::SourceAt(
        ConfigFileReadError::FinalLinkUnsupported,
        PathBuf::from("example-config.toml"),
    );
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("ordinary private file"));
    assert!(diagnostic.contains("example-config.toml"));
    assert!(!diagnostic.contains("private config contents"));
}

#[test]
fn malformed_source_detail_never_echoes_values_and_renders_on_one_line() {
    let captured = seed(&[], &[]);
    let mut sources = Sources::empty();
    sources.bodies.insert(
        captured.base.path.clone(),
        Ok(Some(b"branch_prefix = \"SECRET_CANARY_7f2a\n".to_vec())),
    );
    let error = load_empty(&captured, &sources).unwrap_err();
    let rendered = error.to_string();
    assert!(!rendered.contains("SECRET_CANARY_7f2a"), "{rendered}");
    assert_eq!(rendered.lines().count(), 1, "{rendered:?}");
}

#[test]
fn source_paths_escape_control_characters_in_rendered_failures() {
    let error = CaptureFailure::SourceAt(
        ConfigFileReadError::Unavailable,
        PathBuf::from("config\n.toml"),
    );
    let rendered = error.to_string();
    assert_eq!(rendered.lines().count(), 1, "{rendered:?}");
    assert!(rendered.contains("config\\n.toml"), "{rendered:?}");
}

#[test]
fn host_capture_failure_is_not_replaced_by_empty_hosts() {
    let captured = seed(&[], &[]);
    let sources = Sources::empty();
    let state_reads = Cell::new(0);
    let result = captured.load_with(&sources, || {
        state_reads.set(state_reads.get() + 1);
        Err(StateHostReadError::Unavailable)
    });
    assert!(matches!(
        result,
        Err(CaptureFailure::State(StateHostReadError::Unavailable))
    ));
    assert_eq!(state_reads.get(), 1);
}

/// `THEGN_AUTO_REMOVE_WORKTREE=` (an empty export) was ignored by the legacy
/// ProcessEnv; admission must not turn it into a refusal, and an empty
/// `THEGN_BRANCH_PREFIX=` must not override the file with "".
#[test]
fn empty_and_whitespace_environment_values_are_unset() {
    let captured = seed(
        &[
            ("THEGN_AUTO_REMOVE_WORKTREE", ""),
            ("THEGN_SANDBOX_ENABLED", "  "),
            ("THEGN_BRANCH_PREFIX", ""),
        ],
        &[],
    );
    let mut sources = Sources::empty();
    sources.bodies.insert(
        captured.base.path.clone(),
        Ok(Some(b"branch_prefix = 'file/'\n".to_vec())),
    );
    let admitted = load_empty(&captured, &sources).expect("empty exports are unset");
    assert_eq!(admitted.config().branch_prefix, "file/");
}

/// A dev-instance seed: state under `~/.thegn-devel`, channel dev.
fn dev_seed(cwd: &Path) -> ConfigCaptureSeed {
    let keys = crate::platform::config_file_capture::native_path_keys();
    let home = cwd.join("home");
    let vars: BTreeMap<String, OsString> = [
        (keys.home.to_owned(), home.clone().into_os_string()),
        (keys.config.to_owned(), cwd.join("config").into_os_string()),
        (
            keys.state.to_owned(),
            home.join(".thegn-devel/state").into_os_string(),
        ),
        (
            "THEGN_DIR".to_owned(),
            home.join(".thegn-devel/home").into_os_string(),
        ),
        ("THEGN_CHANNEL".to_owned(), OsString::from("dev")),
    ]
    .into_iter()
    .collect();
    ConfigCaptureSeed::capture_with(
        CapturedCliInputs {
            config: None,
            profile: None,
            profile_paths: None,
            overrides: &[],
        },
        cwd.to_path_buf(),
        |key| vars.get(key).cloned(),
        Config::default,
    )
    .unwrap()
}

#[test]
fn dev_config_naming_stables_worktree_store_is_refused_at_load() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let seed = dev_seed(&cwd);
    let shared = b"worktrees_dir = \"~/.shared/worktrees\"\n".to_vec();
    let stable_path = seed.home.join(".config/thegn").join("config.toml");

    // Dev's own config leaves the store unset: its default is separate.
    let mut sources = Sources::empty();
    sources.bodies.insert(stable_path, Ok(Some(shared.clone())));
    let admitted = load_empty(&seed, &sources).unwrap();
    assert_eq!(admitted.config().branch_prefix, "tgd/");
    assert!(
        Path::new(&admitted.config().worktrees_dir)
            .ends_with(Path::new(".thegn-devel/home/worktrees"))
    );

    sources
        .bodies
        .insert(seed.base.path.clone(), Ok(Some(shared)));
    let error = load_empty(&seed, &sources).unwrap_err();
    assert!(matches!(error, CaptureFailure::WorktreeStore(_)));
    let message = error.to_string();
    assert!(
        message.contains("stable instance's worktree store"),
        "{message}"
    );
}
