use super::*;
use crate::config::{Config, EnvSource};
use crate::host_definition_snapshot::HostDefinitionsSnapshot;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt::Write as _;

#[derive(Default)]
struct TestEnv(BTreeMap<String, String>);

impl EnvSource for TestEnv {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned().filter(|value| !value.is_empty())
    }
}

struct CountingEnv {
    calls: Cell<usize>,
}

impl EnvSource for CountingEnv {
    fn get(&self, key: &str) -> Option<String> {
        if key == "THEGN_BRANCH_PREFIX" {
            self.calls.set(self.calls.get() + 1);
            Some("captured/".into())
        } else {
            None
        }
    }
}

struct FlippingEnv {
    calls: Cell<usize>,
}

impl EnvSource for FlippingEnv {
    fn get(&self, _key: &str) -> Option<String> {
        let calls = self.calls.get();
        self.calls.set(calls + 1);
        (calls > 0).then(|| "appeared-later".to_string())
    }
}

fn hosts() -> HostDefinitionsSnapshot {
    HostDefinitionsSnapshot::from_captured_rows(68, Vec::new()).expect("empty host snapshot")
}

#[test]
fn update_environment_opt_out_overrides_cli_enablement() {
    let mut env = TestEnv::default();
    env.0.insert("THEGN_UPDATE_CHECK".into(), "false".into());
    let overrides = vec!["update.check=true".to_string()];
    let admitted = super::admit_layers(super::LayerInputs {
        defaults: Config::default(),
        base: super::SourceInput::bytes("base", false, b"[update]\ncheck = true\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        paths: &path_context(),
    })
    .unwrap();
    assert_eq!(admitted.config().update.check, Some(false));
}

#[test]
fn trusted_deny_ref_admits_wildcard_after_terminal_dot_component() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[sandbox.git]\ndeny_refs = [\"refs/heads/release./*\"]\n",
        ),
        profile: None,
        env: &env,
        overrides: &[],
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("a wildcard may have a dot-ending fixed component");
    assert_eq!(
        admitted.config().sandbox.git.deny_refs[0],
        "refs/heads/release./*"
    );
}

#[test]
fn trusted_deny_ref_rejects_invalid_glob() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[sandbox.git]\ndeny_refs = [\"heads/main\"]\n",
        ),
        profile: None,
        env: &env,
        overrides: &[],
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::SchemaInvalid)));
}

#[test]
fn metrics_aliases_compose_across_base_and_profile_layers() {
    let env = TestEnv::default();
    let admitted = super::admit_layers(super::LayerInputs {
        defaults: Config::default(),
        base: super::SourceInput::bytes(
            "base",
            false,
            b"[metrics]\ninterval-secs = 7.5\nmax-body-bytes = 4096\n",
        ),
        profile: Some(super::SourceInput::bytes(
            "profile",
            false,
            b"[metrics]\ntimeout-ms = 250\n",
        )),
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("declared metrics aliases are admitted");
    assert_eq!(admitted.config().metrics.interval_secs, 7.5);
    assert_eq!(admitted.config().metrics.timeout_ms, 250);
    assert_eq!(admitted.config().metrics.max_body_bytes, 4096);
}

#[test]
fn duplicate_metrics_aliases_in_one_source_are_still_refused() {
    let env = TestEnv::default();
    let result = super::admit_layers(super::LayerInputs {
        defaults: Config::default(),
        base: super::SourceInput::bytes(
            "base",
            false,
            b"[metrics]\ninterval_secs = 7.5\ninterval-secs = 8.0\n",
        ),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::SchemaInvalid)));
}

#[test]
fn non_finite_display_floats_are_warned_and_kept_in_admitted_layers() {
    let env = TestEnv::default();
    let admitted = super::admit_layers(super::LayerInputs {
        defaults: Config::default(),
        base: super::SourceInput::bytes(
            "base",
            false,
            b"[media]\nvolume_step = nan\n[stats]\nrefresh_rates = [1.0, inf]\n",
        ),
        profile: Some(super::SourceInput::bytes(
            "profile",
            false,
            b"[stats]\nrefresh_rates = [inf]\n",
        )),
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("non-finite display values are retained with warnings");
    assert!(admitted.config().media.volume_step.is_nan());
    assert_eq!(admitted.config().stats.refresh_rates.len(), 1);
    assert!(admitted.config().stats.refresh_rates[0].is_infinite());
    let admitted = admitted
        .with_hosts(&hosts())
        .expect("empty host composition");
    let warnings: Vec<_> = admitted
        .trace()
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    assert!(
        warnings
            .iter()
            .any(|message| message.contains("media.volume_step"))
    );
    assert!(
        warnings
            .iter()
            .any(|message| message.contains("stats.refresh_rates[0]"))
    );
}

fn path_context() -> PathExpansionContext {
    PathExpansionContext::from_home(std::path::PathBuf::from("/captured/home"))
}

#[test]
fn workspace_repo_path_admission_uses_captured_home_for_validity_and_collisions() {
    let env = TestEnv::default();
    let captured_home = tempfile::tempdir().unwrap();
    let captured_home = captured_home.path().to_path_buf();
    let ambient_home = crate::util::home();
    let distinct = format!(
        "[workspace.foo]\nrepo_path = \"~/x\"\n\
         [workspace.bar]\nrepo_path = {:?}\n",
        ambient_home.join("x").to_string_lossy().as_ref(),
    );
    let admitted = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, distinct.as_bytes()),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &PathExpansionContext::from_home(captured_home.clone()),
    });
    assert!(
        admitted.is_ok(),
        "distinct captured bindings should admit: {admitted:?}"
    );

    let colliding = format!(
        "[workspace.foo]\nrepo_path = \"~/x\"\n\
         [workspace.bar]\nrepo_path = {:?}\n",
        captured_home.join("x").to_string_lossy().as_ref(),
    );
    let rejected = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, colliding.as_bytes()),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &PathExpansionContext::from_home(captured_home),
    });
    assert!(matches!(
        rejected,
        Err(ConfigAdmissionError::SemanticInvalid)
    ));
}

#[test]
fn ordinary_base_and_profile_workflow_layers_are_admitted() {
    let env = TestEnv::default();
    let base = SourceInput::bytes("base", false, b"[workflow]\npaused = true\n");
    let profile = SourceInput::bytes(
        "profile",
        false,
        b"[workflow]\ndefault = \"profile-chart\"\n[workflows.profile-chart]\n[[workflows.profile-chart.steps]]\nname = \"finish\"\nkind = \"land\"\n",
    );
    let admitted = admit_layers(LayerInputs {
        defaults: Config::default(),
        base,
        profile: Some(profile),
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("ordinary base and profile workflow configuration should admit");
    assert!(admitted.config().workflow.paused);
    assert_eq!(
        admitted.config().workflow.default.as_deref(),
        Some("profile-chart")
    );
    assert!(admitted.config().workflows.contains_key("profile-chart"));
}

#[test]
fn named_agent_workflow_is_admitted() {
    let env = TestEnv::default();
    let base = SourceInput::bytes(
        "base",
        false,
        b"[workflows.custom]\n[[workflows.custom.steps]]\nname = \"implement\"\nkind = \"agent\"\nagent = \"coder\"\nprompt = \"Make the change.\"\nverdicts = [\"pass\", \"fail\"]\n",
    );
    let admitted = admit_layers(LayerInputs {
        defaults: Config::default(),
        base,
        profile: None,
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("a named agent chart should admit without prescribed review steps");
    assert_eq!(
        admitted.config().workflows["custom"].steps[0]
            .agent
            .as_deref(),
        Some("coder")
    );
}

#[test]
fn valid_legacy_chart_trims_next_target_during_admission() {
    let env = TestEnv::default();
    let base = SourceInput::bytes(
        "base",
        false,
        b"[[pipeline.stages]]\nname = \"implement\"\nagent = \"claude\"\nprompt = \"Implement.\"\nnext = \" review \"\n[[pipeline.stages]]\nname = \"review\"\nagent = \"claude\"\nprompt = \"Review.\"\n",
    );
    let admitted = admit_layers(LayerInputs {
        defaults: Config::default(),
        base,
        profile: None,
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("legacy stage target whitespace is trimmed before semantic validation");
    assert_eq!(
        admitted.config().workflows["pipeline"].steps[0].next,
        Some(crate::config_workflow::Next::Step("review".to_string()))
    );
}

#[test]
fn reserved_pipeline_chart_is_rejected_in_each_file_layer() {
    let env = TestEnv::default();
    let reserved =
        b"[workflows.pipeline]\n[[workflows.pipeline.steps]]\nname = \"finish\"\nkind = \"land\"\n";
    let base_result = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, reserved),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &path_context(),
    });
    assert!(matches!(
        base_result,
        Err(ConfigAdmissionError::SchemaInvalid)
    ));

    let profile_result = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b""),
        profile: Some(SourceInput::bytes("profile", false, reserved)),
        env: &env,
        overrides: &[],
        paths: &path_context(),
    });
    assert!(matches!(
        profile_result,
        Err(ConfigAdmissionError::ProfileInvalid)
    ));
}

