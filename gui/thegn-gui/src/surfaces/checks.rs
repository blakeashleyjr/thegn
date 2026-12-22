//! Pure decisions for the checks surface and bounded log viewer.

use crate::ui::text_input::TextInput;
use std::cell::RefCell;

/// Proposed check row; the current panel topic only publishes run name/state.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Check {
    pub id: String,
    pub run_id: Option<String>,
    pub job_id: Option<String>,
    pub workflow: String,
    pub name: String,
    pub state: String,
    pub duration_seconds: Option<u64>,
    pub log: Option<String>,
    #[serde(skip)]
    pub clean_lines: Vec<String>,
    #[serde(skip)]
    pub lower_lines: Vec<String>,
    /// Some rerun is possible for this row's run (see [`Check::controls`]).
    pub can_rerun: bool,
    /// The run can be cancelled.
    pub can_cancel: bool,
    /// The state word of the **run** the row belongs to (a job row's own
    /// `state` is the job's).
    #[serde(default)]
    pub run_state: String,
    /// What may be asked of the row's run.
    #[serde(default)]
    pub controls: RunControls,
}

/// Which jobs a rerun asks for, besides all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FailedScope {
    /// The failed jobs (`failed`).
    Failed,
    /// The failed or cancelled jobs (`failed_or_canceled`).
    FailedOrCancelled,
}

/// What the provider lets the user do to one run, from the `caps` the daemon
/// published and the run's state (and the run's own flags when it sent them).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RunControls {
    /// Trigger the selected workflow.
    pub trigger: bool,
    /// Rerun every job.
    pub rerun_all: bool,
    /// Rerun the failed jobs, with the scope the provider supports.
    pub rerun_failed: Option<FailedScope>,
    /// Cancel the run.
    pub cancel: bool,
}

/// The phase of a run or job, from either vocabulary the daemon uses
/// (`CiRunState`'s snake_case or a forge's status words).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Waiting to start.
    Pending,
    /// Running.
    Running,
    /// Finished and passed.
    Passed,
    /// Finished and failed.
    Failed,
    /// Cancelled.
    Cancelled,
    /// Anything else (skipped, unknown, a word this build does not know).
    Other,
}

impl Phase {
    /// The phase a state word names.
    pub fn of(word: &str) -> Self {
        match word.to_ascii_lowercase().as_str() {
            "pending" | "queued" | "waiting" => Self::Pending,
            "running" | "in_progress" => Self::Running,
            "pass" | "success" | "passed" | "completed" => Self::Passed,
            "fail" | "failure" | "failed" | "error" | "timed_out" => Self::Failed,
            "cancelled" | "canceled" => Self::Cancelled,
            _ => Self::Other,
        }
    }
}

/// What may be asked of a run in `phase` under `caps`. The same rules the
/// daemon applies when it publishes a run's flags, so a provider that cannot
/// rerun only the failed jobs never gets the button.
pub fn run_controls(phase: Phase, caps: &thegn_proto::control_dto::CiControlCaps) -> RunControls {
    RunControls {
        trigger: caps.trigger,
        rerun_all: caps.rerun_all && phase != Phase::Running,
        rerun_failed: if phase == Phase::Failed && caps.rerun_failed {
            Some(FailedScope::Failed)
        } else if matches!(phase, Phase::Failed | Phase::Cancelled) && caps.rerun_failed_or_canceled
        {
            Some(FailedScope::FailedOrCancelled)
        } else {
            None
        },
        cancel: caps.cancel && matches!(phase, Phase::Pending | Phase::Running),
    }
}

/// The CI action buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiButton {
    /// Trigger the selected workflow with its validated inputs.
    Trigger,
    /// Rerun every job of the run.
    RerunAll,
    /// Rerun only the failed jobs.
    RerunFailed,
    /// Cancel the run (confirms first).
    Cancel,
}

impl CiButton {
    /// The hit code of the button (`SurfaceHit::Action`).
    pub fn code(self) -> u8 {
        match self {
            Self::Trigger => 3,
            Self::RerunAll => 0,
            Self::Cancel => 1,
            Self::RerunFailed => 2,
        }
    }

    /// The button a hit code names.
    pub fn from_code(code: u8) -> Option<Self> {
        [
            Self::RerunAll,
            Self::Cancel,
            Self::RerunFailed,
            Self::Trigger,
        ]
        .into_iter()
        .find(|b| b.code() == code)
    }

