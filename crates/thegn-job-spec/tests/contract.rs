use std::time::Duration;

use thegn_cas::Digest;
use thegn_job_spec::{
    Feature, JobSpec, JobStatus, MAX_SELECTED_LOG_BYTES, Recipe, RetryLimit, RunnerDirectory,
    RunnerRefusal, SelectedCancel, SelectedCompletion, SelectedFailure, SelectedJobResult,
    SelectedRunner, byte_quantity, duration_ms, selected_job_readback, submit_selected,
};

const EXAMPLE: &str = include_str!("fixtures/web-e2e.yaml");
const MINIMAL: &str = "apiVersion: thegn.dev/jobs/v0\nkind: Job\nmetadata: {name: build}\nenvironment: {image: ci}\nsteps: [{name: build, argv: [cargo, build]}]\n";
const SELECTED: &str = include_str!("fixtures/selected-cargo-test.yaml");
const SELECTED_BUILD: &str = include_str!("fixtures/selected-cargo-build.yaml");

struct FixtureRunner;
impl SelectedRunner for FixtureRunner {
    fn submit(
        &self,
        runner_alias: &str,
        recipe: Recipe,
        source: &Digest,
        deadline: Duration,
        _cancel: &SelectedCancel,
    ) -> Result<SelectedJobResult, RunnerRefusal> {
        assert_eq!(runner_alias, "fixture-linux");
        assert_eq!(deadline, Duration::from_secs(60 * 60));
        match recipe {
            Recipe::CargoBuild => assert_eq!(recipe.argv(), ["cargo", "build"]),
            Recipe::CargoTest => assert_eq!(recipe.argv(), ["cargo", "test"]),
            Recipe::CargoClippy => assert_eq!(recipe.argv(), ["cargo", "clippy"]),
            Recipe::CargoNextest => assert_eq!(recipe.argv(), ["cargo", "nextest", "run"]),
        }
        Ok(SelectedJobResult {
            attempt_id: None,
            runner: runner_alias.to_owned(),
            recipe,
            source: source.clone(),
            completion: SelectedCompletion::Exited(0),
            log_tail: "fixture passed".into(),
            truncated: false,
        })
    }
}

struct FixtureDirectory;
impl RunnerDirectory for FixtureDirectory {
    fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
        (alias == "fixture-linux").then_some(&FixtureRunner)
    }
}

#[test]
fn typed_selected_recipe_routes_only_to_owner_named_fixture_runner() {
    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    let source = Digest::of(b"");
    let result =
        submit_selected(&spec, &source, &FixtureDirectory, &SelectedCancel::new()).unwrap();
    assert_eq!(result.runner, "fixture-linux");
    assert_eq!(result.recipe, Recipe::CargoBuild);
    assert_eq!(result.source, source);
    assert_eq!(result.completion, SelectedCompletion::Exited(0));
    assert_eq!(result.log_tail, "fixture passed");
}

#[test]
fn selected_runner_readback_distinguishes_accepted_unavailable_cancelled_and_failed() {
    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    let source = Digest::of(b"");
    let accepted =
        submit_selected(&spec, &source, &FixtureDirectory, &SelectedCancel::new()).unwrap();
    let accepted = selected_job_readback("job-accepted", Ok(accepted));
    assert!(matches!(accepted.status, JobStatus::Succeeded));
    assert_eq!(accepted.log_tail, "fixture passed");
    assert!(!accepted.truncated.log_tail);
    assert!(accepted.placement.is_empty());
    assert!(accepted.artifacts.is_empty());

    struct Empty;
    impl RunnerDirectory for Empty {
        fn resolve(&self, _: &str) -> Option<&dyn SelectedRunner> {
            None
        }
    }
    let unavailable = submit_selected(&spec, &source, &Empty, &SelectedCancel::new()).unwrap_err();
    assert_eq!(
        unavailable,
        SelectedFailure::Refused(RunnerRefusal::RunnerUnavailable("fixture-linux".into()))
    );
    let unavailable = selected_job_readback("job-unavailable", Err(unavailable));
    assert!(matches!(unavailable.status, JobStatus::Rejected { .. }));
    assert_eq!(unavailable.log_tail, "");

    let mut cancelled = FixtureRunner
        .submit(
            "fixture-linux",
            Recipe::CargoBuild,
            &source,
            Duration::from_secs(60 * 60),
            &SelectedCancel::new(),
        )
        .unwrap();
    cancelled.completion = SelectedCompletion::Cancelled;
    let cancelled = selected_job_readback("job-cancelled", Ok(cancelled));
    assert!(matches!(cancelled.status, JobStatus::Cancelled));
    assert!(cancelled.summary.incomplete);

    let mut timed_out = FixtureRunner
        .submit(
            "fixture-linux",
            Recipe::CargoBuild,
            &source,
            Duration::from_secs(60 * 60),
            &SelectedCancel::new(),
        )
        .unwrap();
    timed_out.completion = SelectedCompletion::TimedOut;
    let timed_out = selected_job_readback("job-timed-out", Ok(timed_out));
    assert!(matches!(timed_out.status, JobStatus::TimedOut));
    assert!(timed_out.summary.incomplete);
    assert!(timed_out.diagnostics[0].message.contains("deadline"));

    let mut signalled = FixtureRunner
        .submit(
            "fixture-linux",
            Recipe::CargoBuild,
            &source,
            Duration::from_secs(60 * 60),
            &SelectedCancel::new(),
        )
        .unwrap();
    signalled.completion = SelectedCompletion::Signalled(9);
    let signalled = selected_job_readback("job-signalled", Ok(signalled));
    assert!(matches!(signalled.status, JobStatus::Failed { .. }));
    assert!(signalled.diagnostics[0].message.contains("signal 9"));

    let mut failed = FixtureRunner
        .submit(
            "fixture-linux",
            Recipe::CargoBuild,
            &source,
            Duration::from_secs(60 * 60),
            &SelectedCancel::new(),
        )
        .unwrap();
    failed.completion = SelectedCompletion::Exited(17);
    let failed = selected_job_readback("job-failed", Ok(failed));
    assert!(matches!(failed.status, JobStatus::Failed { .. }));
    assert!(failed.diagnostics[0].message.contains("status 17"));
    let wire = serde_json::to_value(failed).unwrap();
    assert_eq!(wire["jobId"], "job-failed");
    assert_eq!(wire["status"]["kind"], "Failed");

    let uncertain = selected_job_readback(
        "job-indeterminate",
        Err(SelectedFailure::Unproven(RunnerRefusal::Indeterminate)),
    );
    assert!(matches!(uncertain.status, JobStatus::Indeterminate { .. }));
}