#[test]
fn reserved_pipeline_chart_is_rejected_in_cli_assignments_before_replacement() {
    let env = TestEnv::default();
    for overrides in [
        vec![
            "workflows.pipeline={}".to_string(),
            "workflows={}".to_string(),
        ],
        vec!["workflows={pipeline={}}".to_string()],
    ] {
        let result = admit_layers(LayerInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, b""),
            profile: None,
            env: &env,
            overrides: &overrides,
            paths: &path_context(),
        });
        assert!(matches!(result, Err(ConfigAdmissionError::CliInvalid)));
    }
}

#[test]
fn bounded_reader_accepts_limit_and_rejects_limit_plus_one() {
    let mut exact = Vec::with_capacity(crate::config_budget::MAX_SOURCE_BYTES);
    while exact.len() + 65 <= crate::config_budget::MAX_SOURCE_BYTES {
        exact.extend_from_slice(
            b"# bounded comment padding................................................\n",
        );
    }
    exact.resize(crate::config_budget::MAX_SOURCE_BYTES, b' ');
    exact[crate::config_budget::MAX_SOURCE_BYTES - 1] = b'\n';
    assert!(crate::config_budget::scan(&exact).is_ok());

    let env = TestEnv::default();
    let overrides = Vec::new();
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, &exact),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(
        admitted.is_ok(),
        "exact source budget must admit: {admitted:?}"
    );

    let too_large = vec![b' '; crate::config_budget::MAX_SOURCE_BYTES + 1];
    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, &too_large),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::Oversized)));
}

#[test]
fn scanner_ignores_structure_inside_all_toml_string_forms() {
    let body = b"basic = \"[[not-a-table]] { nested = true }\"\nliteral = '[this.is.not.depth]'\nmultiline_basic = \"\"\"{ [[ still text ]] }\"\"\"\nmultiline_literal = '''# not a comment\n[still text]'''\n";
    assert!(crate::config_budget::scan(body).is_ok());
}

#[test]
fn scanner_accepts_literal_quotes_before_multiline_terminators() {
    for quote in ['"', '\''] {
        for trailing_quotes in 3..=5 {
            let source = format!(
                "x = {}value{}\nnext = 1\n",
                quote.to_string().repeat(3),
                quote.to_string().repeat(trailing_quotes),
            );
            assert!(
                crate::config_budget::scan(source.as_bytes()).is_ok(),
                "{source:?}"
            );
            let parsed: toml::Value = toml::from_str(&source).unwrap();
            assert_eq!(parsed["x"].as_str().unwrap().len(), 5 + trailing_quotes - 3);
        }
    }
}

#[test]
fn scanner_rejects_line_depth_node_member_string_and_work_overages() {
    assert!(matches!(
        crate::config_budget::scan(&vec![b'a'; crate::config_budget::MAX_LINE_BYTES + 1]),
        Err(crate::config_budget::BudgetError::LineBytes)
    ));

    let depth = format!(
        "value = {}0{}\n",
        "[".repeat(crate::config_budget::MAX_DEPTH + 1),
        "]".repeat(crate::config_budget::MAX_DEPTH + 1)
    );
    assert!(matches!(
        crate::config_budget::scan(depth.as_bytes()),
        Err(crate::config_budget::BudgetError::Depth)
    ));

    let mut string = String::from("value = \"\"\"\n");
    for _ in 0..(crate::config_budget::MAX_STRING_BYTES / 128 + 1) {
        string.push_str(&"x".repeat(128));
        string.push('\n');
    }
    string.push_str("\"\"\"\n");
    assert!(matches!(
        crate::config_budget::scan(string.as_bytes()),
        Err(crate::config_budget::BudgetError::StringBytes)
    ));

    let mut members = String::from("values = [\n");
    for _ in 0..crate::config_budget::MAX_MEMBERS + 1 {
        members.push_str("1,\n");
    }
    members.push_str("]\n");
    assert!(matches!(
        crate::config_budget::scan(members.as_bytes()),
        Err(crate::config_budget::BudgetError::Members)
    ));

    let mut nodes = String::new();
    for array in 0..4 {
        writeln!(nodes, "values{array} = [").expect("writing to String cannot fail");
        for index in 0..crate::config_budget::MAX_MEMBERS {
            nodes.push_str("1,");
            if index % 100 == 0 {
                nodes.push('\n');
            }
        }
        nodes.push_str("]\n");
    }
    assert!(matches!(
        crate::config_budget::scan(nodes.as_bytes()),
        Err(crate::config_budget::BudgetError::Nodes)
    ));
}

#[test]
fn scanner_resets_statement_depth_and_counts_root_and_inline_members() {
    let deep_key = (0..=crate::config_budget::MAX_DEPTH)
        .map(|index| format!("k{index}"))
        .collect::<Vec<_>>()
        .join(".");
    let body = format!("first = 1\n{deep_key} = 2\n");
    assert!(matches!(
        crate::config_budget::scan(body.as_bytes()),
        Err(crate::config_budget::BudgetError::Depth)
    ));

    let quoted = "[\"a.b\".x]\nvalue = 1\n";
    assert!(crate::config_budget::scan(quoted.as_bytes()).is_ok());

    let nested = format!(
        "value = {}0{}\n",
        "[".repeat(crate::config_budget::MAX_DEPTH - 1),
        "]".repeat(crate::config_budget::MAX_DEPTH)
    );
    assert!(crate::config_budget::scan(nested.as_bytes()).is_ok());
    assert!(crate::config_budget::scan(b"value = [[0]]\n").is_ok());

    let mut root = String::new();
    for index in 0..=crate::config_budget::MAX_MEMBERS {
        writeln!(root, "k{index} = 1").expect("writing to String cannot fail");
    }
    assert!(matches!(
        crate::config_budget::scan(root.as_bytes()),
        Err(crate::config_budget::BudgetError::Members)
    ));

    let mut table = String::from("[members]\n");
    for index in 0..=crate::config_budget::MAX_MEMBERS {
        writeln!(table, "k{index} = 1").expect("writing to String cannot fail");
    }
    assert!(matches!(
        crate::config_budget::scan(table.as_bytes()),
        Err(crate::config_budget::BudgetError::Members)
    ));

    let inline = "value = { first = 1, second = 2 }\n";
    assert!(crate::config_budget::scan(inline.as_bytes()).is_ok());
}

#[test]
fn scanner_accepts_physical_line_edge_inside_valid_multiline_string() {
    let exact = format!(
        "value = \"\"\"\n{}\n\"\"\"\n",
        "x".repeat(crate::config_budget::MAX_LINE_BYTES)
    );
    assert!(crate::config_budget::scan(exact.as_bytes()).is_ok());
    let over = format!(
        "value = \"\"\"\n{}\n\"\"\"\n",
        "x".repeat(crate::config_budget::MAX_LINE_BYTES + 1)
    );
    assert!(matches!(
        crate::config_budget::scan(over.as_bytes()),
        Err(crate::config_budget::BudgetError::LineBytes)
    ));
}

#[test]
fn scanner_counts_multiline_delimiters_as_physical_line_bytes() {
    let exact = format!(
        "x = \"\"\"{}\"\"\"\n",
        "x".repeat(crate::config_budget::MAX_LINE_BYTES - 10)
    );
    assert!(crate::config_budget::scan(exact.as_bytes()).is_ok());

    let over = format!(
        "x = \"\"\"{}\"\"\"\n",
        "x".repeat(crate::config_budget::MAX_LINE_BYTES - 9)
    );
    assert_eq!(
        crate::config_budget::scan(over.as_bytes()),
        Err(crate::config_budget::BudgetError::LineBytes)
    );
}