    /// What it says.
    pub fn label(self) -> &'static str {
        match self {
            Self::Trigger => "Trigger workflow",
            Self::RerunAll => "Rerun all",
            Self::RerunFailed => "Rerun failed",
            Self::Cancel => "Cancel run",
        }
    }
}

/// What the buttons depend on outside the selected check.
#[derive(Clone, Copy, Debug)]
pub struct CiEnv {
    /// The daemon advertised `ci-control.v1`.
    pub control_v1: bool,
    /// A CI mutation is in flight.
    pub busy: Option<crate::net::CiOp>,
}

/// Whether `button` may be used on `check`, and why not when it may not.
pub fn availability(check: Option<&Check>, button: CiButton, env: CiEnv) -> Result<(), String> {
    if !env.control_v1 {
        return Err("this daemon has no CI controls (ci-control.v1)".into());
    }
    if let Some(op) = env.busy {
        return Err(format!("{} is in progress", op.label()));
    }
    let Some(check) = check else {
        return Err("No check row is selected".into());
    };
    if check.run_id.is_none() {
        return Err("the daemon sent no run id for this check".into());
    }
    if button == CiButton::Trigger && check.workflow.trim().is_empty() {
        return Err("select a workflow before triggering CI".into());
    }
    let ok = match button {
        CiButton::Trigger => check.controls.trigger,
        CiButton::RerunAll => check.controls.rerun_all,
        CiButton::RerunFailed => check.controls.rerun_failed.is_some(),
        CiButton::Cancel => check.controls.cancel,
    };
    if ok {
        return Ok(());
    }
    let phase = Phase::of(&check.run_state);
    Err(match (button, phase) {
        (CiButton::Trigger, _) => "this provider cannot trigger workflows".into(),
        (CiButton::Cancel, Phase::Pending | Phase::Running) => {
            "this provider cannot cancel runs".into()
        }
        (CiButton::Cancel, _) => "only a pending or running run can be cancelled".into(),
        (CiButton::RerunAll, Phase::Running) => {
            "a running run cannot be rerun; cancel it first".into()
        }
        (CiButton::RerunAll, _) => "this provider cannot rerun runs".into(),
        (CiButton::RerunFailed, Phase::Failed | Phase::Cancelled) => {
            "this provider cannot rerun only the failed jobs".into()
        }
        (CiButton::RerunFailed, _) => "only a failed run has failed jobs to rerun".into(),
    })
}

/// The wire scope of a rerun `button` for `check`.
pub fn rerun_scope(
    check: &Check,
    button: CiButton,
) -> Option<thegn_proto::control_dto::CiRerunScope> {
    use thegn_proto::control_dto::CiRerunScope as S;
    match button {
        CiButton::Trigger => None,
        CiButton::RerunAll => Some(S::All),
        CiButton::RerunFailed => check.controls.rerun_failed.map(|s| match s {
            FailedScope::Failed => S::Failed,
            FailedScope::FailedOrCancelled => S::FailedOrCanceled,
        }),
        CiButton::Cancel => None,
    }
}

fn json_id(v: Option<&serde_json::Value>) -> Option<String> {
    v.and_then(|v| {
        v.as_str()
            .map(str::to_owned)
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    })
    .filter(|s| !s.is_empty())
}

fn json_str<'a>(v: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(serde_json::Value::as_str))
        .filter(|s| !s.is_empty())
}