#[test]
fn typed_selected_recipe_refuses_source_mismatch_and_missing_runner_without_fallback() {
    let spec = JobSpec::parse_yaml(SELECTED).unwrap();
    assert!(matches!(
        submit_selected(
            &spec,
            &Digest::of(b"changed"),
            &FixtureDirectory,
            &SelectedCancel::new()
        ),
        Err(SelectedFailure::Refused(
            RunnerRefusal::SourceMismatch { .. }
        ))
    ));
    struct Empty;
    impl RunnerDirectory for Empty {
        fn resolve(&self, _: &str) -> Option<&dyn SelectedRunner> {
            None
        }
    }
    assert_eq!(
        submit_selected(&spec, &Digest::of(b""), &Empty, &SelectedCancel::new()),
        Err(SelectedFailure::Refused(RunnerRefusal::RunnerUnavailable(
            "fixture-linux".into()
        )))
    );
}

#[test]
fn an_indeterminate_receipt_with_attempt_identity_survives_the_route() {
    struct Pending;
    impl SelectedRunner for Pending {
        fn submit(
            &self,
            runner_alias: &str,
            recipe: Recipe,
            source: &Digest,
            _deadline: Duration,
            _cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            Ok(SelectedJobResult {
                attempt_id: Some("attempt-1".into()),
                runner: runner_alias.to_owned(),
                recipe,
                source: source.clone(),
                completion: SelectedCompletion::Indeterminate,
                log_tail: "recovery pending".into(),
                truncated: false,
            })
        }
    }
    struct Directory(Pending);
    impl RunnerDirectory for Directory {
        fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
            (alias == "fixture-linux").then_some(&self.0)
        }
    }

    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    let result = submit_selected(
        &spec,
        &Digest::of(b""),
        &Directory(Pending),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.attempt_id.as_deref(), Some("attempt-1"));
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let readback = selected_job_readback("pending", Ok(result));
    assert!(matches!(readback.status, JobStatus::Indeterminate { .. }));
    assert_eq!(readback.log_tail, "recovery pending");
}

#[test]
fn an_indeterminate_receipt_without_a_usable_attempt_identity_is_unproven() {
    struct Pending(Option<String>);
    impl SelectedRunner for Pending {
        fn submit(
            &self,
            runner_alias: &str,
            recipe: Recipe,
            source: &Digest,
            _deadline: Duration,
            _cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            Ok(SelectedJobResult {
                attempt_id: self.0.clone(),
                runner: runner_alias.to_owned(),
                recipe,
                source: source.clone(),
                completion: SelectedCompletion::Indeterminate,
                log_tail: String::new(),
                truncated: false,
            })
        }
    }
    struct Directory(Pending);
    impl RunnerDirectory for Directory {
        fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
            (alias == "fixture-linux").then_some(&self.0)
        }
    }

    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    for attempt_id in [
        None,
        Some(String::new()),
        Some("   ".into()),
        Some(" \t".into()),
        Some("attempt\nid".into()),
    ] {
        let failure = submit_selected(
            &spec,
            &Digest::of(b""),
            &Directory(Pending(attempt_id)),
            &SelectedCancel::new(),
        )
        .unwrap_err();
        assert_eq!(
            failure,
            SelectedFailure::Unproven(RunnerRefusal::Indeterminate)
        );
    }
}