#[test]
fn scanner_accumulates_table_path_dotted_key_and_inline_depth() {
    let table_path = (0..32).map(|_| "table").collect::<Vec<_>>().join(".");
    let key = (0..33).map(|_| "key").collect::<Vec<_>>().join(".");
    assert_eq!(
        crate::config_budget::scan(format!("[{table_path}]\n{key} = 1\n").as_bytes()),
        Err(crate::config_budget::BudgetError::Depth)
    );

    let key_at_limit = (0..32).map(|_| "key").collect::<Vec<_>>().join(".");
    assert!(
        crate::config_budget::scan(format!("[{table_path}]\n{key_at_limit} = 1\n").as_bytes())
            .is_ok()
    );

    let quoted = (0..32).map(|_| "key").collect::<Vec<_>>().join(".");
    assert!(
        crate::config_budget::scan(
            format!("value = {{ \"a.b\" = {{ {quoted} = 1 }} }}\n").as_bytes()
        )
        .is_ok()
    );

    let sibling = format!(
        "[{}a]\nx = 1\n[{}b]\ny = 1\n",
        "p.".repeat(40),
        "q.".repeat(40)
    );
    assert!(crate::config_budget::scan(sibling.as_bytes()).is_ok());

    let table_and_arrays = format!(
        "[{}z]\nx = {}1{}\n",
        "a.".repeat(62),
        "[".repeat(10),
        "]".repeat(10)
    );
    assert_eq!(
        crate::config_budget::scan(table_and_arrays.as_bytes()),
        Err(crate::config_budget::BudgetError::Depth)
    );

    let outer_and_inline = format!("{}v = {{ {}w = 1 }}\n", "a.".repeat(40), "b.".repeat(40));
    assert_eq!(
        crate::config_budget::scan(outer_and_inline.as_bytes()),
        Err(crate::config_budget::BudgetError::Depth)
    );
}

#[test]
fn scanner_counts_array_values_not_commas_or_trailing_delimiters() {
    let exact_no_trailing = format!(
        "values = [\n{}\n]\n",
        std::iter::repeat_n("1", crate::config_budget::MAX_MEMBERS)
            .collect::<Vec<_>>()
            .join(",\n")
    );
    assert!(crate::config_budget::scan(exact_no_trailing.as_bytes()).is_ok());

    let exact_trailing = format!(
        "values = [\n{}\n]\n",
        "1,\n".repeat(crate::config_budget::MAX_MEMBERS)
    );
    assert!(crate::config_budget::scan(exact_trailing.as_bytes()).is_ok());

    let over = format!(
        "values = [\n{}\n]\n",
        std::iter::repeat_n("1", crate::config_budget::MAX_MEMBERS + 1)
            .collect::<Vec<_>>()
            .join(",\n")
    );
    assert_eq!(
        crate::config_budget::scan(over.as_bytes()),
        Err(crate::config_budget::BudgetError::Members)
    );
}

#[test]
fn valid_composition_records_precedence_and_compatibility_trace() {
    let base = b"workspaces_dir = \"base/\"\nbranch_prefix = \"base/\"\n";
    let profile = b"projects_dir = \"profile/\"\nbranch_prefix = \"profile/\"\n";
    let mut env = TestEnv::default();
    env.0.insert("THEGN_BRANCH_PREFIX".into(), "env/".into());
    let overrides = vec!["branch_prefix=cli/".to_string()];
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, base),
        profile: Some(SourceInput::bytes("profile", true, profile)),
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("valid complete composition");

    assert_eq!(admitted.config().branch_prefix, "cli/");
    assert_eq!(admitted.config().workspaces_dir, "profile/");
    assert_eq!(admitted.health(), AdmissionHealth::Healthy);
    assert_eq!(
        admitted.revision().normalization_version,
        NORMALIZATION_VERSION
    );
    assert!(
        admitted
            .trace()
            .entries()
            .iter()
            .any(|entry| entry.layer == LayerKind::Profile)
    );
    assert!(
        admitted
            .trace()
            .entries()
            .iter()
            .any(|entry| entry.layer == LayerKind::Environment)
    );
}

#[test]
fn captured_path_context_is_part_of_deterministic_admission_revision() {
    let env = TestEnv::default();
    let overrides = Vec::new();
    let host_snapshot = hosts();
    let first_paths = path_context();
    let first = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"workspaces_dir = \"~/workspaces\"\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &first_paths,
    })
    .expect("captured paths admit");
    let second = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"workspaces_dir = \"~/workspaces\"\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &first_paths,
    })
    .expect("same captured paths remain deterministic");
    assert_eq!(first.revision().digest, second.revision().digest);
    assert_eq!(first.config().workspaces_dir, "/captured/home/workspaces");

    let other_paths = PathExpansionContext::from_home(std::path::PathBuf::from("/other/home"));
    let other = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"workspaces_dir = \"~/workspaces\"\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &other_paths,
    })
    .expect("different captured path context admits");
    assert_ne!(first.revision().digest, other.revision().digest);
}

#[test]
fn path_expansion_budget_refuses_aggregate_roots_and_pin_cwds_before_normalizing() {
    let mut cfg = Config {
        repo_roots: vec!["~".into(); crate::host_config_checked::MAX_CONTAINER],
        ..Config::default()
    };
    cfg.pins.push(crate::config::Pin {
        name: "pin".into(),
        command: "echo".into(),
        scope: crate::config::PinScope::Global,
        workspace: None,
        cwd: Some("~/private".into()),
        start: crate::config::PinStart::Lazy,
        restart: crate::config::PinRestart::Never,
        singleton: false,
        location: crate::config::PinLocation::Tab,
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        label: None,
        ratio: None,
        corner: crate::config::PinCorner::BottomRight,
        corner_width: None,
        corner_height: None,
    });
    let paths = PathExpansionContext::from_home(std::path::PathBuf::from(format!(
        "/{}",
        "h".repeat(crate::config_budget::MAX_CONTEXT_BYTES - 1)
    )));

    assert!(matches!(
        check_path_expansion_budget(&cfg, &paths),
        Err(ConfigAdmissionError::Oversized)
    ));
}

#[test]
fn path_expansion_budget_allows_small_paths_and_counts_implicit_repo_root() {
    let paths = path_context();
    let mut cfg = Config::default();
    // Normalize the non-path defaults first so the projection comparison
    // measures the path changes this budget is responsible for.
    cfg.post_process_pure(&paths);
    cfg.workspaces_dir = "workspace-directory".into();
    cfg.repo_roots.clear();
    cfg.pins.push(crate::config::Pin {
        name: "pin".into(),
        command: "echo".into(),
        scope: crate::config::PinScope::Global,
        workspace: None,
        cwd: Some("~/project".into()),
        start: crate::config::PinStart::Lazy,
        restart: crate::config::PinRestart::Never,
        singleton: false,
        location: crate::config::PinLocation::Tab,
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        label: None,
        ratio: None,
        corner: crate::config::PinCorner::BottomRight,
        corner_width: None,
        corner_height: None,
    });
    assert!(check_path_expansion_budget(&cfg, &paths).is_ok());

    let projection = projected_path_expansion_size(&cfg, &paths).unwrap();
    let mut normalized = cfg.clone();
    normalized.post_process_pure(&paths);
    let serialized_len = bounded_serialized_config(&normalized).unwrap().len();
    assert!(
        serialized_len <= projection,
        "normalized config is {serialized_len} bytes, projection is {projection}"
    );
}

#[test]
fn path_expansion_budget_does_not_expand_user_tilde_paths() {
    assert_eq!(
        expanded_path_json_len("~user/project", "/captured/home").unwrap(),
        None
    );
}

#[test]
fn json_string_content_len_counts_escaped_characters() {
    let escaped = "\"\\\u{0008}\u{000c}\n\r\t\u{0000}\u{001f}é";
    assert_eq!(json_string_content_len(escaped).unwrap(), 28);
}

#[test]
fn path_expansion_budget_checks_size_arithmetic() {
    assert_eq!(
        projected_serialized_size(usize::MAX, 0, 1),
        Err(ConfigAdmissionError::Oversized)
    );
    assert_eq!(
        projected_serialized_size(1, 2, 0),
        Err(ConfigAdmissionError::Oversized)
    );
}

#[test]
fn blank_default_folder_override_is_semantically_invalid() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    for value in ["default_folder=''", "default_folder='   '"] {
        let overrides = vec![value.to_string()];
        let result = admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
            profile: None,
            env: &env,
            overrides: &overrides,
            hosts: &host_snapshot,
            paths: &path_context(),
        });
        assert!(
            matches!(&result, Err(ConfigAdmissionError::SemanticInvalid)),
            "override {value}: {result:?}"
        );
    }
}

#[test]
fn reserved_custom_command_hotkey_does_not_refuse_runtime_config() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[[git_commands]]\nkey = 'j'\ncommand = 'echo safe'\n",
        ),
        profile: None,
        env: &env,
        overrides: &[],
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("a reserved menu hotkey is advisory and must not refuse admission");
    assert_eq!(admitted.config().git_commands.len(), 1);
    assert_eq!(admitted.config().git_commands[0].command, "echo safe");
}