/// The checks of a `/v1/ci/runs` reply: one row per job of a run (a run
/// without jobs is one row), each carrying what may be asked of its run.
///
/// A run's controls come from the reply's `caps` and the run's state; a run
/// that states `can_rerun` or `can_cancel` itself (the daemon's panel topic
/// does) can only narrow them, never widen what the caps allow.
pub fn parse_runs(reply: &serde_json::Value) -> Option<Vec<Check>> {
    let runs = reply.get("runs").and_then(serde_json::Value::as_array)?;
    let caps: thegn_proto::control_dto::CiControlCaps = reply
        .get("caps")
        .and_then(|c| serde_json::from_value(c.clone()).ok())
        .unwrap_or_default();
    let mut out = Vec::new();
    for r in runs {
        let run_state = json_str(r, &["state", "conclusion", "status"]).unwrap_or("unknown");
        let phase = Phase::of(run_state);
        let mut controls = run_controls(phase, &caps);
        // A row that carries its controls whole (the demo's) is taken as is;
        // one that only states `can_rerun` / `can_cancel` (the daemon's panel
        // topic) can narrow what the caps allow, never widen it.
        if let Some(c) = r.get("controls")
            && let Ok(c) = serde_json::from_value::<RunControls>(c.clone())
        {
            controls = c;
        } else {
            if r.get("can_rerun").and_then(serde_json::Value::as_bool) == Some(false) {
                controls.rerun_all = false;
                controls.rerun_failed = None;
            }
            if r.get("can_cancel").and_then(serde_json::Value::as_bool) == Some(false) {
                controls.cancel = false;
            }
        }
        let run_id = json_id(r.get("run_id").or_else(|| r.get("id")));
        let workflow = json_str(r, &["workflow", "name"])
            .unwrap_or("CI")
            .to_owned();
        let run_name = json_str(r, &["name", "title"])
            .unwrap_or("check")
            .to_owned();
        let seconds = r
            .get("duration_seconds")
            .and_then(serde_json::Value::as_u64);
        let log = r.get("log").and_then(serde_json::Value::as_str);
        let mut row = |id: String, job_id: Option<String>, name: String, state: &str| {
            let mut check = Check {
                id,
                run_id: run_id.clone(),
                job_id,
                workflow: workflow.clone(),
                name,
                state: state.to_owned(),
                duration_seconds: seconds,
                log: log.map(str::to_owned),
                can_rerun: controls.rerun_all || controls.rerun_failed.is_some(),
                can_cancel: controls.cancel,
                run_state: run_state.to_owned(),
                controls,
                ..Check::default()
            };
            if let Some(log) = check.log.clone() {
                ChecksState::set_log(&mut check, log);
            }
            out.push(check);
        };
        let jobs = r
            .get("jobs")
            .and_then(serde_json::Value::as_array)
            .filter(|j| !j.is_empty());
        match jobs {
            Some(jobs) => {
                for j in jobs {
                    let job_id = json_id(j.get("id"));
                    let state =
                        json_str(j, &["state", "conclusion", "status"]).unwrap_or(run_state);
                    row(
                        format!(
                            "{}-{}",
                            run_id.as_deref().unwrap_or("run"),
                            job_id.as_deref().unwrap_or("job")
                        ),
                        job_id,
                        json_str(j, &["name"]).unwrap_or("job").to_owned(),
                        state,
                    );
                }
            }
            None => row(
                json_id(r.get("id")).unwrap_or_else(|| "run".into()),
                json_id(r.get("job_id")),
                run_name,
                run_state,
            ),
        }
    }
    Some(out)
}

/// `(revision, selected check, query, matching line indexes)`.
type MatchCache = (u64, usize, String, Vec<usize>);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChecksState {
    /// Repository whose CI list is displayed; mutations stay bound to it even
    /// if the sidebar selection changes while the surface is open.
    pub worktree: String,
    pub checks: Vec<Check>,
    pub unavailable: Option<String>,
    pub selected: usize,
    pub log_scroll: usize,
    pub search: TextInput,
    pub revision: u64,
    /// A rerun or cancel is in flight (nothing else may be sent meanwhile).
    pub busy: Option<crate::net::CiOp>,
    /// Exact target of the in-flight mutation, used to reject stale results.
    pub pending_target: Option<(String, String)>,
    /// Run whose rows a post-mutation fetch is allowed to replace.
    pub refresh_run_id: Option<String>,
    matches: RefCell<Option<MatchCache>>,
}

impl ChecksState {
    pub fn lines(&self) -> &[String] {
        self.checks
            .get(self.selected)
            .map_or(&[], |c| c.clean_lines.as_slice())
    }

    pub fn set_log(check: &mut Check, log: String) {
        let capped = cap_log(&log);
        let clean = strip_ansi(&capped);
        check.clean_lines = clean.lines().map(str::to_owned).collect();
        check.lower_lines = check
            .clean_lines
            .iter()
            .map(|line| line.to_lowercase())
            .collect();
        check.log = Some(capped);
    }