#[test]
fn a_terminal_receipt_rejects_an_unusable_attempt_identity_when_present() {
    struct Finished(Option<String>);
    impl SelectedRunner for Finished {
        fn submit(
            &self,
            runner_alias: &str,
            recipe: Recipe,
            source: &Digest,
            _deadline: Duration,
            _cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            Ok(SelectedJobResult {
                attempt_id: self.0.clone(),
                runner: runner_alias.to_owned(),
                recipe,
                source: source.clone(),
                completion: SelectedCompletion::Exited(0),
                log_tail: String::new(),
                truncated: false,
            })
        }
    }
    struct Directory(Finished);
    impl RunnerDirectory for Directory {
        fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
            (alias == "fixture-linux").then_some(&self.0)
        }
    }

    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    for attempt_id in [
        Some(String::new()),
        Some("   ".into()),
        Some("attempt\nid".into()),
    ] {
        let failure = submit_selected(
            &spec,
            &Digest::of(b""),
            &Directory(Finished(attempt_id)),
            &SelectedCancel::new(),
        )
        .unwrap_err();
        assert_eq!(
            failure,
            SelectedFailure::Unproven(RunnerRefusal::Indeterminate)
        );
    }
    for attempt_id in [None, Some("attempt-1".into())] {
        let result = submit_selected(
            &spec,
            &Digest::of(b""),
            &Directory(Finished(attempt_id.clone())),
            &SelectedCancel::new(),
        )
        .unwrap();
        assert_eq!(result.completion, SelectedCompletion::Exited(0));
        assert_eq!(result.attempt_id, attempt_id);
    }
}

#[test]
fn portable_example_requires_one_offering_to_support_every_feature() {
    let spec = JobSpec::parse_yaml(EXAMPLE).unwrap();
    assert_eq!(spec.shards.get(), 8);
    let required = spec.required_features();
    assert_eq!(
        required,
        [
            Feature::Oci,
            Feature::Shm,
            Feature::Services,
            Feature::CacheVolume,
            Feature::Junit
        ]
        .into()
    );
    let offerings = [
        ["oci", "shm", "services"].map(str::to_owned).into(),
        ["oci", "cache-volume", "junit"].map(str::to_owned).into(),
    ];
    assert_eq!(
        spec.missing_features(&offerings[0]),
        ["cache-volume", "junit"]
    );
    assert_eq!(spec.missing_features(&offerings[1]), ["shm", "services"]);
    // A broker can build the required set once and reuse it per offering.
    for offered in &offerings {
        assert_eq!(
            JobSpec::unmet_features(&required, offered),
            spec.missing_features(offered)
        );
    }
    let complete = required
        .into_iter()
        .map(|f| f.wire_name().to_owned())
        .collect();
    assert!(spec.missing_features(&complete).is_empty());
    assert_eq!(
        byte_quantity(spec.resources.memory.as_ref().unwrap()).unwrap(),
        16 << 30
    );
    assert_eq!(duration_ms(&spec.timeout).unwrap(), 1_800_000);
    let json = serde_json::to_string(&spec).unwrap();
    JobSpec::parse_yaml(&json).unwrap();
}

#[test]
fn defaults_are_the_same_for_absent_and_empty_retry_policy() {
    for retry in ["", "retry: {}\n", "retry: {onPreempt: {max: 2}}\n"] {
        let spec = JobSpec::parse_yaml(&format!("{MINIMAL}{retry}")).unwrap();
        assert_eq!(spec.shards.get(), 1);
        assert_eq!(spec.timeout, "60m");
        assert!(matches!(
            spec.retry.on_preempt,
            RetryLimit::Count { max: 2 }
        ));
        assert!(matches!(
            spec.retry.on_failure,
            RetryLimit::Count { max: 0 }
        ));
    }
}