#[test]
fn cli_schema_is_checked_before_lenient_override_deserialization() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let cases = [
        ("picker=\"not-a-picker\"", ConfigAdmissionError::CliInvalid),
        // SemanticInvalid, not CliInvalid — and the difference is only about
        // WHICH check speaks first; both refuse the override.
        // `typed_semantic_errors` runs ahead of the schema walk in
        // `config_validate`, so now that `AppsConfig::validate` knows the tab
        // registry it rejects an unknown id before the schema enum is reached.
        // That is the better of the two errors: it can say the id is unknown
        // where a schema mismatch only says the value is not in an enum.
        //
        // The ordering this test is NAMED for is still pinned by the
        // `picker="not-a-picker"` case above, which no semantic check claims.
        (
            "apps.tab_order=[\"work\",\"observe-2\"]",
            ConfigAdmissionError::SemanticInvalid,
        ),
    ];
    for (override_value, expected) in cases {
        let overrides = vec![override_value.to_string()];
        let result = admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
            profile: None,
            env: &env,
            overrides: &overrides,
            hosts: &host_snapshot,
            paths: &path_context(),
        });
        assert!(
            matches!(&result, Err(error) if *error == expected),
            "override {override_value}: {result:?}"
        );
    }

    let overrides = vec!["keybinds.custom-action=\"ctrl-x\"".to_string()];
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("valid custom map key override");
    assert_eq!(
        admitted.config().keybinds.normal.get("custom-action"),
        Some(&"ctrl-x".to_string())
    );

    let overrides = vec!["apps.tab_order=[\"work\",\"plugin:a:b\"]".to_string()];
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("valid array override");
    assert_eq!(
        admitted.config().apps.tab_order,
        vec!["work".to_string(), "plugin:a:b".to_string()]
    );
}

#[test]
fn environment_is_captured_once_and_not_reopened_during_composition() {
    let env = CountingEnv {
        calls: Cell::new(0),
    };
    let overrides = Vec::new();
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"base/\"\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("captured environment admits");
    assert_eq!(admitted.config().branch_prefix, "captured/");
    assert_eq!(env.calls.get(), 1);
}

#[test]
fn captured_environment_freezes_absent_values_as_well_as_present_values() {
    let source = FlippingEnv {
        calls: Cell::new(0),
    };
    let captured = CapturedEnv::new(&source);
    assert_eq!(captured.get("THEGN_BRANCH_PREFIX"), None);
    assert_eq!(captured.get("THEGN_BRANCH_PREFIX"), None);
    assert_eq!(source.calls.get(), 1);
}

#[test]
fn only_absent_implicit_default_can_select_first_run_defaults() {
    let env = TestEnv::default();
    let overrides = Vec::new();
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::absent("default", false),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("implicit absent default is an explicit first-run outcome");
    assert_eq!(admitted.health(), AdmissionHealth::FirstRunDefault);

    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::absent("explicit", true),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(
        result,
        Err(ConfigAdmissionError::ExplicitPathMissing)
    ));
}

#[test]
fn invalid_profile_env_cli_schema_and_semantics_never_publish() {
    let env = TestEnv::default();
    let overrides = Vec::new();
    let host_snapshot = hosts();

    let profile_missing = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: Some(SourceInput::absent("profile", true)),
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(
        profile_missing,
        Err(ConfigAdmissionError::ProfileInvalid)
    ));

    for content in [
        SourceContent::Failure(SourceFailure::Unreadable),
        SourceContent::Failure(SourceFailure::InvalidUtf8),
        SourceContent::Bytes(b"= = broken\n"),
        SourceContent::Bytes(b"[sandbox]\nenabled = \"not-bool\"\n"),
    ] {
        let result = admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
            profile: Some(SourceInput {
                identity: "profile",
                explicit: true,
                content,
            }),
            env: &env,
            overrides: &overrides,
            hosts: &host_snapshot,
            paths: &path_context(),
        });
        assert!(matches!(result, Err(ConfigAdmissionError::ProfileInvalid)));
    }

    for (key, value) in [
        ("THEGN_SANDBOX_ENABLED", "not-a-bool"),
        ("THEGN_PICKER", "not-a-picker"),
        ("THEGN_REPO_SCAN_DEPTH", "not-a-number"),
    ] {
        let mut bad_env = TestEnv::default();
        bad_env.0.insert(key.into(), value.into());
        let result = admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
            profile: None,
            env: &bad_env,
            overrides: &overrides,
            hosts: &host_snapshot,
            paths: &path_context(),
        });
        assert!(matches!(
            result,
            Err(ConfigAdmissionError::EnvironmentInvalid)
        ));
    }

    let bad_cli = vec!["picker=not-a-picker".to_string()];
    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: None,
        env: &env,
        overrides: &bad_cli,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::CliInvalid)));

    let deep_cli = vec![format!(
        "{}.branch_prefix=value",
        (0..=crate::config_budget::MAX_DEPTH)
            .map(|index| format!("segment{index}"))
            .collect::<Vec<_>>()
            .join(".")
    )];
    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: None,
        env: &env,
        overrides: &deep_cli,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::Oversized)));

    let too_many_cli =
        vec!["branch_prefix=safe/".to_string(); crate::config_budget::MAX_CLI_ENTRIES + 1];
    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: None,
        env: &env,
        overrides: &too_many_cli,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::Oversized)));

    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        // A typo inside a security-relevant table still refuses; the
        // relaxed case (an unknown key elsewhere) has its own test.
        base: SourceInput::bytes("base", false, b"[sandbox]\ntypoed_key = true\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::SchemaInvalid)));

    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"[serve]\ncors_origins = [\"*\"]\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::SemanticInvalid)));
}

#[test]
fn revision_changes_for_sources_and_host_snapshot_without_exposing_secret_values() {
    let env = TestEnv::default();
    let overrides = Vec::new();
    let first_hosts = hosts();
    let first = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "/private/supersecret/config.toml",
            false,
            b"[issues.linear]\napi_key = \"supersecret\"\n",
        ),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &first_hosts,
        paths: &path_context(),
    })
    .expect("secret-bearing valid config still admits");
    let debug = format!("{first:?}");
    assert!(!debug.contains("supersecret"));
    assert!(!debug.contains("/private/"));
    let revision_debug = format!("{:?}", first.revision());
    assert!(!revision_debug.contains(&format!("{:?}", first.revision().digest)));
    assert!(!revision_debug.contains(&format!(
        "{:?}",
        first.revision().sources.base.content_digest
    )));
    let input_debug = format!(
        "{:?}",
        SourceInput::bytes("/private/supersecret/config.toml", false, b"supersecret")
    );
    assert!(!input_debug.contains("supersecret"));
    assert!(!input_debug.contains("/private/"));

    let second_hosts = HostDefinitionsSnapshot::from_captured_rows(
        68,
        vec![("workstation".into(), r#"{"reach":"local"}"#.into())],
    )
    .unwrap();
    let second = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"changed/\"\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &second_hosts,
        paths: &path_context(),
    })
    .expect("changed source and host snapshot admit");
    assert_ne!(first.revision().digest, second.revision().digest);
    assert_ne!(
        first.revision().sources.host_digest,
        second.revision().sources.host_digest
    );
}

#[test]
fn admission_channel_clamp() {
    let env = TestEnv::default();
    let overrides = Vec::new();
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[[agents]]\nname = \"agent\"\ncommand = \"claude\"\n\n[lead]\nagent = \"agent\"\n",
        ),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("config with Lead enabled should admit");

    let mut config = admitted.config().clone();
    let clamped = config.clamp_to_channel(crate::channel::Channel::Stable);

    assert_eq!(clamped, [crate::channel::Feature::Lead]);
    assert!(config.lead.is_none());
}

#[test]
fn failed_admission_never_constructs_an_admitted_config() {
    let env = TestEnv::default();
    let overrides = Vec::new();
    let host_snapshot = hosts();
    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"= = broken\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::ParseInvalid)));
}

#[test]
fn rejected_candidate_does_not_install_process_global_remote_policy() {
    // The claim under test is that admission — rejected OR accepted — leaves
    // the process-global tuning alone, so the check is simply that the value
    // does not move across it.
    //
    // It deliberately does NOT plant a sentinel first. `set_ssh_tune` is
    // first-set-wins by design (see `remote_tune::set_ssh_tune`), so under
    // `cargo test`'s SHARED process — which is what `just coverage` runs,
    // unlike nextest's process-per-test — planting one is a silent no-op the
    // moment any other test has loaded a config, and so is the "restore" that
    // used to close this test. The assertion then turned on which test ran
    // first. Comparing before against after proves the same property and does
    // not care.
    let before = crate::remote_tune::ssh_tune();

    let env = TestEnv::default();
    let overrides = Vec::new();
    let host_snapshot = hosts();
    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[remote]\nkeepalive_interval_secs = 9\n[serve]\ncors_origins = [\"*\"]\n",
        ),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    });
    assert!(matches!(result, Err(ConfigAdmissionError::SemanticInvalid)));
    assert_eq!(
        crate::remote_tune::ssh_tune(),
        before,
        "a rejected candidate moved the process-global tuning"
    );

    let valid = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"[remote]\nkeepalive_interval_secs = 9\n"),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("pure admission of valid policy");
    assert_eq!(valid.config().remote.keepalive_interval_secs, 9);
    assert_eq!(
        crate::remote_tune::ssh_tune(),
        before,
        "admission installed the process-global tuning; only an explicit \
         `RemoteConfig::install` may"
    );
}

