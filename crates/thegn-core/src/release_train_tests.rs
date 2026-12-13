use super::*;

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const TREE_1: &str = "1111111111111111111111111111111111111111";
const TREE_2: &str = "2222222222222222222222222222222222222222";

fn state() -> TrainState {
    TrainState::new(
        "v0.1.0-alpha.157",
        "0.1.0-alpha.157",
        "tg/release-0.1.0-alpha.157",
        "main",
    )
}

// ---- stage order and state ------------------------------------------------

#[test]
fn stages_run_in_the_documented_order() {
    let names: Vec<&str> = Stage::ALL.iter().map(|s| s.as_str()).collect();
    assert_eq!(
        names,
        [
            "cut",
            "bump",
            "changelog",
            "gate",
            "land",
            "push",
            "tag",
            "build-admission",
            "notes",
            "publish",
            "verify",
            "tap"
        ]
    );
    for s in Stage::ALL {
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, format!("\"{}\"", s.as_str()));
    }
}

#[test]
fn record_is_idempotent_and_next_stage_advances() {
    let mut s = state();
    assert_eq!(s.next_stage(), Some(Stage::Cut));
    s.record(Stage::Cut, StageOutcome::Done, "t1");
    s.record(Stage::Cut, StageOutcome::Done, "t2");
    assert_eq!(s.completed.len(), 1);
    assert_eq!(s.completed[0].at, "t1");
    assert_eq!(s.next_stage(), Some(Stage::Bump));
    assert_eq!(s.last_stage(), Some(Stage::Cut));
}

#[test]
fn state_round_trips_through_json() {
    let mut s = state();
    s.record(Stage::Cut, StageOutcome::Done, "t");
    s.gate = Some(GateResult {
        tree: TREE_1.into(),
        main: SHA_A.into(),
        branch: SHA_B.into(),
        passed: true,
        source: "operator".into(),
    });
    let text = serde_json::to_string_pretty(&s).unwrap();
    let back: TrainState = serde_json::from_str(&text).unwrap();
    assert_eq!(back, s);
}

// ---- status ----------------------------------------------------------------

#[test]
fn status_json_keys_are_stable() {
    let mut s = state();
    s.record(Stage::Cut, StageOutcome::Done, "t");
    s.tree = Some(TREE_1.into());
    let v = s.status_json();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "branch",
            "branch_sha",
            "completed",
            "gate",
            "main_at_cut",
            "next",
            "next_action",
            "publish",
            "schema",
            "stage",
            "tag",
            "tap",
            "target",
            "tree",
            "version"
        ]
    );
    assert_eq!(v["stage"], "cut");
    assert_eq!(v["next"], "bump");
    assert_eq!(v["completed"][0]["outcome"], "done");
}

#[test]
fn status_text_prints_stage_and_next_action() {
    let mut s = state();
    for st in [Stage::Cut, Stage::Bump, Stage::Changelog] {
        s.record(st, StageOutcome::Done, "t");
    }
    s.tree = Some(TREE_1.into());
    let text = s.status_text();
    assert!(text.contains("stage: changelog"), "{text}");
    assert!(text.contains("next:  gate"), "{text}");
    assert!(
        text.contains(&format!("run the gate on tree {TREE_1}")),
        "{text}"
    );
    assert!(text.contains("--gate-passed"), "{text}");
}

#[test]
fn next_action_says_done_when_complete() {
    let mut s = state();
    for st in Stage::ALL {
        s.record(st, StageOutcome::Done, "t");
    }
    assert_eq!(s.next_stage(), None);
    assert!(s.next_action().contains("nothing left"));
    assert_eq!(s.status_json()["next"], serde_json::Value::Null);
}

// ---- fault injection / resume ---------------------------------------------

#[derive(Debug, PartialEq)]
struct Fault(String);

impl From<TrainError> for Fault {
    fn from(e: TrainError) -> Self {
        Fault(e.to_string())
    }
}

/// Counts how often each stage ran and fails once on `fault_at`.
struct Injector {
    runs: BTreeMap<Stage, u32>,
    fault_at: Option<Stage>,
}

impl StageRunner for Injector {
    type Error = Fault;
    fn run(&mut self, stage: Stage, _: &mut TrainState) -> Result<StageOutcome, Fault> {
        if self.fault_at == Some(stage) {
            self.fault_at = None;
            return Err(Fault(format!("killed before {stage}")));
        }
        *self.runs.entry(stage).or_default() += 1;
        Ok(StageOutcome::Done)
    }
}