#[test]
fn unsupported_or_ambiguous_execution_fields_fail_closed() {
    for invalid in [
        MINIMAL.replace("jobs/v0", "jobs/v9"),
        EXAMPLE.replace("hash(package-lock.json)", "hash(../outside)"),
        EXAMPLE.replace("hash(package-lock.json)", "unknown(package-lock.json)"),
        MINIMAL.replace("{image: ci}", "{image: ci, nix: {flake: ci}}"),
        MINIMAL.replace("{image: ci}", "{image: ci, futureFlag: 1}"),
        MINIMAL.replace("argv: [cargo, build]", "run: cargo, argv: [cargo]"),
        MINIMAL.replace("argv: [cargo, build]", "argv: []"),
        format!("{MINIMAL}resources: {{shm: 0Gi}}"),
        format!("{MINIMAL}shards: 0"),
        format!("{MINIMAL}env: {{THEGN_SHARD: other}}"),
        format!("{MINIMAL}caches: [{{key: k, paths: [dir], tool: nix}}]"),
        format!("{MINIMAL}artifacts: [../report]"),
        format!("{MINIMAL}timeout: 9999999999999999999h"),
        format!("{MINIMAL}typo: true"),
        format!("{MINIMAL}source: {{snapshot: {{hash: bad, sizeBytes: 1}}}}"),
        format!("{MINIMAL}retry: {{onFailure: {{max: 1, unexpected: true}}}}"),
    ] {
        assert!(JobSpec::parse_yaml(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn accepts_nix_environment_and_pinned_source_without_a_worktree() {
    let source = "source: {snapshot: {hash: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855, sizeBytes: 0}}";
    let input = MINIMAL.replace("{image: ci}", "{nix: {flake: '.#ci'}}");
    let spec = JobSpec::parse_yaml(&format!("{input}{source}\ncaches: [{{tool: nix}}]")).unwrap();
    assert!(spec.required_features().contains(&Feature::NixEnv));
}

#[test]
fn schemas_and_a_terminal_result_are_available_without_a_daemon() {
    use thegn_job_spec::{JobResult, job_schema, result_schema};
    let input = serde_json::to_value(job_schema()).unwrap();
    assert_eq!(input["additionalProperties"], false);
    assert_eq!(
        input["definitions"]["Digest"]["properties"]["hash"]["pattern"],
        "^[0-9a-f]{64}$"
    );
    assert!(input["properties"]["steps"]["minItems"].is_null());
    assert_eq!(
        input["definitions"]["Recipe"]["enum"],
        serde_json::json!(["cargo-build", "cargo-test", "cargo-clippy", "cargo-nextest"])
    );
    let output = serde_json::to_value(result_schema()).unwrap();
    assert!(output["properties"]["artifacts"].is_object());
    // Same idiom as the docs/api snapshots: THEGN_UPDATE_SNAPSHOTS=1 rewrites the published schemas;
    // the comparison below then runs against the rewritten files on the next build.
    if std::env::var_os("THEGN_UPDATE_SNAPSHOTS").is_some() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("schemas");
        for (name, schema) in [("job-v0.json", &input), ("result-v0.json", &output)] {
            let text = serde_json::to_string_pretty(schema).unwrap() + "\n";
            std::fs::write(dir.join(name), text).unwrap();
        }
        return;
    }
    let published_job: serde_json::Value =
        serde_json::from_str(include_str!("../schemas/job-v0.json")).unwrap();
    let published_result: serde_json::Value =
        serde_json::from_str(include_str!("../schemas/result-v0.json")).unwrap();
    assert_eq!(input, published_job);
    assert_eq!(output, published_result);
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/rejected.json")).unwrap();
    let status = &fixture["status"];
    let shapes = output["definitions"]["JobStatus"]["oneOf"]
        .as_array()
        .unwrap();
    let rejected = shapes
        .iter()
        .find(|shape| {
            let kind = &shape["properties"]["kind"];
            kind["const"] == status["kind"]
                || kind["enum"]
                    .as_array()
                    .is_some_and(|values| values.first() == Some(&status["kind"]))
        })
        .unwrap();
    for key in rejected["required"].as_array().unwrap() {
        assert!(
            status.get(key.as_str().unwrap()).is_some(),
            "missing status field {key}"
        );
    }
    let result: JobResult = serde_json::from_value(fixture.clone()).unwrap();
    assert!(result.shards.is_empty());
    assert_eq!(serde_json::to_value(result).unwrap(), fixture);
}

#[test]
fn result_ingestion_rejects_unconfined_artifact_paths() {
    use thegn_job_spec::JobResult;

    let artifact = |path: &str| {
        serde_json::json!({
            "shard": 1,
            "runId": "run-1",
            "path": path,
            "digest": {
                "hash": "0000000000000000000000000000000000000000000000000000000000000000",
                "sizeBytes": 0
            }
        })
    };
    let component_too_long = "a".repeat(256);
    let total_too_long = vec!["a".repeat(255); 5].join("/");
    for path in [
        "../../../../home/user/.ssh/authorized_keys",
        "/tmp/result.xml",
        "",
        ".",
        "reports/./result.xml",
        "reports//result.xml",
        "reports\\result.xml",
        "C:/reports/result.xml",
        "reports/bad\nname.xml",
        component_too_long.as_str(),
        total_too_long.as_str(),
    ] {
        let mut result: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/rejected.json")).unwrap();
        result["artifacts"] = serde_json::json!([artifact(path)]);
        assert!(
            serde_json::from_value::<JobResult>(result).is_err(),
            "unsafe artifact path was accepted: {path:?}"
        );
    }

    let mut result: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/rejected.json")).unwrap();
    result["artifacts"] = serde_json::json!([artifact("reports/junit/result.xml")]);
    let result: JobResult = serde_json::from_value(result).unwrap();
    assert_eq!(result.artifacts[0].path, "reports/junit/result.xml");
}

#[test]
fn a_structural_error_identifies_the_offending_field() {
    let invalid = format!("{MINIMAL}resources: {{arch: sparc}}");
    assert!(
        JobSpec::parse_yaml(&invalid)
            .unwrap_err()
            .to_string()
            .contains("resources.arch")
    );
}

#[test]
fn typed_selected_recipe_forwards_the_deadline_and_refuses_unhonoured_fields() {
    struct DeadlineRunner;
    impl SelectedRunner for DeadlineRunner {
        fn submit(
            &self,
            runner_alias: &str,
            _recipe: Recipe,
            source: &Digest,
            deadline: Duration,
            _cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            assert_eq!(runner_alias, "fixture-linux");
            assert_eq!(deadline, Duration::from_secs(5 * 60));
            Ok(SelectedJobResult {
                attempt_id: None,
                runner: runner_alias.to_owned(),
                recipe: Recipe::CargoBuild,
                source: source.clone(),
                completion: SelectedCompletion::Exited(0),
                log_tail: String::new(),
                truncated: false,
            })
        }
    }
    struct DeadlineDirectory;
    impl RunnerDirectory for DeadlineDirectory {
        fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
            (alias == "fixture-linux").then_some(&DeadlineRunner)
        }
    }

    let spec = JobSpec::parse_yaml(&SELECTED_BUILD.replace("steps: []", "steps: []\ntimeout: 5m"))
        .unwrap();
    submit_selected(
        &spec,
        &Digest::of(b""),
        &DeadlineDirectory,
        &SelectedCancel::new(),
    )
    .unwrap();

    for ignored in [
        "env: {CI: 'true'}",
        "secrets: [TOKEN]",
        "services: [{name: db, image: postgres}]",
        "caches: [{tool: nix}]",
        "shards: 2",
        "resources: {cpu: 2}",
        "isolation: process",
        "placement: {spot: forbidden}",
        "artifacts: [target]",
        "results: {cargo: true}",
        "retry: {onFailure: {max: 1}}",
    ] {
        let input = SELECTED_BUILD.replace("steps: []", &format!("steps: []\n{ignored}"));
        assert!(JobSpec::parse_yaml(&input).is_err(), "{ignored}");
    }
    let excluded = SELECTED_BUILD.replace(
        "source:\n  snapshot:",
        "source:\n  exclude: [target]\n  snapshot:",
    );
    assert_ne!(excluded, SELECTED_BUILD);
    assert!(JobSpec::parse_yaml(&excluded).is_err());
}

#[test]
fn selected_runner_failure_after_submission_reads_back_as_indeterminate() {
    struct LostRunner;
    impl SelectedRunner for LostRunner {
        fn submit(
            &self,
            _runner_alias: &str,
            _recipe: Recipe,
            _source: &Digest,
            _deadline: Duration,
            _cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            Err(RunnerRefusal::RunnerUnavailable("transport dropped".into()))
        }
    }
    struct LostDirectory;
    impl RunnerDirectory for LostDirectory {
        fn resolve(&self, _: &str) -> Option<&dyn SelectedRunner> {
            Some(&LostRunner)
        }
    }

    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    let failure = submit_selected(
        &spec,
        &Digest::of(b""),
        &LostDirectory,
        &SelectedCancel::new(),
    )
    .unwrap_err();
    assert_eq!(
        failure,
        SelectedFailure::Unproven(RunnerRefusal::RunnerUnavailable("transport dropped".into()))
    );
    let readback = selected_job_readback("job-lost", Err(failure));
    assert!(matches!(readback.status, JobStatus::Indeterminate { .. }));
    assert!(readback.summary.incomplete);
    assert!(readback.log_tail.is_empty());
}

#[test]
fn selected_readback_reports_a_bounded_and_truncated_log_tail() {
    let source = Digest::of(b"");
    let mut log_tail = String::new();
    log_tail.push_str(&"\u{20ac}".repeat(MAX_SELECTED_LOG_BYTES / 3 + 1));
    let result = SelectedJobResult {
        attempt_id: None,
        runner: "fixture-linux".into(),
        recipe: Recipe::CargoBuild,
        source: source.clone(),
        completion: SelectedCompletion::Exited(0),
        log_tail,
        truncated: false,
    };
    let readback = selected_job_readback("job-truncated", Ok(result));
    assert!(readback.truncated.log_tail);
    assert_eq!(readback.log_tail.len(), MAX_SELECTED_LOG_BYTES - 1);
    assert!(readback.log_tail.chars().all(|glyph| glyph == '\u{20ac}'));

    let complete = SelectedJobResult {
        attempt_id: None,
        runner: "fixture-linux".into(),
        recipe: Recipe::CargoBuild,
        source,
        completion: SelectedCompletion::Exited(0),
        log_tail: "short".into(),
        truncated: false,
    };
    let complete = selected_job_readback("job-complete", Ok(complete));
    assert!(!complete.truncated.log_tail);
    assert_eq!(complete.log_tail, "short");
}

#[test]
fn selected_readback_does_not_retain_the_unbounded_log_allocation() {
    let oversized = "x".repeat(MAX_SELECTED_LOG_BYTES * 8);
    let result = SelectedJobResult {
        attempt_id: None,
        runner: "fixture-linux".into(),
        recipe: Recipe::CargoBuild,
        source: Digest::of(b""),
        completion: SelectedCompletion::Exited(0),
        log_tail: oversized,
        truncated: false,
    };
    let readback = selected_job_readback("job-oversized", Ok(result));
    assert!(readback.truncated.log_tail);
    assert_eq!(readback.log_tail.len(), MAX_SELECTED_LOG_BYTES);
    assert!(
        readback.log_tail.capacity() < MAX_SELECTED_LOG_BYTES * 2,
        "truncated log tail retained {} bytes of capacity",
        readback.log_tail.capacity()
    );
}

#[test]
fn a_cancel_before_dispatch_reads_back_as_cancelled_without_calling_the_runner() {
    struct Panicking;
    impl SelectedRunner for Panicking {
        fn submit(
            &self,
            _: &str,
            _: Recipe,
            _: &Digest,
            _: Duration,
            _: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            panic!("a cancelled submission must not reach the runner");
        }
    }
    struct Directory;
    impl RunnerDirectory for Directory {
        fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
            (alias == "fixture-linux").then_some(&Panicking)
        }
    }
    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    let source = Digest::of(b"");
    let cancel = SelectedCancel::new();
    cancel.cancel();
    let result = submit_selected(&spec, &source, &Directory, &cancel).unwrap();
    assert_eq!(result.completion, SelectedCompletion::Cancelled);
    let readback = selected_job_readback("job-cancelled", Ok(result));
    assert!(matches!(readback.status, JobStatus::Cancelled));
}

#[test]
fn a_cancel_during_the_runner_call_reaches_its_hook_and_reads_back_as_cancelled() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    struct Hooked {
        hooked: Arc<AtomicBool>,
        started: Mutex<Sender<()>>,
    }
    impl SelectedRunner for Hooked {
        fn submit(
            &self,
            runner_alias: &str,
            recipe: Recipe,
            source: &Digest,
            _: Duration,
            cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            let seen = self.hooked.clone();
            cancel.on_cancel(move || seen.store(true, Ordering::SeqCst));
            self.started.lock().unwrap().send(()).unwrap();
            // The cancel comes from outside this call; wait for its hook.
            let limit = Instant::now() + Duration::from_secs(10);
            while !self.hooked.load(Ordering::SeqCst) && Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(2));
            }
            let completion = if self.hooked.load(Ordering::SeqCst) {
                SelectedCompletion::Cancelled
            } else {
                SelectedCompletion::Exited(0)
            };
            Ok(SelectedJobResult {
                attempt_id: None,
                runner: runner_alias.to_owned(),
                recipe,
                source: source.clone(),
                completion,
                log_tail: String::new(),
                truncated: false,
            })
        }
    }
    struct Directory(Hooked);
    impl RunnerDirectory for Directory {
        fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
            (alias == "fixture-linux").then_some(&self.0 as &dyn SelectedRunner)
        }
    }
    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    let source = Digest::of(b"");
    let (started_tx, started_rx) = channel();
    let directory = Directory(Hooked {
        hooked: Arc::new(AtomicBool::new(false)),
        started: Mutex::new(started_tx),
    });
    let cancel = SelectedCancel::new();
    let result = std::thread::scope(|scope| {
        let run = scope.spawn(|| submit_selected(&spec, &source, &directory, &cancel));
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the runner started");
        cancel.cancel();
        run.join().unwrap()
    })
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Cancelled);

    // A hook registered after the cancel runs immediately.
    let late = SelectedCancel::new();
    late.cancel();
    let fired = Arc::new(AtomicBool::new(false));
    let flag = fired.clone();
    late.on_cancel(move || flag.store(true, Ordering::SeqCst));
    assert!(fired.load(Ordering::SeqCst));
}