#[cfg(unix)]
#[test]
fn admission_refuses_lossy_captured_home_identity() {
    use std::os::unix::ffi::OsStringExt;
    let paths = PathExpansionContext::from_home(std::path::PathBuf::from(
        std::ffi::OsString::from_vec(b"/home/non-utf8-\xff".to_vec()),
    ));
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let result = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::absent("base", false),
        profile: None,
        env: &env,
        overrides: &[],
        hosts: &host_snapshot,
        paths: &paths,
    });
    assert!(matches!(result, Err(ConfigAdmissionError::InvalidUtf8)));
}

#[test]
fn compatibility_diagnostics_are_bounded_by_bytes_as_well_as_count() {
    // A wide legacy workspace table produces one compatibility diagnostic per
    // child.  Keep the source under the scanner work cap while making each
    // diagnostic large enough to expose count-only retention.
    let slug = "s".repeat(900);
    let mut source = String::new();
    for index in 0..crate::config_budget::MAX_DIAGNOSTICS {
        writeln!(source, "[workspace.\"{slug}{index:03}\"]")
            .expect("writing to String cannot fail");
    }
    let normalized = crate::config_compat::normalize_admission(&source)
        .expect("wide compatibility source remains within source/serialization budgets");
    assert!(normalized.diagnostics.len() <= crate::config_budget::MAX_DIAGNOSTICS);
    assert!(
        normalized
            .diagnostics
            .iter()
            .all(|message| message.len() <= crate::config_budget::MAX_DIAGNOSTIC_BYTES)
    );
    let total = normalized
        .diagnostics
        .iter()
        .map(String::len)
        .sum::<usize>();
    assert!(
        total <= crate::config_budget::MAX_DIAGNOSTICS * crate::config_budget::MAX_DIAGNOSTIC_BYTES
    );
}

/// Display/telemetry values the runtime has always clamped or defaulted keep
/// that behavior (main started with `metrics.timeout_ms = 50`), but each is
/// named as a warning instead of refusing startup or disappearing silently.
#[test]
fn previously_clamped_values_clamp_with_a_named_warning() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    for (body, key) in [
        (&b"[metrics]\ntimeout_ms = 50\n"[..], "metrics.timeout_ms"),
        (
            &b"[metrics]\ninterval_secs = 0.5\n"[..],
            "metrics.interval_secs",
        ),
        (
            &b"[clipboard]\nkeep_hours = 0\n"[..],
            "clipboard.keep_hours",
        ),
        (&b"[bars]\ndate_format = \"%Q\"\n"[..], "bars.date_format"),
    ] {
        let admitted = admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, body),
            profile: None,
            env: &env,
            overrides: &[],
            hosts: &host_snapshot,
            paths: &path_context(),
        })
        .unwrap_or_else(|error| panic!("{key}: {error}"));
        assert!(
            admitted
                .trace()
                .diagnostics()
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Warning && d.message.starts_with(key)),
            "{key} must be named: {:?}",
            admitted.trace().diagnostics()
        );
    }
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"[metrics]\ntimeout_ms = 50\n"),
        profile: None,
        env: &env,
        overrides: &[],
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .unwrap();
    assert_eq!(admitted.config().metrics.timeout_ms, 100);
}

/// THE-428: an out-of-range float display setting used to load; it must keep
/// loading (startup is never refused) and carry a warning naming key and value.
#[test]
fn out_of_range_usage_percent_is_admitted_with_a_warning() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"[usage]\nwarn_percent = 101\n"),
        profile: None,
        env: &env,
        overrides: &[],
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .unwrap_or_else(|error| panic!("usage.warn_percent = 101 must be admitted: {error}"));
    assert_eq!(admitted.config().usage.warn_percent, 101.0);
    assert!(
        admitted.trace().diagnostics().iter().any(|d| {
            d.severity == DiagnosticSeverity::Warning
                && d.message.starts_with("usage.warn_percent = 101")
                && d.message.contains("0..=100")
        }),
        "{:?}",
        admitted.trace().diagnostics()
    );
}

/// A selected profile whose overlay file does not exist is an empty layer
/// (nothing creates one); an explicit missing source stays an error.
#[test]
fn absent_selected_profile_overlay_is_an_empty_layer() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: Some(SourceInput::absent("profile", false)),
        env: &env,
        overrides: &[],
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("absent overlay admits");
    assert_eq!(admitted.config().branch_prefix, "safe/");
    assert!(
        !admitted
            .trace()
            .entries()
            .iter()
            .any(|entry| entry.layer == LayerKind::Profile)
    );
}

/// Layers are admitted once; composing hosts onto them equals one-shot
/// admission.
#[test]
fn staged_layers_with_hosts_equal_one_shot_admission() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let one_shot = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: None,
        env: &env,
        overrides: &[],
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .unwrap();
    let staged = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .unwrap()
    .with_hosts(&host_snapshot)
    .unwrap();
    assert_eq!(one_shot.revision(), staged.revision());
}

/// A refusal names its source and key path (never the value) so the
/// startup error is actionable; before this the message was category-only.
#[test]
fn rejection_detail_names_source_and_key_without_values() {
    let clean = TestEnv::default();
    let base = |body: &'static [u8]| SourceInput::bytes("base", false, body);
    let detail = |base_input, env: &TestEnv, overrides: &[String]| {
        rejection_detail(&LayerInputs {
            defaults: Config::default(),
            base: base_input,
            profile: None,
            env,
            overrides,
            paths: &path_context(),
        })
    };
    let file = detail(base(b"picker = \"sideways\"\n"), &clean, &[]).expect("file detail");
    assert!(file.starts_with("config file:"), "{file}");
    assert!(file.contains("picker"), "{file}");

    let mut env = TestEnv::default();
    env.0
        .insert("THEGN_SANDBOX_ENABLED".into(), "canary-not-bool".into());
    let env_detail = detail(base(b""), &env, &[]).expect("env detail");
    assert!(env_detail.contains("THEGN_SANDBOX_ENABLED"), "{env_detail}");
    assert!(!env_detail.contains("canary"), "{env_detail}");

    let cli =
        detail(base(b""), &clean, &["picker=\"canary-picker\"".to_string()]).expect("cli detail");
    assert!(cli.starts_with("--set picker"), "{cli}");
    assert!(!cli.contains("canary"), "{cli}");

    let profile = rejection_detail(&LayerInputs {
        defaults: Config::default(),
        base: base(b""),
        profile: Some(SourceInput::bytes("profile", false, b"picker = [")),
        env: &clean,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("profile detail");
    assert!(profile.starts_with("profile overlay:"), "{profile}");

    assert_eq!(
        detail(base(b"branch_prefix = \"ok/\"\n"), &clean, &[]),
        None
    );
}

#[test]
fn unknown_grant_kind_refusal_names_field_and_line_without_value() {
    let body = br#"[mcp_servers.git]
command = ["npx"]
grants = [{ kind = "npm-install", scope = "**" }]
"#;
    let detail = rejection_detail(&LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, body),
        profile: None,
        env: &TestEnv::default(),
        overrides: &[],
        paths: &path_context(),
    })
    .expect("unknown grant kind refusal detail");

    assert!(
        detail.contains("mcp_servers.git.grants[0].kind"),
        "{detail}"
    );
    assert!(detail.contains("line 3"), "{detail}");
    assert!(!detail.contains("npm-install"), "{detail}");
}

#[test]

