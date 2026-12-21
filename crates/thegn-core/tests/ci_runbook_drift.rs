//! Keep the self-hosted CI runbook aligned with the workflow's executable
//! triggers, runner selector, and opt-in jobs.

use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tree_sitter::{Node, Parser};

// A macro, not a const: `concat!` below only accepts literals.
macro_rules! runner_gate {
    () => {
        concat!(
            "github.event_name == 'workflow_dispatch' && ",
            "github.repository == 'blakeashleyjr/thegn' && ",
            "github.workflow_ref == 'blakeashleyjr/thegn/.github/workflows/ci.yml@refs/heads/main' && ",
            "github.ref == 'refs/heads/main' && github.workflow_sha == github.sha && ",
            "vars.CI_RUNNER_ISOLATION_READY == 'true' && vars.CI_RUNNER_APPROVED_ACTOR != '' && ",
            "github.actor == vars.CI_RUNNER_APPROVED_ACTOR && ",
            "github.triggering_actor == vars.CI_RUNNER_APPROVED_ACTOR"
        )
    };
}
const RUNNER_EXPRESSION: &str = concat!(
    "${{ fromJSON((",
    runner_gate!(),
    " && vars.CI_RUNS_ON) || '[\"ubuntu-latest\"]') }}"
);
const ENVIRONMENT_EXPRESSION: &str = concat!(
    "${{ ",
    runner_gate!(),
    " && 'self-hosted-ci' || 'github-hosted-ci' }}"
);

fn mapping_value<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object()?.get(key)
}

fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn self_hosted_ci_runbook_matches_workflow_policy() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workflow_path = root.join(".github/workflows/ci.yml");
    let workflow_text = std::fs::read_to_string(&workflow_path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", workflow_path.display()));
    let workflow: Value = serde_saphyr::from_str(&workflow_text)
        .unwrap_or_else(|error| panic!("cannot parse {}: {error}", workflow_path.display()));
    let runbook_path = root.join("docs/self-hosted-ci.md");
    let runbook = std::fs::read_to_string(&runbook_path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", runbook_path.display()));
    let runbook = normalized(&runbook);

    // serde-saphyr is YAML 1.2: the unquoted GitHub Actions key `on` stays the
    // string "on" (a YAML 1.1 parser would have resolved it to `true`).
    let triggers = mapping_value(&workflow, "on").expect("workflow must declare an `on` mapping");
    let trigger_names: Vec<&str> = triggers
        .as_object()
        .expect("workflow triggers must be a mapping")
        .keys()
        .map(String::as_str)
        .collect();
    let dispatch_only = trigger_names.len() == 1 && trigger_names[0] == "workflow_dispatch";
    if dispatch_only {
        assert!(
            runbook.contains("dispatch-only"),
            "workflow has no push/pull_request trigger, but runbook does not say dispatch-only"
        );
        assert!(
            runbook.contains("gh workflow run ci.yml --ref <branch>"),
            "dispatch-only workflow must document its manual run command"
        );
    } else {
        assert!(
            !runbook.contains("dispatch-only"),
            "runbook claims dispatch-only while push or pull_request is enabled"
        );
        for trigger in &trigger_names {
            assert!(
                runbook.contains(trigger),
                "enabled workflow trigger `{trigger}` is absent from the runbook"
            );
        }
    }
    assert!(
        runbook.contains("workflow_dispatch"),
        "runbook must name the workflow_dispatch event"
    );
    let dispatch_inputs = mapping_value(triggers, "workflow_dispatch")
        .and_then(|event| mapping_value(event, "inputs"))
        .expect("workflow_dispatch must declare its inputs");
    let extras_default = mapping_value(dispatch_inputs, "extras")
        .and_then(|input| mapping_value(input, "default"))
        .and_then(Value::as_bool)
        .expect("workflow_dispatch.extras must declare a boolean default");
    let extras_default_claim = if extras_default {
        "enabled by default"
    } else {
        "disabled by default"
    };
    assert!(
        runbook.contains(extras_default_claim),
        "runbook must describe extras jobs as {extras_default_claim}"
    );

    let jobs = mapping_value(&workflow, "jobs")
        .and_then(Value::as_object)
        .expect("workflow must declare jobs");
    let mut selected_linux_job = false;
    let mut optional_jobs = Vec::new();
    for (job_name, job) in jobs {
        let job_name = job_name.as_str();
        if let Some(runs_on) = mapping_value(job, "runs-on").and_then(Value::as_str)
            && runs_on.contains("CI_RUNS_ON")
        {
            selected_linux_job = true;
            assert_eq!(
                runs_on, RUNNER_EXPRESSION,
                "job `{job_name}` must use the exact documented fromJSON fallback"
            );
            assert_eq!(
                mapping_value(job, "environment").and_then(Value::as_str),
                Some(ENVIRONMENT_EXPRESSION),
                "job `{job_name}` must use the same gate for protected environment admission"
            );
        }
        if mapping_value(job, "if")
            .and_then(Value::as_str)
            .is_some_and(|condition| condition.contains("inputs.extras"))
        {
            optional_jobs.push(job_name);
        }
    }
    assert!(
        selected_linux_job,
        "no job uses the CI_RUNS_ON runner selector"
    );
    assert!(
        runbook.contains(RUNNER_EXPRESSION),
        "runbook runner selector must exactly match the workflow fallback"
    );
    assert!(
        runbook.contains(ENVIRONMENT_EXPRESSION),
        "runbook protected environment gate must match the workflow"
    );
    assert!(
        !workflow_text.contains("secrets.NIX_GITHUB_TOKEN"),
        "CI workflow must not expose the optional Nix token to job code"
    );
    assert!(
        runbook.contains("CI does not pass `NIX_GITHUB_TOKEN` to workflow code"),
        "runbook must document that no CI job receives the optional Nix token"
    );
    for job in &optional_jobs {
        assert!(
            runbook.contains(*job),
            "optional workflow job `{job}` must be named in the runbook"
        );
    }
    if !optional_jobs.is_empty() {
        assert!(
            runbook.contains("-f extras=true"),
            "runbook must explain how to enable jobs gated by inputs.extras"
        );
    }

    let opt_in = "gh variable set CI_RUNS_ON --body '[\"self-hosted\", \"ageless\"]'";
    let rollback = "gh variable delete CI_RUNS_ON";
    assert!(
        runbook.contains(opt_in),
        "missing exact self-hosted opt-in command"
    );
    let rollback_context = runbook
        .find("Roll back to the GitHub-hosted default")
        .expect("rollback command must have a clearly labelled rollback section");
    let rollback_command = runbook
        .find(rollback)
        .expect("missing exact rollback command");
    assert!(
        rollback_command > rollback_context,
        "rollback command must appear inside its labelled rollback section"
    );
    assert!(
        runbook.contains("(unset → GitHub-hosted ubuntu-latest)"),
        "unset selector fallback must be documented accurately"
    );
    assert!(
        runbook.contains("`NIX_GITHUB_TOKEN` is optional"),
        "runbook must state that NIX_GITHUB_TOKEN is optional"
    );

    for stale_claim in [
        "defaults to self-hosted",
        "default to self-hosted",
        "(unset → self-hosted)",
        "repo is **private**",
        "push a commit",
    ] {
        assert!(
            !runbook.contains(stale_claim),
            "runbook contains stale claim: {stale_claim}"
        );
    }
    assert!(
        runbook.contains("public") && runbook.contains("hostile"),
        "runbook must assume a public repository and hostile code"
    );
    for security_claim in [
        "Approval is a human gate",
        "isolated or disposable",
        "`/nix/store`",
        "sccache",
        "`CARGO_HOME`",
    ] {
        assert!(
            runbook.contains(security_claim),
            "runbook omits required security posture: {security_claim}"
        );
    }
}

#[test]
fn yaml_1_2_keeps_the_unquoted_on_key_a_string() {
    let workflow: Value =
        serde_saphyr::from_str("on:\n  workflow_dispatch: {}\njobs: {}\n").unwrap();
    let root = workflow.as_object().unwrap();
    assert!(
        root.contains_key("on"),
        "`on` must stay a string key: {root:?}"
    );
    assert!(!root.contains_key("true"));
    assert!(mapping_value(&workflow, "on").is_some_and(Value::is_object));
}

fn is_test_attribute(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "attribute_item" {
        return false;
    }
    let Ok(attribute) = node.utf8_text(source.as_bytes()) else {
        return false;
    };
    let compact: String = attribute
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    let Some(inner) = compact
        .strip_prefix("#[")
        .and_then(|value| value.strip_suffix(']'))
    else {
        return false;
    };
    let path = inner.split('(').next().unwrap_or(inner);
    path.rsplit("::").next() == Some("test")
}

fn collect_test_functions(node: Node<'_>, source: &str, names: &mut Vec<String>) {
    let mut pending_test_attribute = false;
    for index in 0..node.child_count() {
        let Some(child) = node.child(index) else {
            continue;
        };
        if child.kind().contains("comment") {
            continue;
        }
        if is_test_attribute(child, source) {
            pending_test_attribute = true;
            continue;
        }
        if child.kind() == "attribute_item" {
            continue;
        }
        if child.kind() == "function_item" {
            let has_nested_test_attribute = (0..child.child_count()).any(|nested_index| {
                child
                    .child(nested_index)
                    .is_some_and(|nested| is_test_attribute(nested, source))
            });
            if (pending_test_attribute || has_nested_test_attribute)
                && let Some(name) = child.child_by_field_name("name")
                && let Ok(name) = name.utf8_text(source.as_bytes())
            {
                names.push(name.to_owned());
            }
            pending_test_attribute = false;
        } else {
            pending_test_attribute = false;
            collect_test_functions(child, source, names);
        }
    }
}

fn rust_test_declarations(source: &str) -> Vec<String> {
    let mut parser = Parser::new();
    let language = tree_sitter_rust::LANGUAGE.into();
    if parser.set_language(&language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    collect_test_functions(tree.root_node(), source, &mut names);
    names
}

fn rust_test_inventory(
    directory: &Path,
    relative_directory: &Path,
    inventory: &mut HashSet<(PathBuf, String)>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        let relative_path = relative_directory.join(entry.file_name());
        if file_type.is_dir() {
            rust_test_inventory(&path, &relative_path, inventory)?;
        } else if file_type.is_file() && path.extension().is_some_and(|extension| extension == "rs")
        {
            let source = std::fs::read_to_string(&path)?;
            for name in rust_test_declarations(&source) {
                inventory.insert((relative_path.clone(), name));
            }
        }
    }
    Ok(())
}

fn validate_claims_ledger(ledger: &str, inventory: &HashSet<(PathBuf, String)>) {
    let mut rows = 0;
    for line in ledger
        .lines()
        .filter(|line| line.trim_start().starts_with('|'))
    {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells
            .get(1)
            .is_some_and(|cell| *cell == "ID" || cell.starts_with("---"))
        {
            continue;
        }
        assert_eq!(cells.len(), 6, "malformed claims ledger row: {line}");
        rows += 1;
        let claim_id = cells[1].trim_matches('`');
        let claim = cells[2];
        let evidence = cells[3];
        let status = cells[4];
        assert!(!claim_id.is_empty(), "claim row has no ID: {line}");
        assert!(!claim.is_empty(), "claim {claim_id} has no copy wording");
        match status {
            "evidence-backed" => {
                if let Some(test_reference) = evidence.strip_prefix("test:") {
                    // A row may append `; detail:` pointers after the cited test.
                    let test_reference = test_reference
                        .split_once("; detail:")
                        .map_or(test_reference, |(test, _)| test);
                    let Some((path, test_name)) = test_reference.trim_matches('`').split_once('#')
                    else {
                        panic!("claim {claim_id} test reference must be path#name: `{evidence}`");
                    };
                    let path = PathBuf::from(path);
                    assert!(
                        inventory.contains(&(path.clone(), test_name.to_owned())),
                        "claim {claim_id} cites missing Rust test `{test_name}` in `{}`",
                        path.display()
                    );
                } else if let Some(path) = evidence.strip_prefix("measurement:") {
                    let measured_artifact = Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../..")
                        .join(path.trim_matches('`'));
                    assert!(
                        measured_artifact.is_file(),
                        "claim {claim_id} cites missing measurement `{}`",
                        measured_artifact.display()
                    );
                } else {
                    panic!("claim {claim_id} must cite a test or measurement; got `{evidence}`");
                }
            }
            "cut" => assert!(
                evidence.starts_with("cut:") || evidence == "—",
                "cut claim {claim_id} must explain the cut disposition"
            ),
            other => panic!("claim {claim_id} has unsupported status `{other}`"),
        }
    }
    assert!(rows > 0, "claims ledger has no claim rows");
}

#[test]
fn launch_claims_ledger_test_references_exist() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let ledger_path = root.join("docs/launch/claims.md");
    let ledger = std::fs::read_to_string(&ledger_path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", ledger_path.display()));
    let mut inventory = HashSet::new();
    rust_test_inventory(&root.join("crates"), Path::new("crates"), &mut inventory)
        .unwrap_or_else(|error| panic!("cannot scan Rust tests under crates: {error}"));
    validate_claims_ledger(&ledger, &inventory);
}

#[test]
fn rust_test_discovery_ignores_comments_and_strings_but_accepts_async_tests() {
    let source = r##"
        // #[test]
        // fn commented_out_test() {}
        const TEXT: &str = "#[test] fn string_fake_test() {}";
        #[tokio::test(flavor = "multi_thread")]
        async fn pane_survives_detach_and_warm_reattaches() {}
    "##;
    assert_eq!(
        rust_test_declarations(source),
        vec!["pane_survives_detach_and_warm_reattaches".to_owned()]
    );
}

#[test]
fn claims_ledger_rejects_missing_reference_in_indented_row() {
    let ledger = "| ID | Claim | Evidence / disposition | Status |\n| --- | --- | --- | --- |\n | `LC-X` | A claim. | test:crates/thegn-core/tests/missing.rs#removed_test | evidence-backed |\n";
    let inventory = HashSet::new();
    let result = std::panic::catch_unwind(|| validate_claims_ledger(ledger, &inventory));
    assert!(
        result.is_err(),
        "indented row with a missing test must fail"
    );
}
