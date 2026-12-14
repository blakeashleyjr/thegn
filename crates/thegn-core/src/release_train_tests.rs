use super::*;

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TREE_1: &str = "1111111111111111111111111111111111111111";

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
    assert!(text.contains("first unavailable stage"), "{text}");
    assert!(text.contains(TREE_1), "{text}");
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

// ---- notes -----------------------------------------------------------------------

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

#[test]
fn release_notes_reject_prose_only_and_user_supplied_release_headings() {
    assert!(validate_release_notes("release notes only\n").is_err());
    assert!(
        validate_release_notes("## [0.1.0-alpha.158] — 2026-12-14\n\n### Added\n\n- item\n")
            .is_err()
    );
    assert!(validate_release_notes("### Added\n\n- valid entry\n").is_ok());
}