fn rejection_detail_preserves_quoted_separator_keys_and_location() {
    let env = TestEnv::default();
    let detail = rejection_detail(&LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"[env.\"x: y\"]\nhots = \"secret-value\"\n"),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("invalid environment key detail");
    // The key is printed with `char::escape_default`, so its quotes stay
    // escaped in the admission detail.
    assert!(detail.contains(r#"env.\"x: y\".hots"#), "{detail}");
    assert!(detail.contains("(line 2, column 8)"), "{detail}");
    assert!(!detail.contains("secret-value"), "{detail}");
}

#[test]
fn rejection_detail_names_spend_cap_and_price_rate_keys() {
    let clean = TestEnv::default();
    let detail = |body: &'static [u8]| {
        rejection_detail(&LayerInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, body),
            profile: None,
            env: &clean,
            overrides: &[],
            paths: &path_context(),
        })
    };
    let cap = detail(b"[placement]\nmax_monthly_spend = -1.0\n").expect("cap detail");
    assert!(cap.starts_with("config file:"), "{cap}");
    assert!(
        cap.contains("placement.max_monthly_spend: invalid value"),
        "{cap}"
    );
    assert!(cap.contains("(line 2,"), "{cap}");

    let rate = detail(b"[placement.price]\n\"hetzner:cx32\" = -0.5\n").expect("price detail");
    assert!(
        rate.contains(r#"placement.price.\"hetzner:cx32\": invalid value"#),
        "{rate}"
    );
    assert!(rate.contains("(line 2,"), "{rate}");

    // Finite non-negative values — including explicit zero — admit.
    let paths = path_context();
    admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[placement]\nmax_monthly_spend = 0.0\n[placement.price]\n\"hetzner:cx32\" = 0.0\nhetzner = 12.5\n",
        ),
        profile: None,
        env: &clean,
        overrides: &[],
        paths: &paths,
    })
    .expect("finite non-negative spend cap and price rates admit");
}

#[test]
fn rejection_detail_keeps_ssh_destination_key_and_redacts_value() {
    let env = TestEnv::default();
    let detail = rejection_detail(&LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[sandbox.remote]\nhost = \"-oProxyCommand=id\"\n",
        ),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("invalid SSH destination detail");
    assert!(detail.contains("sandbox.remote.host"), "{detail}");
    assert!(detail.contains("(line 2, column 8)"), "{detail}");
    assert!(!detail.contains("ProxyCommand"), "{detail}");
}

#[test]
fn rejection_detail_names_semantically_invalid_client_scope_override() {
    let clean = TestEnv::default();
    let overrides = ["client.scope.media=both".to_string()];
    let detail = rejection_detail(&LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b""),
        profile: None,
        env: &clean,
        overrides: &overrides,
        paths: &path_context(),
    })
    .expect("invalid client scope override detail");
    assert!(detail.contains("client.scope.media"), "{detail}");
    assert!(!detail.contains("=both"), "{detail}");
}

#[test]
fn rejection_detail_names_invalid_spend_override() {
    let clean = TestEnv::default();
    for (override_value, expected) in [
        (
            "placement.max_monthly_spend=-5.0",
            "--set placement.max_monthly_spend:",
        ),
        (
            "placement.price.hetzner:cx32=-0.5",
            "--set placement.price.hetzner:cx32:",
        ),
    ] {
        let overrides = [override_value.to_string()];
        let paths = path_context();
        let inputs = || LayerInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, b""),
            profile: None,
            env: &clean,
            overrides: &overrides,
            paths: &paths,
        };
        assert!(
            matches!(
                admit_layers(inputs()),
                Err(ConfigAdmissionError::SemanticInvalid)
            ),
            "{override_value}"
        );
        let detail = rejection_detail(&inputs()).expect("invalid spend override detail");
        assert!(detail.starts_with(expected), "{override_value}: {detail}");
        assert!(
            !detail.contains("configuration:"),
            "{override_value}: {detail}"
        );
    }
}

#[test]
fn rejection_detail_checks_semantics_after_all_cli_overrides() {
    let env = TestEnv::default();
    let overrides = [
        "client.scope.media=both".to_string(),
        "client.scope.media=server".to_string(),
        "picker=sideways".to_string(),
    ];
    let paths = path_context();
    let inputs = || LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b""),
        profile: None,
        env: &env,
        overrides: &overrides,
        paths: &paths,
    };

    assert!(matches!(
        admit_layers(inputs()),
        Err(ConfigAdmissionError::CliInvalid)
    ));
    let detail = rejection_detail(&inputs()).expect("invalid picker override detail");
    assert!(detail.contains("picker"), "{detail}");
    assert!(!detail.contains("client.scope.media"), "{detail}");
}

/// THE-3340: a `--set` into a map entry declared by config.toml (or the
/// profile overlay), e.g. `[env.dev.sandbox]`, is valid — `admit_layers` checks it against the composed
/// candidate — so `rejection_detail` must not blame it just because the bare
/// defaults lack that map key.
#[test]
fn rejection_detail_checks_set_against_composed_file_layers() {
    let clean = TestEnv::default();
    let overrides = ["env.dev.sandbox.backend=docker".to_string()];
    let detail = |base: &'static [u8], profile: Option<&'static [u8]>| {
        rejection_detail(&LayerInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, base),
            profile: profile.map(|body| SourceInput::bytes("profile", false, body)),
            env: &clean,
            overrides: &overrides,
            paths: &path_context(),
        })
    };
    // The override really is admissible against the composed candidate.
    admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"[env.dev.sandbox]\nbackend = \"podman\"\n"),
        profile: None,
        env: &clean,
        overrides: &overrides,
        paths: &path_context(),
    })
    .expect("--set into a declared env entry admits");
    assert_eq!(
        detail(b"[env.dev.sandbox]\nbackend = \"podman\"\n", None),
        None
    );
    assert_eq!(
        detail(b"", Some(b"[env.dev.sandbox]\nbackend = \"podman\"\n")),
        None
    );
    // Without the declaration the key is still unresolvable and named.
    let unresolved = detail(b"", None).expect("undeclared env entry detail");
    assert!(
        unresolved.starts_with("--set env.dev.sandbox.backend"),
        "{unresolved}"
    );
}

/// THE-3340: an oversized `THEGN_*` value makes `admit_layers` refuse with
/// `Oversized`; the detail must name the environment, not return None.
#[test]
fn rejection_detail_names_environment_budget_refusal() {
    let mut env = TestEnv::default();
    env.0.insert(
        "THEGN_SANDBOX_ENABLED".into(),
        "x".repeat(crate::config_budget::MAX_ENV_VALUE_BYTES + 1),
    );
    let paths = path_context();
    let inputs = || LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b""),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &paths,
    };
    assert!(matches!(
        admit_layers(inputs()),
        Err(ConfigAdmissionError::Oversized)
    ));
    let detail = rejection_detail(&inputs()).expect("environment budget detail");
    assert!(detail.starts_with("environment:"), "{detail}");
    assert!(detail.contains("size limit"), "{detail}");
    assert!(!detail.contains("xxxx"), "{detail}");
}

/// THE-3340: a transient read failure on the profile overlay stays a
/// retryable `TransientIo`, not a permanent `ProfileInvalid`.
#[test]
fn profile_transient_io_is_not_reported_as_profile_invalid() {
    let env = TestEnv::default();
    let result = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b""),
        profile: Some(SourceInput {
            identity: "profile",
            explicit: false,
            content: SourceContent::Failure(SourceFailure::TransientIo),
        }),
        env: &env,
        overrides: &[],
        paths: &path_context(),
    });
    assert!(
        matches!(result, Err(ConfigAdmissionError::TransientIo)),
        "{result:?}"
    );
}

/// One shared config.toml is read by builds of different ages. An unknown key
/// in a security-relevant table still refuses (an ignored policy key can mean
/// policy silently not applied); anywhere else it is an ignorable warning, so
/// a newer build's key cannot brick an older build.
#[test]
fn unknown_keys_refuse_only_in_security_relevant_tables() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let admit_body = |body: &'static [u8]| {
        admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, body),
            profile: None,
            env: &env,
            overrides: &[],
            hosts: &host_snapshot,
            paths: &path_context(),
        })
    };
    for body in [
        &b"[sandbox]\nunknown_policy_knob = true\n"[..],
        &b"[merge_queue]\nunknown_gate = \"x\"\n"[..],
        &b"[database]\nunknown_authority = \"any\"\n"[..],
        &b"[network]\nunknown_mode = 1\n"[..],
        &b"[[agents]]\nname = \"a\"\ncommand = \"a\"\nunknown_permission = true\n"[..],
    ] {
        assert!(
            matches!(
                admit_body(body),
                Err(ConfigAdmissionError::SchemaInvalid | ConfigAdmissionError::SemanticInvalid)
            ),
            "{}: a security-relevant unknown key must refuse",
            String::from_utf8_lossy(body)
        );
    }
    for body in [
        &b"[ui]\nnewer_build_knob = true\n"[..],
        &b"[bars]\nnewer_build_knob = 3\n"[..],
        &b"newer_top_level_table_from_a_newer_build = { a = 1 }\n"[..],
    ] {
        let admitted = admit_body(body)
            .unwrap_or_else(|error| panic!("{}: {error}", String::from_utf8_lossy(body)));
        assert!(
            admitted.trace().diagnostics().iter().any(|diagnostic| {
                diagnostic.kind == DiagnosticKind::UnknownKey
                    && diagnostic.severity == DiagnosticSeverity::Warning
            }),
            "{}: must warn: {:?}",
            String::from_utf8_lossy(body),
            admitted.trace().diagnostics()
        );
    }
}