#[test]
fn a_runner_that_proves_nothing_was_dispatched_is_a_refusal_not_unproven() {
    struct NeverSentRunner;
    impl SelectedRunner for NeverSentRunner {
        fn submit(
            &self,
            _runner_alias: &str,
            _recipe: Recipe,
            _source: &Digest,
            _deadline: Duration,
            _cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            Err(RunnerRefusal::NotStarted("unresolved env".into()))
        }
    }
    struct NeverSentDirectory;
    impl RunnerDirectory for NeverSentDirectory {
        fn resolve(&self, _: &str) -> Option<&dyn SelectedRunner> {
            Some(&NeverSentRunner)
        }
    }

    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    let failure = submit_selected(
        &spec,
        &Digest::of(b""),
        &NeverSentDirectory,
        &SelectedCancel::new(),
    )
    .unwrap_err();
    assert_eq!(
        failure,
        SelectedFailure::Refused(RunnerRefusal::NotStarted("unresolved env".into()))
    );
    let readback = selected_job_readback("job-never-sent", Err(failure));
    assert!(matches!(readback.status, JobStatus::Rejected { .. }));
}

#[test]
fn timeout_and_shards_are_capped_by_policy() {
    // THE-3267: the selected runner receives the job timeout as a
    // `Duration::from_millis` conversion, so bound it before deadline arithmetic.
    for invalid in [
        format!("{MINIMAL}timeout: 99999999h"),
        format!("{MINIMAL}timeout: 169h"),
        MINIMAL.replace(
            "argv: [cargo, build]",
            "argv: [cargo, build], timeout: 99999999h",
        ),
        format!("{MINIMAL}shards: 4294967295"),
        format!("{MINIMAL}shards: 1025"),
    ] {
        assert!(JobSpec::parse_yaml(&invalid).is_err(), "{invalid}");
    }
    for valid in [
        format!("{MINIMAL}timeout: 168h"),
        format!("{MINIMAL}shards: 1024"),
    ] {
        JobSpec::parse_yaml(&valid).unwrap();
    }
}