#[test]
fn killing_between_any_two_stages_resumes_without_redoing_work() {
    for fault in Stage::ALL {
        let mut disk: Option<String> = None;
        let mut runner = Injector {
            runs: BTreeMap::new(),
            fault_at: Some(fault),
        };
        let mut s = state();
        let mut persist = |st: &TrainState| -> Result<(), Fault> {
            disk = Some(serde_json::to_string(st).unwrap());
            Ok(())
        };
        let err = drive(&mut s, &mut runner, &mut persist, &|| "t".into()).unwrap_err();
        assert_eq!(err, Fault(format!("killed before {fault}")));

        // A fresh process reads the state file and resumes.
        let mut resumed: TrainState = match &disk {
            Some(text) => serde_json::from_str(text).unwrap(),
            None => state(),
        };
        assert_eq!(resumed.next_stage(), Some(fault));
        let mut persist = |_: &TrainState| -> Result<(), Fault> { Ok(()) };
        drive(&mut resumed, &mut runner, &mut persist, &|| "t".into()).unwrap();
        for st in Stage::ALL {
            assert_eq!(
                runner.runs.get(&st),
                Some(&1),
                "{st} after fault at {fault}"
            );
        }
        assert_eq!(resumed.next_stage(), None);
    }
}

// ---- retry classifier -------------------------------------------------------

#[test]
fn network_class_failures_are_retryable() {
    for out in [
        "fatal: unable to access 'https://github.com/x/y/': Recv failure: Connection reset by peer",
        "error: RPC failed; curl 92 HTTP/2 stream 0 was not closed cleanly\nfatal: early EOF",
        "ssh: connect to host github.com port 22: Connection timed out",
        "gnutls_handshake() failed: The TLS connection was non-properly terminated.",
        "fatal: the remote end hung up unexpectedly",
        "error: operation too slow. Less than 1000 bytes/sec transferred",
        "Post \"https://api.github.com/graphql\": net/http: TLS handshake timeout",
        "fatal: Could not resolve host: github.com",
    ] {
        assert_eq!(classify_failure(out), FailureClass::Network, "{out}");
    }
}

#[test]
fn non_network_failures_stop() {
    for out in [
        "! [rejected]        main -> main (non-fast-forward)",
        "error: failed to push some refs: pre-push hook declined",
        "HTTP 403: Resource not accessible by integration",
        "fatal: tag 'v0.1.0-alpha.1' already exists",
        "",
    ] {
        assert_eq!(classify_failure(out), FailureClass::Fatal, "{out}");
    }
}

#[test]
fn backoff_doubles_and_caps() {
    let p = RetryPolicy {
        max_attempts: 10,
        base: Duration::from_secs(10),
        cap: Duration::from_secs(60),
        total: Duration::from_secs(1000),
    };
    let delays: Vec<u64> = (1..=6).map(|a| p.delay_before(a).as_secs()).collect();
    assert_eq!(delays, [0, 10, 20, 40, 60, 60]);
    assert_eq!(p.delay_before(200), Duration::from_secs(60));
}

#[test]
fn retry_retries_network_failures_then_succeeds() {
    let mut slept = Vec::new();
    let r = retry(&RetryPolicy::default(), &mut |d| slept.push(d), |attempt| {
        if attempt < 3 {
            Err("fatal: unable to access: connection reset".to_string())
        } else {
            Ok(attempt)
        }
    });
    assert_eq!(r, Ok(3));
    assert_eq!(slept.len(), 2);
}

#[test]
fn retry_stops_at_once_on_a_non_network_failure() {
    let mut calls = 0;
    let mut slept = 0;
    let r: Result<(), _> = retry(&RetryPolicy::default(), &mut |_| slept += 1, |_| {
        calls += 1;
        Err("pre-push hook declined".to_string())
    });
    let err = r.unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(slept, 0);
    assert_eq!(err.class, FailureClass::Fatal);
    assert!(err.to_string().contains("not retried"));
}

#[test]
fn retry_is_bounded_by_attempts_and_total_wait() {
    let p = RetryPolicy {
        max_attempts: 4,
        base: Duration::from_secs(1),
        cap: Duration::from_secs(10),
        total: Duration::from_secs(1000),
    };
    let mut calls = 0;
    let r: Result<(), _> = retry(&p, &mut |_| {}, |_| {
        calls += 1;
        Err("timeout".to_string())
    });
    assert_eq!(calls, 4);
    assert_eq!(r.unwrap_err().class, FailureClass::Network);

    let p = RetryPolicy {
        max_attempts: 100,
        base: Duration::from_secs(10),
        cap: Duration::from_secs(10),
        total: Duration::from_secs(25),
    };
    let mut calls = 0;
    let mut waited = Duration::ZERO;
    let gave_up = retry::<()>(&p, &mut |d| waited += d, |_| {
        calls += 1;
        Err("EOF".to_string())
    });
    assert!(gave_up.is_err());
    assert_eq!(calls, 3);
    assert!(waited <= p.total);
}