    pub fn matching_lines(&self) -> Vec<(usize, &str)> {
        let query = self.search.text().to_lowercase();
        let mut cache = self.matches.borrow_mut();
        let fresh = cache.as_ref().is_none_or(|(rev, selected, previous, _)| {
            *rev != self.revision || *selected != self.selected || previous != &query
        });
        if fresh {
            let indices = self
                .checks
                .get(self.selected)
                .map(|check| {
                    check
                        .lower_lines
                        .iter()
                        .enumerate()
                        .filter_map(|(i, line)| line.contains(&query).then_some(i))
                        .collect()
                })
                .unwrap_or_default();
            *cache = Some((self.revision, self.selected, query, indices));
        }
        let indices = cache
            .as_ref()
            .map(|(_, _, _, ids)| ids.clone())
            .unwrap_or_default();
        drop(cache);
        indices
            .into_iter()
            .filter_map(|i| self.lines().get(i).map(|line| (i, line.as_str())))
            .collect()
    }

    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.selected)
            .put(&self.log_scroll)
            .put(self.search.text())
            .put(&self.unavailable)
            .put(&self.revision)
            .put(&self.busy.map(crate::net::CiOp::label));
        for c in &self.checks {
            h.put(&c.id)
                .put(&c.run_id)
                .put(&c.job_id)
                .put(&c.workflow)
                .put(&c.name)
                .put(&c.state)
                .put(&c.duration_seconds)
                .put(&c.log)
                .put(&c.can_rerun)
                .put(&c.can_cancel)
                .put(&c.controls.trigger);
        }
    }
}

/// A row in the virtualized list, with workflow headings kept separate from
/// actionable check rows. The returned row order is deterministic and keeps
/// each workflow's checks in their original provider order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckListRow<'a> {
    Workflow(&'a str),
    Check { index: usize, check: &'a Check },
}

pub fn grouped_rows(checks: &[Check]) -> Vec<CheckListRow<'_>> {
    let mut groups = std::collections::BTreeMap::<&str, Vec<(usize, &Check)>>::new();
    for (index, check) in checks.iter().enumerate() {
        groups
            .entry(if check.workflow.is_empty() {
                "Other"
            } else {
                &check.workflow
            })
            .or_default()
            .push((index, check));
    }
    let mut rows = Vec::with_capacity(checks.len() + groups.len());
    for (workflow, checks) in groups {
        rows.push(CheckListRow::Workflow(workflow));
        rows.extend(
            checks
                .into_iter()
                .map(|(index, check)| CheckListRow::Check { index, check }),
        );
    }
    rows
}

/// Strip ANSI CSI and OSC sequences for safe, deterministic plain-text logs.
/// The viewer uses stripped logs; it does not interpret terminal control codes.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c != '\u{1b}' {
            if !c.is_control() || c == '\n' || c == '\t' {
                out.push(c);
            }
            continue;
        }
        let kind = chars.get(i).copied();
        if kind.is_some() {
            i += 1;
        }
        match kind {
            Some('[') => {
                while i < chars.len() {
                    let n = chars[i];
                    i += 1;
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some(']') => {
                while i < chars.len() {
                    let n = chars[i];
                    i += 1;
                    if n == '\u{7}' {
                        break;
                    }
                    if n == '\u{1b}' && chars.get(i) == Some(&'\\') {
                        i += 1;
                        break;
                    }
                }
            }
            Some(_) | None => {}
        }
    }
    out
}

pub fn matching_lines<'a>(lines: &'a [String], query: &str) -> Vec<(usize, &'a str)> {
    if query.is_empty() {
        return lines
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.as_str()))
            .collect();
    }
    let q = query.to_lowercase();
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            line.to_lowercase()
                .contains(&q)
                .then_some((i, line.as_str()))
        })
        .collect()
}

const MAX_CHECK_LOG_BYTES: usize = 1_048_576;