#[test]
fn blank_padded_and_dot_only_paths_are_rejected() {
    // THE-3267: "  " and "." were accepted as confined guest paths, so a
    // cache path `~/.` named the whole guest home.
    for path in [
        "'  '", "'.'", "'~/.'", "'./.'", "' dir'", "'dir '", "'a/./b'", "'a//b'",
    ] {
        for invalid in [
            format!("{MINIMAL}artifacts: [{path}]"),
            format!("{MINIMAL}source: {{exclude: [{path}]}}"),
            format!("{MINIMAL}caches: [{{key: k, paths: [{path}]}}]"),
        ] {
            assert!(JobSpec::parse_yaml(&invalid).is_err(), "{invalid}");
        }
    }
    for valid in [
        format!("{MINIMAL}artifacts: [dir/report.xml, 'my report']"),
        format!("{MINIMAL}caches: [{{key: k, paths: ['~/.cache', .cargo]}}]"),
    ] {
        JobSpec::parse_yaml(&valid).unwrap();
    }
}

#[test]
fn control_characters_are_rejected_in_paths_and_identifiers() {
    let cases = [
        MINIMAL.replace(
            "metadata: {name: build}",
            "metadata: {name: \"bad\\nname\"}",
        ),
        MINIMAL.replace(
            "metadata: {name: build}",
            "metadata: {name: build, labels: {env: \"bad\\nlabel\"}}",
        ),
        MINIMAL.replace(
            "environment: {image: ci}",
            "environment: {image: \"ci\\n\"}",
        ),
        MINIMAL.replace(
            "environment: {image: ci}",
            "environment: {nix: {flake: \".#ci\\n\"}}",
        ),
        MINIMAL.replace("steps: [{name: build,", "steps: [{name: \"bad\\nstep\","),
        format!("{MINIMAL}artifacts: [\"bad\\npath\"]"),
        format!("{MINIMAL}source: {{exclude: [\"bad\\npath\"]}}"),
        format!("{MINIMAL}caches: [{{key: \"k\\n\", paths: [dir]}}]"),
        format!("{MINIMAL}caches: [{{key: k, paths: [dir], restoreKeys: [\"r\\n\"]}}]"),
        format!("{MINIMAL}services: [{{name: \"db\\n\", image: postgres}}]"),
        format!("{MINIMAL}services: [{{name: db, image: \"postgres\\n\"}}]"),
    ];
    for invalid in cases {
        assert!(JobSpec::parse_yaml(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn guest_paths_are_bounded_by_length() {
    let component_too_long = "a".repeat(256);
    let total_too_long = vec!["a".repeat(255); 5].join("/");
    for invalid in [
        format!("{MINIMAL}artifacts: [{component_too_long}]"),
        format!("{MINIMAL}source: {{exclude: [{total_too_long}]}}"),
        format!("{MINIMAL}caches: [{{key: k, paths: [{component_too_long}]}}]"),
    ] {
        assert!(JobSpec::parse_yaml(&invalid).is_err(), "{invalid}");
    }
    let bounded = vec!["a".repeat(255); 4].join("/");
    JobSpec::parse_yaml(&format!("{MINIMAL}artifacts: [{bounded}]")).unwrap();
}

#[test]
fn restore_keys_are_literal_prefixes() {
    // THE-3267: restore keys are declared prefixes, so an interpolation there
    // must not pass through unevaluated.
    for key in ["'pw-${hash(package-lock.json)}'", "'pw-${'"] {
        let invalid = format!("{MINIMAL}caches: [{{key: k, paths: [dir], restoreKeys: [{key}]}}]");
        assert!(JobSpec::parse_yaml(&invalid).is_err(), "{invalid}");
    }
    for key in ["' '", "' playwright-1'", "pw-", "pw-$"] {
        let valid = format!("{MINIMAL}caches: [{{key: k, paths: [dir], restoreKeys: [{key}]}}]");
        JobSpec::parse_yaml(&valid).unwrap();
    }
}

#[test]
fn a_panicking_cancel_hook_does_not_skip_later_hooks() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let cancel = SelectedCancel::new();
    let ran = Arc::new(AtomicBool::new(false));
    cancel.on_cancel(|| panic!("hook failed"));
    let flag = ran.clone();
    cancel.on_cancel(move || flag.store(true, Ordering::SeqCst));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cancel.cancel()));
    assert!(result.is_err());
    assert!(ran.load(Ordering::SeqCst));
}

#[test]
fn secondary_panic_payload_drop_does_not_skip_hooks_or_replace_first_panic() {
    struct PanicsWhenDropped;
    impl Drop for PanicsWhenDropped {
        fn drop(&mut self) {
            panic!("secondary payload drop failed");
        }
    }

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let cancel = SelectedCancel::new();
    let ran = Arc::new(AtomicBool::new(false));
    cancel.on_cancel(|| std::panic::panic_any("first hook panic"));
    cancel.on_cancel(|| std::panic::panic_any(PanicsWhenDropped));
    let flag = ran.clone();
    cancel.on_cancel(move || flag.store(true, Ordering::SeqCst));

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cancel.cancel()));
    let payload = result.expect_err("cancel rethrows the first hook panic");
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"first hook panic"));
    assert!(ran.load(Ordering::SeqCst));
}