// ---- tags --------------------------------------------------------------------

#[test]
fn non_alpha_tags_are_refused_by_default() {
    assert!(check_tag_allowed("v0.1.0-alpha.157", DEFAULT_TAG_PATTERN).is_ok());
    for tag in [
        "v0.1.0-beta.1",
        "v0.1.0-rc.1",
        "v0.1.0",
        "0.1.0-alpha.1",
        "v0.1.0-alpha.1x",
    ] {
        assert!(
            matches!(
                check_tag_allowed(tag, DEFAULT_TAG_PATTERN),
                Err(TrainError::TagNotAllowed { .. })
            ),
            "{tag}"
        );
    }
}

#[test]
fn a_configured_pattern_admits_other_tags() {
    let beta = r"^v\d+\.\d+\.\d+-(alpha|beta)\.\d+$";
    assert!(check_tag_allowed("v0.1.0-beta.1", beta).is_ok());
    assert!(check_tag_allowed("v0.1.0", beta).is_err());
    assert!(matches!(
        check_tag_allowed("v1", "("),
        Err(TrainError::BadPattern(_))
    ));
}

#[test]
fn an_existing_tag_at_another_sha_refuses() {
    assert_eq!(tag_action("v1", None, SHA_A), Ok(TagAction::Create));
    assert_eq!(
        tag_action("v1", Some(SHA_A), SHA_A),
        Ok(TagAction::AlreadyThere)
    );
    let err = tag_action("v1", Some(SHA_B), SHA_A).unwrap_err();
    assert!(matches!(err, TrainError::TagMoved { .. }));
    assert!(err.to_string().contains("never moves or deletes a tag"));
}

// ---- land ----------------------------------------------------------------------

fn gate(tree: &str, main: &str, branch: &str) -> GateResult {
    GateResult {
        tree: tree.into(),
        main: main.into(),
        branch: branch.into(),
        passed: true,
        source: "operator".into(),
    }
}

fn facts<'a>(tree: &'a str, branch: &'a str, main: &'a str) -> LandFacts<'a> {
    LandFacts {
        branch_tree: tree,
        branch_now: branch,
        main_now: main,
        main_is_ancestor: true,
    }
}

#[test]
fn land_fast_forwards_when_gate_tree_and_main_match() {
    let g = gate(TREE_1, SHA_A, SHA_B);
    assert_eq!(
        check_land(Some(&g), facts(TREE_1, SHA_B, SHA_A)),
        Ok(LandAction::FastForward {
            from: SHA_A.into(),
            to: SHA_B.into()
        })
    );
    assert_eq!(
        check_land(Some(&g), facts(TREE_1, SHA_B, SHA_B)),
        Ok(LandAction::AlreadyLanded)
    );
}

/// Regression for "land never gates locally; refuses on stamp mismatch".
#[test]
fn land_refuses_on_tree_mismatch_or_moved_main() {
    assert_eq!(
        check_land(None, facts(TREE_1, SHA_B, SHA_A)),
        Err(TrainError::NotGated)
    );
    let mut failed = gate(TREE_1, SHA_A, SHA_B);
    failed.passed = false;
    assert_eq!(
        check_land(Some(&failed), facts(TREE_1, SHA_B, SHA_A)),
        Err(TrainError::NotGated)
    );
    let g = gate(TREE_1, SHA_A, SHA_B);
    let err = check_land(Some(&g), facts(TREE_2, SHA_B, SHA_A)).unwrap_err();
    assert!(matches!(err, TrainError::TreeMismatch { .. }));
    assert!(err.to_string().contains("stamp mismatch"));
    assert!(matches!(
        check_land(Some(&g), facts(TREE_1, SHA_B, SHA_C)),
        Err(TrainError::MainMoved { .. })
    ));
    assert!(matches!(
        check_land(Some(&g), facts(TREE_1, SHA_C, SHA_A)),
        Err(TrainError::BranchMoved { .. })
    ));
    let mut f = facts(TREE_1, SHA_B, SHA_A);
    f.main_is_ancestor = false;
    assert_eq!(check_land(Some(&g), f), Err(TrainError::NotFastForward));
}

// ---- push ------------------------------------------------------------------------

/// Regression for the `push-clean.sh` incident: a leaked dev
/// `THEGN_CONFIG_DIR` reached the relayed pre-push hook.
#[test]
fn push_env_removes_every_thegn_variable() {
    let removed = push_env_removals([
        "PATH",
        "THEGN_CONFIG_DIR",
        "HOME",
        "THEGN_STATE_DIR",
        "THEGN_CONFIG_DIR",
        "GIT_SSH_COMMAND",
        "XTHEGN_NOT_OURS",
    ]);
    assert_eq!(removed, ["THEGN_CONFIG_DIR", "THEGN_STATE_DIR"]);
}