/// The security split lives at the call site: the host-row decoder and every
/// other schema consumer still refuse every unknown key.
#[test]
fn only_the_configuration_layers_relax_unknown_keys() {
    use crate::config_validate::{UnknownKeys, is_security_relevant_path, split_unknown_keys};
    assert!(is_security_relevant_path("sandbox.knob"));
    assert!(is_security_relevant_path("env.dev.provider.knob"));
    assert!(is_security_relevant_path("agents[0].knob"));
    assert!(!is_security_relevant_path("ui.knob"));
    // A bare root key is the "newer build added a table" case.
    assert!(!is_security_relevant_path("brand_new_table"));
    let messages = vec![
        "ui.knob: unknown key".to_string(),
        "sandbox.knob: unknown key".to_string(),
    ];
    let (errors, warnings) = split_unknown_keys(messages.clone(), UnknownKeys::Reject);
    assert_eq!(errors.len(), 2);
    assert!(warnings.is_empty());
    let (errors, warnings) = split_unknown_keys(messages, UnknownKeys::RejectSecurityRelevant);
    assert_eq!(errors, ["sandbox.knob: unknown key"]);
    assert_eq!(warnings.len(), 1);
    // The strict host-row decoder is not on the relaxed path.
    let row = serde_json::json!({"reach": "ssh", "unknown_row_field": 1});
    assert!(
        !crate::config_validate::validate_schema_value_with_root(
            &row,
            &crate::schema_compat::RootSchema::for_type::<crate::host_config::HostConfig>(),
        )
        .is_empty()
    );
}

/// The EFFECTIVE (post-processed) candidate is validated too: tilde
/// expansion, injected defaults and clamps must not produce a config the
/// runtime uses but nothing ever validated.
#[test]
fn the_post_processed_candidate_is_validated() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let ((), events) = crate::config_validate::semantic_observation::capture(|| {
        admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, b"branch_prefix = \"safe/\"\n"),
            profile: None,
            env: &env,
            overrides: &[],
            hosts: &host_snapshot,
            paths: &path_context(),
        })
        .map(|_| ())
        .expect("valid candidate")
    });
    let passes = events
        .iter()
        .filter(|event| **event == "semantic_start")
        .count();
    assert!(
        passes >= 2,
        "the raw AND the post-processed candidate are validated: {events:?}"
    );
}

/// The per-project overlay carries accounts, hooks, sandbox mounts, both
/// queues, ci, autopilot, the MCP scope ceiling, env bundles, git and editor.
/// `[workspace.<slug>]` is normalized to `[project.<slug>]` BEFORE any schema
/// walk, so the protected name is the schema's (`project`) — the legacy
/// spelling alone protected nothing.
#[test]
fn project_overlay_unknown_keys_refuse_through_the_legacy_spelling_too() {
    use crate::config_validate::is_security_relevant_path;
    assert!(is_security_relevant_path("project.x.hooks.pre"));
    assert!(is_security_relevant_path("project.thegn.sandbox_mount"));
    assert!(is_security_relevant_path("workspace.x.hooks.pre"));

    let env = TestEnv::default();
    let host_snapshot = hosts();
    // Written with the legacy spelling, as the user's live config does.
    for body in [
        &b"[workspace.thegn]\nsandbox_mount = [\"/etc\"]\n"[..],
        &b"[project.thegn]\nsandbox_mount = [\"/etc\"]\n"[..],
        &b"[workspace.thegn.mcp_serve]\nscopes_v2 = [\"all\"]\n"[..],
    ] {
        let result = admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, body),
            profile: None,
            env: &env,
            overrides: &[],
            hosts: &host_snapshot,
            paths: &path_context(),
        });
        assert!(
            matches!(result, Err(ConfigAdmissionError::SchemaInvalid)),
            "{} must refuse, not warn",
            String::from_utf8_lossy(body)
        );
    }
}

/// A typo'd top-level security table ([sandboxx], [metric]) would otherwise
/// vanish with its whole contents: the nearest-key hint the walk already
/// computes makes it a refusal, while a genuinely new table — never within
/// the hint's edit distance — still only warns.
#[test]
fn a_typoed_security_table_refuses_but_a_new_table_warns() {
    let env = TestEnv::default();
    let host_snapshot = hosts();
    let admit_body = |body: &'static [u8]| {
        admit(AdmissionInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, body),
            profile: None,
            env: &env,
            overrides: &[],
            hosts: &host_snapshot,
            paths: &path_context(),
        })
    };
    for body in [
        &b"[sandboxx]\nenabled = true\n"[..],
        &b"[metric]\ninterval_secs = 5\n"[..],
    ] {
        assert!(
            matches!(admit_body(body), Err(ConfigAdmissionError::SchemaInvalid)),
            "{} is a typo of a security table",
            String::from_utf8_lossy(body)
        );
    }
    let admitted = admit_body(b"[telemetry_from_a_newer_build]\nknob = 1\n")
        .expect("an unrecognizable new table still only warns");
    assert!(
        admitted
            .trace()
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.kind == DiagnosticKind::UnknownKey)
    );
}

/// HUNT-core-14: admission validates `--set` with the same type-guided
/// coercion as the apply step, so a float field and a numeric-looking string
/// field are both admissible.
#[test]
fn cli_overrides_admit_float_and_numeric_looking_string_values() {
    let env = TestEnv::default();
    let overrides = vec![
        "metrics.interval_secs=2.5".to_string(),
        "base_branch=2024".to_string(),
        "default_folder=1.5".to_string(),
        "limits.test_nice=-5".to_string(),
    ];
    let host_snapshot = hosts();
    let admitted = admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b""),
        profile: None,
        env: &env,
        overrides: &overrides,
        hosts: &host_snapshot,
        paths: &path_context(),
    })
    .expect("typed overrides are admissible");
    assert_eq!(admitted.config().metrics.interval_secs, 2.5);
    assert_eq!(admitted.config().base_branch, "2024");
    assert_eq!(admitted.config().default_folder.as_deref(), Some("1.5"));
    assert_eq!(admitted.config().limits.test_nice, -5);
}

#[test]
fn cli_override_is_admitted_beside_a_kept_non_finite_display_float() {
    // `cpu_percent = nan` loads with a warning. `--set` round-trips the
    // candidate through JSON, which has no NaN, so an unrelated override used
    // to be refused as `CliInvalid`.
    let env = TestEnv::default();
    let paths = path_context();
    let base = b"[activity]\ncpu_percent = nan\n[stats]\nrefresh_rates = [1.0, inf]\n";
    let admit = |overrides: &[String]| {
        super::admit_layers(super::LayerInputs {
            defaults: Config::default(),
            base: super::SourceInput::bytes("base", false, base),
            profile: None,
            env: &env,
            overrides,
            paths: &paths,
        })
    };
    let admitted = admit(&["branch_prefix=x/".to_string()]).expect("unrelated --set is admitted");
    assert_eq!(admitted.config().branch_prefix, "x/");
    assert!(admitted.config().activity.cpu_percent.is_nan());
    assert_eq!(admitted.config().stats.refresh_rates[0], 1.0);
    assert!(admitted.config().stats.refresh_rates[1].is_infinite());

    // A sibling key in the same section leaves the kept value alone.
    let admitted = admit(&["activity.enabled=false".to_string()]).expect("sibling --set");
    assert!(!admitted.config().activity.enabled);
    assert!(admitted.config().activity.cpu_percent.is_nan());

    // An override OF the non-finite key wins over the file value.
    let admitted = admit(&[
        "activity.cpu_percent=5".to_string(),
        "stats.refresh_rates=[2.0]".to_string(),
    ])
    .expect("--set replaces the non-finite values");
    assert_eq!(admitted.config().activity.cpu_percent, 5.0);
    assert_eq!(admitted.config().stats.refresh_rates, [2.0]);

    // A whole-section assignment replaces the section, kept value included.
    let admitted = admit(&["activity={enabled=false}".to_string()]).expect("whole-section --set");
    assert!(!admitted.config().activity.enabled);
    assert_eq!(admitted.config().activity.cpu_percent, 3.0);

    // A genuinely invalid override beside the kept NaN is still the one named.
    let overrides = vec![
        "branch_prefix=x/".to_string(),
        "picker=nonsense".to_string(),
    ];
    assert_eq!(
        admit(&overrides).map(|_| ()),
        Err(super::ConfigAdmissionError::CliInvalid)
    );
    let detail = super::rejection_detail(&super::LayerInputs {
        defaults: Config::default(),
        base: super::SourceInput::bytes("base", false, base),
        profile: None,
        env: &env,
        overrides: &overrides,
        paths: &paths,
    })
    .expect("a detail names the refusal");
    assert!(detail.contains("picker"), "{detail}");
    assert!(!detail.contains("branch_prefix"), "{detail}");
}