#[test]
fn concurrent_cancel_waits_for_the_first_callers_hooks() {
    // THE-3779: a second cancel() saw the already-drained hook list and
    // returned while the first caller's slow hook was still running.
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    let cancel = SelectedCancel::new();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let hook_done = Arc::new(AtomicBool::new(false));
    let done = hook_done.clone();
    cancel.on_cancel(move || {
        started_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
        done.store(true, Ordering::SeqCst);
    });

    let first = {
        let cancel = cancel.clone();
        std::thread::spawn(move || cancel.cancel())
    };
    started_rx.recv().unwrap();

    let (returned_tx, returned_rx) = mpsc::channel::<bool>();
    let second = {
        let cancel = cancel.clone();
        let hook_done = hook_done.clone();
        std::thread::spawn(move || {
            cancel.cancel();
            returned_tx.send(hook_done.load(Ordering::SeqCst)).unwrap();
        })
    };
    assert!(
        returned_rx
            .recv_timeout(Duration::from_millis(200))
            .is_err(),
        "second cancel returned while the first caller's hook was still running"
    );
    release_tx.send(()).unwrap();
    assert!(
        returned_rx.recv().unwrap(),
        "second cancel returned before hook delivery completed"
    );
    first.join().unwrap();
    second.join().unwrap();
}