#[test]
fn push_args_have_no_force_path() {
    let args = push_args(
        "origin",
        &["refs/heads/main:refs/heads/main"],
        Some("/srv/hooks"),
    )
    .unwrap();
    assert_eq!(
        args,
        [
            "-c",
            "core.hooksPath=/srv/hooks",
            "push",
            "--porcelain",
            "origin",
            "refs/heads/main:refs/heads/main"
        ]
    );
    assert!(!args.iter().any(|a| a.contains("force") || a == "-f"));
    for bad in [
        "+refs/heads/main:refs/heads/main",
        ":refs/tags/v1",
        "--force",
    ] {
        assert!(
            matches!(
                push_args("origin", &[bad], None),
                Err(TrainError::ForcedRefspec(_))
            ),
            "{bad}"
        );
    }
}

#[test]
fn keepalive_matches_the_long_hook_window() {
    assert!(SSH_KEEPALIVE_COMMAND.contains("ServerAliveInterval=30"));
    assert!(SSH_KEEPALIVE_COMMAND.contains("ServerAliveCountMax=240"));
}

// ---- tap -------------------------------------------------------------------------

const FORMULA: &str = include_str!("../tests/fixtures/release_train/thegn.rb");

#[test]
fn formula_fixture_passes_for_its_version() {
    check_formula(FORMULA, "0.1.0-alpha.157").unwrap();
    check_formula(FORMULA, "v0.1.0-alpha.157").unwrap();
}

#[test]
fn formula_check_fails_closed() {
    let wrong_version = check_formula(FORMULA, "0.1.0-alpha.158").unwrap_err();
    assert!(
        wrong_version
            .to_string()
            .contains("expected 0.1.0-alpha.158")
    );

    let linux = FORMULA.replace("aarch64-apple-darwin", "x86_64-unknown-linux-musl");
    assert!(
        check_formula(&linux, "0.1.0-alpha.157")
            .unwrap_err()
            .to_string()
            .contains("not a darwin archive")
    );

    let renamed = FORMULA.replace("thegn-v0.1.0-alpha.157-", "thegn-0.1.0-alpha.157-");
    assert!(check_formula(&renamed, "0.1.0-alpha.157").is_err());

    let other_release = FORMULA.replace("download/v0.1.0-alpha.157", "download/v0.1.0-alpha.156");
    assert!(check_formula(&other_release, "0.1.0-alpha.157").is_err());

    let short_sha = FORMULA.replace(
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "0123",
    );
    assert!(check_formula(&short_sha, "0.1.0-alpha.157").is_err());

    assert!(check_formula("class Thegn < Formula\nend\n", "0.1.0-alpha.157").is_err());
}

// ---- notes -----------------------------------------------------------------------

const CHANGELOG: &str = "\
# Changelog

## [Unreleased]

### Added

- not yet released

## [0.1.0-alpha.157] — 2026-12-13

### Added

- train

### Fixed

- a fix in 157

## [0.1.0-alpha.156] — 2026-12-10

### Fixed

- a fix in 156

### Changed

- a change in 156

## [0.1.0-alpha.155] — 2026-12-01

### Added

- old

[Unreleased]: https://example.invalid/compare/v0.1.0-alpha.157...HEAD
";

#[test]
fn notes_merge_every_section_since_the_last_published_by_category() {
    let notes = merge_notes(CHANGELOG, Some("0.1.0-alpha.155"));
    assert_eq!(
        notes,
        "### Added\n\n- train\n\n### Fixed\n\n- a fix in 157\n- a fix in 156\n\n### Changed\n\n- a change in 156\n"
    );
    let one = merge_notes(CHANGELOG, Some("0.1.0-alpha.156"));
    assert!(!one.contains("156"), "{one}");
    assert!(!one.contains("not yet released"));
}

#[test]
fn splice_notes_fills_an_empty_section_once() {
    let cut = "## [Unreleased]\n\n## [0.1.0-alpha.157] — 2026-12-13\n\n## [0.1.0-alpha.156] — 2026-12-10\n\n- old\n";
    let out = splice_notes(cut, "0.1.0-alpha.157", "### Added\n\n- train\n").unwrap();
    assert_eq!(
        out,
        "## [Unreleased]\n\n## [0.1.0-alpha.157] — 2026-12-13\n\n### Added\n\n- train\n\n## [0.1.0-alpha.156] — 2026-12-10\n\n- old\n"
    );
    let again = splice_notes(&out, "0.1.0-alpha.157", "### Added\n\n- train\n").unwrap_err();
    assert!(again.contains("already has entries"));
    assert!(splice_notes(cut, "0.1.0-alpha.999", "x").is_err());
}