pub fn cap_log(log: &str) -> String {
    if log.len() <= MAX_CHECK_LOG_BYTES {
        return log.to_owned();
    }
    let mut end = MAX_CHECK_LOG_BYTES;
    while !log.is_char_boundary(end) {
        end -= 1;
    }
    log[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    use thegn_proto::control_dto::{CiControlCaps, CiRerunScope};

    fn caps(all: bool, failed: bool, either: bool, cancel: bool) -> CiControlCaps {
        CiControlCaps {
            trigger: false,
            rerun_all: all,
            rerun_failed: failed,
            rerun_failed_or_canceled: either,
            cancel,
        }
    }

    fn env() -> CiEnv {
        CiEnv {
            control_v1: true,
            busy: None,
        }
    }

    fn row(state: &str, c: CiControlCaps) -> Check {
        Check {
            run_id: Some("42".into()),
            run_state: state.into(),
            controls: run_controls(Phase::of(state), &c),
            ..Check::default()
        }
    }

    #[test]
    fn controls_follow_the_published_caps_and_the_runs_state() {
        let all = caps(true, true, true, true);
        let running = run_controls(Phase::Running, &all);
        assert!(!running.rerun_all && running.rerun_failed.is_none() && running.cancel);
        let failed = run_controls(Phase::Failed, &all);
        assert!(failed.rerun_all && !failed.cancel);
        assert_eq!(failed.rerun_failed, Some(FailedScope::Failed));
        let cancelled = run_controls(Phase::Cancelled, &all);
        assert_eq!(cancelled.rerun_failed, Some(FailedScope::FailedOrCancelled));
        // A provider that only reruns failed-or-cancelled gets that scope.
        let either = run_controls(Phase::Failed, &caps(false, false, true, false));
        assert_eq!(either.rerun_failed, Some(FailedScope::FailedOrCancelled));
        assert!(!either.rerun_all);
        // No caps, no controls, whatever the run's state.
        for phase in [Phase::Pending, Phase::Running, Phase::Passed, Phase::Failed] {
            assert_eq!(
                run_controls(phase, &caps(false, false, false, false)),
                RunControls::default()
            );
        }
    }

    #[test]
    fn a_button_is_enabled_only_when_its_control_is_and_says_why_otherwise() {
        let passed = row("pass", caps(true, true, true, true));
        assert_eq!(
            availability(Some(&passed), CiButton::RerunAll, env()),
            Ok(())
        );
        assert!(
            availability(Some(&passed), CiButton::RerunFailed, env())
                .unwrap_err()
                .contains("only a failed run")
        );
        assert!(
            availability(Some(&passed), CiButton::Cancel, env())
                .unwrap_err()
                .contains("pending or running")
        );
        let running = row("running", caps(true, true, true, true));
        assert_eq!(
            availability(Some(&running), CiButton::Cancel, env()),
            Ok(())
        );
        assert!(
            availability(Some(&running), CiButton::RerunAll, env())
                .unwrap_err()
                .contains("cancel it first")
        );
        let no_cancel = row("running", caps(true, true, true, false));
        assert!(
            availability(Some(&no_cancel), CiButton::Cancel, env())
                .unwrap_err()
                .contains("cannot cancel")
        );
        assert!(availability(None, CiButton::RerunAll, env()).is_err());
        let mut gone = CiEnv {
            control_v1: false,
            ..env()
        };
        assert!(
            availability(Some(&passed), CiButton::RerunAll, gone)
                .unwrap_err()
                .contains("ci-control.v1")
        );
        gone.control_v1 = true;
        gone.busy = Some(crate::net::CiOp::Cancel);
        assert!(
            availability(Some(&passed), CiButton::RerunAll, gone)
                .unwrap_err()
                .contains("in progress")
        );
        let mut no_run = passed.clone();
        no_run.run_id = None;
        assert!(availability(Some(&no_run), CiButton::RerunAll, env()).is_err());
    }

    #[test]
    fn the_failed_rerun_asks_for_the_scope_the_provider_supports() {
        let failed = row("fail", caps(true, true, false, false));
        assert_eq!(
            rerun_scope(&failed, CiButton::RerunAll),
            Some(CiRerunScope::All)
        );
        assert_eq!(
            rerun_scope(&failed, CiButton::RerunFailed),
            Some(CiRerunScope::Failed)
        );
        let either = row("fail", caps(false, false, true, false));
        assert_eq!(
            rerun_scope(&either, CiButton::RerunFailed),
            Some(CiRerunScope::FailedOrCanceled)
        );
        assert_eq!(rerun_scope(&failed, CiButton::Cancel), None);
    }

    #[test]
    fn a_runs_reply_becomes_one_row_per_job_with_the_runs_controls() {
        let reply = serde_json::json!({
            "caps": {"rerun_all": true, "rerun_failed": true, "cancel": true},
            "runs": [
                {"id": 7, "name": "CI", "state": "fail",
                 "jobs": [{"id": "j1", "name": "lint", "state": "pass"},
                          {"id": "j2", "name": "test", "state": "fail"}]},
                {"id": "8", "name": "Docs", "state": "running"}
            ]
        });
        let checks = parse_runs(&reply).unwrap();
        assert_eq!(checks.len(), 3);
        assert_eq!(
            (
                checks[0].run_id.as_deref(),
                checks[0].job_id.as_deref(),
                checks[0].state.as_str()
            ),
            (Some("7"), Some("j1"), "pass")
        );
        assert_eq!(checks[1].run_state, "fail");
        assert!(checks[1].controls.rerun_all && checks[1].controls.rerun_failed.is_some());
        assert!(!checks[1].controls.cancel);
        assert_eq!(checks[2].job_id, None, "a run with no jobs is one row");
        assert!(checks[2].controls.cancel && !checks[2].controls.rerun_all);
        assert!(
            checks
                .iter()
                .all(|c| c.workflow == "CI" || c.workflow == "Docs")
        );
    }

    #[test]
    fn a_run_that_says_it_cannot_is_believed_and_one_that_says_it_can_is_not() {
        let reply = serde_json::json!({
            "caps": {"rerun_all": true, "cancel": false},
            "runs": [
                {"id": 1, "state": "fail", "can_rerun": false},
                {"id": 2, "state": "running", "can_cancel": true}
            ]
        });
        let checks = parse_runs(&reply).unwrap();
        assert!(!checks[0].can_rerun, "the run narrows what the caps allow");
        assert!(!checks[1].can_cancel, "a run's flag cannot widen the caps");
        assert!(parse_runs(&serde_json::json!({"nope": 1})).is_none());
    }

    #[test]
    fn ansi_sequences_are_removed_and_plain_controls_are_dropped() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m\r\n"), "red\n");
        assert_eq!(strip_ansi("a\u{1b}]0;title\u{7}b"), "ab");
    }

    #[test]
    fn log_search_is_case_insensitive_and_reports_original_line_numbers() {
        let lines = vec![
            "Build ok".into(),
            "FAILED test".into(),
            "failed again".into(),
        ];
        assert_eq!(
            matching_lines(&lines, "failed")
                .iter()
                .map(|(i, _)| *i)
                .collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[test]
    fn log_text_is_capped_and_preprocessed_once_for_cached_search() {
        let mut check = Check::default();
        ChecksState::set_log(&mut check, "\u{1b}[31mStep 2: PASSED\u{1b}[0m\nnext".into());
        assert_eq!(check.clean_lines, ["Step 2: PASSED", "next"]);
        assert_eq!(check.lower_lines, ["step 2: passed", "next"]);
        let oversized = format!("{}tail", "x".repeat(MAX_CHECK_LOG_BYTES));
        assert_eq!(cap_log(&oversized).len(), MAX_CHECK_LOG_BYTES);
        assert!(!cap_log(&oversized).contains("tail"));
    }

    #[test]
    fn query_cache_tracks_the_selected_check_and_revision() {
        let mut state = ChecksState::default();
        let mut first = Check::default();
        ChecksState::set_log(&mut first, "step 2 passed".into());
        let mut second = Check::default();
        ChecksState::set_log(&mut second, "step 3 failed".into());
        state.checks = vec![first, second];
        state
            .search
            .apply(crate::ui::text_input::Edit::Insert("step".into()));
        assert_eq!(state.matching_lines().len(), 1);
        state.selected = 1;
        assert_eq!(state.matching_lines()[0].1, "step 3 failed");
        state.revision += 1;
        assert_eq!(state.matching_lines().len(), 1);
    }

    #[test]
    fn checks_are_grouped_by_workflow_and_preserve_row_indices() {
        let checks = vec![
            Check {
                workflow: "Build".into(),
                name: "compile".into(),
                ..Check::default()
            },
            Check {
                workflow: "Test".into(),
                name: "unit".into(),
                ..Check::default()
            },
            Check {
                workflow: "Build".into(),
                name: "package".into(),
                ..Check::default()
            },
        ];
        assert_eq!(
            grouped_rows(&checks),
            vec![
                CheckListRow::Workflow("Build"),
                CheckListRow::Check {
                    index: 0,
                    check: &checks[0]
                },
                CheckListRow::Check {
                    index: 2,
                    check: &checks[2]
                },
                CheckListRow::Workflow("Test"),
                CheckListRow::Check {
                    index: 1,
                    check: &checks[1]
                },
            ]
        );
    }
}