#[test]
fn a_hook_that_cancels_its_own_token_does_not_deadlock() {
    // THE-3779: waiting for an in-progress delivery must not block the
    // delivering thread when one of its hooks calls cancel() again.
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let cancel = SelectedCancel::new();
    let runs = Arc::new(AtomicUsize::new(0));
    let inner = cancel.clone();
    let count = runs.clone();
    cancel.on_cancel(move || {
        count.fetch_add(1, Ordering::SeqCst);
        inner.cancel();
    });
    cancel.cancel();
    cancel.cancel();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}


#[test]
fn cache_key_interpolation_hashes_only_a_snapshot_file() {
    let invalid = EXAMPLE.replace("hash(package-lock.json)", "hash(test-results/)");
    assert_ne!(invalid, EXAMPLE);
    assert!(JobSpec::parse_yaml(&invalid).is_err(), "{invalid}");
}

#[test]
fn cache_key_hash_argument_cannot_nest_or_reuse_expression_delimiters() {
    // THE-3878: the validator reads up to the first `}`, so a nested `${` or
    // a stray delimiter in the file argument would let a brace-matching or
    // recursive parser derive a different key expression.
    for file in [
        "a${hash(b)",
        "a${hash(b))",
        "a$b",
        "a{b",
        "a(b",
        "a)b",
        "${hash(b)}",
    ] {
        let invalid = EXAMPLE.replace("hash(package-lock.json)", &format!("hash({file})"));
        assert_ne!(invalid, EXAMPLE);
        assert!(JobSpec::parse_yaml(&invalid).is_err(), "{invalid}");
    }
    for key in [
        "pw-${hash(package-lock.json)}",
        "pw-${hash(a/b.lock)}-${hash(c.lock)}-v1",
    ] {
        let valid = EXAMPLE.replace("playwright-${hash(package-lock.json)}", key);
        assert_ne!(valid, EXAMPLE);
        JobSpec::parse_yaml(&valid).unwrap();
    }
}

#[test]
fn an_indeterminate_receipt_with_a_blank_attempt_id_is_unproven() {
    struct BlankAttempt(&'static str);
    impl SelectedRunner for BlankAttempt {
        fn submit(
            &self,
            runner_alias: &str,
            recipe: Recipe,
            source: &Digest,
            _deadline: Duration,
            _cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            Ok(SelectedJobResult {
                attempt_id: Some(self.0.into()),
                runner: runner_alias.to_owned(),
                recipe,
                source: source.clone(),
                completion: SelectedCompletion::Indeterminate,
                log_tail: String::new(),
                truncated: false,
            })
        }
    }
    struct Directory(BlankAttempt);
    impl RunnerDirectory for Directory {
        fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
            (alias == "fixture-linux").then_some(&self.0)
        }
    }
    let spec = JobSpec::parse_yaml(SELECTED_BUILD).unwrap();
    for blank in ["", "   "] {
        let failure = submit_selected(
            &spec,
            &Digest::of(b""),
            &Directory(BlankAttempt(blank)),
            &SelectedCancel::new(),
        )
        .unwrap_err();
        assert_eq!(
            failure,
            SelectedFailure::Unproven(RunnerRefusal::Indeterminate)
        );
    }
}