#[test]
fn cli_override_with_an_empty_key_is_cli_invalid_not_oversized() {
    let env = TestEnv::default();
    let paths = path_context();
    let overrides = vec!["=5".to_string()];
    let inputs = || super::LayerInputs {
        defaults: Config::default(),
        base: super::SourceInput::absent("base", false),
        profile: None,
        env: &env,
        overrides: &overrides,
        paths: &paths,
    };
    assert_eq!(
        super::admit_layers(inputs()).map(|_| ()),
        Err(super::ConfigAdmissionError::CliInvalid)
    );
    let detail = super::rejection_detail(&inputs()).expect("a detail names the refusal");
    assert!(detail.starts_with("--set"), "{detail}");
}

#[test]
fn admission_accepts_workflow_next_string_and_conditional_rules() {
    let env = TestEnv::default();
    let source = br#"
[workflow]
default = "pipeline"

[workflows.named]
[[workflows.named.steps]]
name = "implement"
kind = "implement"
next = "gate"
[[workflows.named.steps]]
name = "gate"
kind = "gate"
tasks = ["check"]
next = [{ if = { label = "ready" }, goto = "land" }, { goto = "land" }]
[[workflows.named.steps]]
name = "land"
kind = "land"

[[tasks]]
name = "check"
command = "true"
"#;
    let result = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, source),
        profile: Some(SourceInput::bytes("profile", true, b"[workflow]\npaused = true\n")),
        env: &env,
        overrides: &["workflow.default=named".to_string()],
        paths: &path_context(),
    });
    assert!(
        result.is_ok(),
        "both supported next shapes should admit: {result:?}"
    );
}

#[test]
fn admission_preserves_legacy_pipeline_chart_through_unrelated_override() {
    let env = TestEnv::default();
    let overrides = ["update.check=true".to_string()];
    let result = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[[agents]]\nname='worker'\ncommand='claude'\n\n[[pipeline.stages]]\nname='code'\nagent='worker'\nprompt='Implement.'\n",
        ),
        profile: None,
        env: &env,
        overrides: &overrides,
        paths: &path_context(),
    })
    .expect("valid legacy chart plus unrelated override admits");
    let workflow = &result.config().workflows["pipeline"];
    assert!(workflow.reserved);
    assert_eq!(workflow.steps.len(), 1);
    assert_eq!(workflow.steps[0].name, "code");
    assert_eq!(workflow.steps[0].prompt.as_deref(), Some("Implement."));
    assert!(result.config().update.check.unwrap_or(false));
}

#[test]
fn admission_rebuilds_legacy_chart_after_profile_changes_pipeline_stages() {
    let env = TestEnv::default();
    let result = admit_layers(LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes(
            "base",
            false,
            b"[[agents]]\nname='worker'\ncommand='claude'\n\n[[pipeline.stages]]\nname='code'\nagent='worker'\nprompt='Implement.'\n",
        ),
        profile: Some(SourceInput::bytes(
            "profile",
            true,
            b"[[pipeline.stages]]\nname='review'\nagent='worker'\nprompt='Review.'\n",
        )),
        env: &env,
        overrides: &[],
        paths: &path_context(),
    })
    .expect("profile legacy chart admits");
    let workflow = &result.config().workflows["pipeline"];
    assert!(workflow.reserved);
    assert_eq!(workflow.steps.len(), 1);
    assert_eq!(workflow.steps[0].name, "review");
    assert_eq!(workflow.steps[0].prompt.as_deref(), Some("Review."));
}

#[test]
fn admission_rejects_user_pipeline_and_unknown_nested_workflow_fields() {
    let env = TestEnv::default();
    let sources: [&[u8]; 2] = [
        b"[workflows.pipeline]\n[[workflows.pipeline.steps]]\nname='user'\nkind='land'\n",
        b"[workflows.named]\n[[workflows.named.steps]]\nname='step'\nkind='land'\nunknown_nested=true\n",
    ];
    for source in sources {
        let result = admit_layers(LayerInputs {
            defaults: Config::default(),
            base: SourceInput::bytes("base", false, source),
            profile: None,
            env: &env,
            overrides: &[],
            paths: &path_context(),
        });
        assert!(
            matches!(
                result,
                Err(ConfigAdmissionError::SchemaInvalid | ConfigAdmissionError::SemanticInvalid)
            ),
            "invalid workflow configuration must be rejected: {result:?}"
        );
    }
}

#[test]
fn generated_config_schema_accepts_next_forms_and_rejects_invalid_next_shape() {
    let schema = crate::schema_compat::RootSchema::for_type::<Config>();
    let accepted = serde_json::json!({
        "workflows": { "named": { "steps": [
            { "name": "one", "kind": "agent", "next": "two" },
            { "name": "two", "kind": "gate", "next": [
                { "if": { "label": "ready" }, "goto": "land" },
                { "goto": "land" }
            ], "tasks": ["check"] },
            { "name": "land", "kind": "land" }
        ] } }
    });
    assert!(
        crate::config_validate::validate_schema_value_with_root(&accepted, &schema).is_empty()
    );

    let rejected = serde_json::json!({
        "workflows": { "named": { "steps": [
            { "name": "one", "kind": "agent", "next": [
                { "goto": "two" }
            ] }
        ] } }
    });
    let invalid_shape = serde_json::json!({
        "workflows": { "named": { "steps": [
            { "name": "one", "kind": "implement", "next": 7 }
        ] } }
    });
    assert!(crate::config_validate::validate_schema_value_with_root(&rejected, &schema).is_empty());
    assert!(
        !crate::config_validate::validate_schema_value_with_root(&invalid_shape, &schema).is_empty()
    );
}

fn admit_with_env(env: &TestEnv, overrides: &[String]) -> Result<AdmittedConfig, String> {
    let host_snapshot = hosts();
    let paths = path_context();
    admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b"[theme]\naccent = \"red\"\n"),
        profile: None,
        env,
        overrides,
        hosts: &host_snapshot,
        paths: &paths,
    })
    .map_err(|error| format!("{error:?}"))
}

#[test]
fn generic_env_is_admitted_between_the_file_and_set() {
    let mut env = TestEnv::default();
    let plain = admit_with_env(&env, &[]).unwrap();
    env.0.insert("THEGN__THEME__ACCENT".into(), "cyan".into());
    let admitted = admit_with_env(&env, &[]).unwrap();
    assert_eq!(admitted.config().theme.accent, "cyan");
    assert_ne!(
        plain.revision(),
        admitted.revision(),
        "the generic value is part of the environment identity"
    );
    let overridden = admit_with_env(&env, &["theme.accent=blue".to_string()]).unwrap();
    assert_eq!(overridden.config().theme.accent, "blue");
}

#[test]
fn an_invalid_generic_env_value_is_an_environment_refusal_named_without_its_value() {
    let mut env = TestEnv::default();
    env.0
        .insert("THEGN__UI__CONFIRM_QUIT".into(), "s3cret".into());
    assert_eq!(
        admit_with_env(&env, &[]).unwrap_err(),
        format!("{:?}", ConfigAdmissionError::EnvironmentInvalid)
    );
    let paths = path_context();
    let detail = rejection_detail(&LayerInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, b""),
        profile: None,
        env: &env,
        overrides: &[],
        paths: &paths,
    });
    assert_eq!(
        detail.as_deref(),
        Some("environment: THEGN__UI__CONFIRM_QUIT has an invalid value")
    );
}

/// The layers probe a fixed list of names about as long as the entry budget,
/// so only variables that are set may count against it.
#[test]
fn absent_variables_do_not_use_the_environment_entry_budget() {
    let env = TestEnv::default();
    let captured = CapturedEnv::new(&env);
    for index in 0..=config_budget::MAX_ENV_ENTRIES {
        assert_eq!(captured.get(&format!("ABSENT_{index}")), None);
    }
    let mut set = TestEnv::default();
    set.0.insert("PRESENT".into(), "yes".into());
    let captured = CapturedEnv {
        source: &set,
        ..captured
    };
    assert_eq!(captured.get("PRESENT").as_deref(), Some("yes"));
    assert!(!captured.budget_error());
}
