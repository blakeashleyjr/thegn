//! Pure lane queue policy: persisted states, slot admission, and queued-row choice.
//!
//! This module has no database, process, or host dependencies. The daemon owns
//! those effects and uses these decisions to select work safely.

/// Structured outcome submitted by a lane reviewer.
///
/// This is deliberately separate from the dispatch's free-form handoff text:
/// callers must receive this value through the typed report path before a lane
/// can be considered landable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneVerdict {
    pub verdict: ReviewVerdict,
    pub defects: Vec<LaneDefect>,
    pub tests_added: Vec<String>,
    pub already_done: bool,
    pub summary: String,
}

/// Reviewer decision for one lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Ok,
    Fixed,
    Rejected,
}

impl ReviewVerdict {
    /// Stable word stored in the lane verification table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Fixed => "fixed",
            Self::Rejected => "rejected",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "ok" => Self::Ok,
            "fixed" => Self::Fixed,
            "rejected" => Self::Rejected,
            _ => return None,
        })
    }
}

/// One defect found while reviewing the lane's changes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneDefect {
    pub path: String,
    pub line: u32,
    pub text: String,
}

/// Validate decoded reviewer text with the same limits and terminal-safe
/// encoding used by dispatch reports. The aggregate cap prevents many small
/// fields from bypassing the report bound.
pub fn validate_lane_verdict(mut verdict: LaneVerdict) -> Result<LaneVerdict, String> {
    fn clean(field: &str, value: &str) -> Result<String, String> {
        if value.chars().count() > crate::pipeline_report::REPORT_MAX_CHARS {
            return Err(format!(
                "{field} exceeds {} characters",
                crate::pipeline_report::REPORT_MAX_CHARS
            ));
        }
        crate::pipeline_report::report_text(value).map_err(|error| format!("{field}: {error}"))
    }

    verdict.summary = clean("summary", &verdict.summary)?;
    let mut total = verdict.summary.chars().count();
    for defect in &mut verdict.defects {
        defect.path = clean("defects[].path", &defect.path)?;
        defect.text = clean("defects[].text", &defect.text)?;
        total = total.saturating_add(defect.path.chars().count());
        total = total.saturating_add(defect.text.chars().count());
    }
    for test in &mut verdict.tests_added {
        *test = clean("tests_added[]", test)?;
        total = total.saturating_add(test.chars().count());
    }
    if total > crate::pipeline_report::REPORT_MAX_CHARS {
        return Err(format!(
            "verdict report exceeds {} characters",
            crate::pipeline_report::REPORT_MAX_CHARS
        ));
    }
    Ok(verdict)
}

/// Whether a present reviewer decision permits automatic landing.
///
/// A missing verdict and `rejected` both fail closed.
pub fn verdict_is_autoland_eligible(verdict: Option<&LaneVerdict>) -> bool {
    matches!(
        verdict.map(|report| report.verdict),
        Some(ReviewVerdict::Ok | ReviewVerdict::Fixed)
    )
}
/// Persisted lifecycle state for one lane attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneState {
    Queued,
    Running,
    Done,
    Failed,
    Rejected,
    Interrupted,
}

impl LaneState {
    /// Stable word stored in the lane table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Interrupted => "interrupted",
        }
    }

    /// Parse a persisted lane state.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "rejected" => Self::Rejected,
            "interrupted" => Self::Interrupted,
            _ => return None,
        })
    }

    /// Whether this attempt no longer occupies a live lane slot.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Rejected | Self::Interrupted
        )
    }

    /// Whether one attempt may move directly to `next`.
    pub fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Queued, Self::Running | Self::Rejected)
                | (Self::Running, Self::Done | Self::Failed | Self::Interrupted)
        )
    }
}

/// Minimal queued-job facts used by the deterministic next-lane policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedLane {
    pub id: i64,
    pub priority: i64,
}

/// Whether another lane can start without exceeding the configured slot cap.
pub fn has_slot(running: usize, slots: usize) -> bool {
    running < slots
}

/// Select the highest-priority queued lane, breaking ties by oldest id.
pub fn next_queued(rows: &[QueuedLane]) -> Option<i64> {
    rows.iter()
        .max_by(|left, right| {
            left.priority
                .cmp(&right.priority)
                .then_with(|| right.id.cmp(&left.id))
        })
        .map(|row| row.id)
}

/// Whether a reviewed lane has an admissible exact-head verifier candidate.
pub fn verification_eligible(
    head_sha: &str,
    reviewed_head_sha: &str,
    commits_ahead: u32,
    verdict: ReviewVerdict,
) -> bool {
    commits_ahead > 0
        && matches!(verdict, ReviewVerdict::Ok | ReviewVerdict::Fixed)
        && head_sha == reviewed_head_sha
}

#[cfg(test)]
mod tests {
    use super::{
        LaneDefect, LaneState, LaneVerdict, QueuedLane, ReviewVerdict, has_slot, next_queued,
        validate_lane_verdict, verdict_is_autoland_eligible, verification_eligible,
    };

    #[test]
    fn typed_verdict_uses_lowercase_wire_values_and_rejects_unknown_fields() {
        let verdict = LaneVerdict {
            verdict: ReviewVerdict::Fixed,
            defects: vec![LaneDefect {
                path: "src/lib.rs".to_owned(),
                line: 12,
                text: "missing guard".to_owned(),
            }],
            tests_added: vec!["review_rejects_missing_guard".to_owned()],
            already_done: false,
            summary: "Fixed the missing guard.".to_owned(),
        };
        let encoded = serde_json::to_string(&verdict).unwrap();
        assert!(encoded.contains(r#""verdict":"fixed""#));
        assert_eq!(
            serde_json::from_str::<LaneVerdict>(&encoded).unwrap(),
            verdict
        );
        assert!(serde_json::from_str::<LaneVerdict>(
            r#"{"verdict":"ok","defects":[],"tests_added":[],"already_done":true,"summary":"done","extra":true}"#
        )
        .is_err());
    }

    #[test]
    fn verdict_validation_rejects_oversized_fields_and_aggregate_reports() {
        let oversized = "x".repeat(crate::pipeline_report::REPORT_MAX_CHARS + 1);
        let verdict = LaneVerdict {
            verdict: ReviewVerdict::Ok,
            defects: vec![LaneDefect {
                path: "src/lib.rs".to_owned(),
                line: 1,
                text: "existing defect".to_owned(),
            }],
            tests_added: Vec::new(),
            already_done: false,
            summary: "valid summary".to_owned(),
        };
        for (field, verdict) in [
            (
                "summary",
                LaneVerdict {
                    summary: oversized.clone(),
                    ..verdict.clone()
                },
            ),
            (
                "defects[].path",
                LaneVerdict {
                    defects: vec![LaneDefect {
                        path: oversized.clone(),
                        ..verdict.defects[0].clone()
                    }],
                    ..verdict.clone()
                },
            ),
            (
                "defects[].text",
                LaneVerdict {
                    defects: vec![LaneDefect {
                        text: oversized.clone(),
                        ..verdict.defects[0].clone()
                    }],
                    ..verdict.clone()
                },
            ),
            (
                "tests_added[]",
                LaneVerdict {
                    tests_added: vec![oversized.clone()],
                    ..verdict.clone()
                },
            ),
        ] {
            let error = validate_lane_verdict(verdict).unwrap_err();
            assert!(error.contains(field), "{error}");
        }

        let verdict = LaneVerdict {
            verdict: ReviewVerdict::Ok,
            defects: Vec::new(),
            tests_added: vec!["x".repeat(9_000), "y".repeat(8_000)],
            already_done: false,
            summary: "valid summary".to_owned(),
        };
        assert!(
            validate_lane_verdict(verdict)
                .unwrap_err()
                .contains("verdict report")
        );
    }

    #[test]
    fn verdict_validation_encodes_nested_control_and_format_characters() {
        let encoded = serde_json::json!({
            "verdict": "fixed",
            "defects": [{
                "path": "src/\u{1b}lib.rs",
                "line": 1,
                "text": "bad\u{202e} text",
            }],
            "tests_added": ["test\u{200b}name"],
            "already_done": false,
            "summary": "fixed\u{2028}issue",
        });
        let verdict: LaneVerdict = serde_json::from_str(&encoded.to_string()).unwrap();
        let validated = validate_lane_verdict(verdict).unwrap();
        assert_eq!(validated.defects[0].path, "src/\u{fffd}lib.rs");
        assert_eq!(validated.defects[0].text, "bad\u{fffd} text");
        assert_eq!(validated.tests_added[0], "test\u{fffd}name");
        assert_eq!(validated.summary, "fixed\u{fffd}issue");
    }

    #[test]
    fn only_ok_and_fixed_verdicts_are_autoland_eligible() {
        let make = |verdict| LaneVerdict {
            verdict,
            defects: Vec::new(),
            tests_added: Vec::new(),
            already_done: false,
            summary: String::new(),
        };
        assert!(!verdict_is_autoland_eligible(None));
        assert!(verdict_is_autoland_eligible(Some(&make(ReviewVerdict::Ok))));
        assert!(verdict_is_autoland_eligible(Some(&make(
            ReviewVerdict::Fixed
        ))));
        assert!(!verdict_is_autoland_eligible(Some(&make(
            ReviewVerdict::Rejected
        ))));
    }

    #[test]
    fn slot_admission_never_exceeds_resized_capacity() {
        let slots = 2;
        let running = 3;
        assert!(!has_slot(running, slots));
        assert!(!has_slot(running + 1, slots));
        assert!(has_slot(slots - 1, slots));
        assert!(!has_slot(0, 0));
    }

    #[test]
    fn next_queued_prefers_priority_then_oldest_id() {
        let rows = [
            QueuedLane { id: 3, priority: 1 },
            QueuedLane { id: 2, priority: 4 },
            QueuedLane { id: 1, priority: 4 },
        ];
        assert_eq!(next_queued(&rows), Some(1));
        assert_eq!(next_queued(&[]), None);
    }

    #[test]
    fn lane_state_words_round_trip_and_terminal_states_are_classified() {
        for state in [
            LaneState::Queued,
            LaneState::Running,
            LaneState::Done,
            LaneState::Failed,
            LaneState::Rejected,
            LaneState::Interrupted,
        ] {
            assert_eq!(LaneState::parse(state.as_str()), Some(state));
            assert_eq!(
                state.is_terminal(),
                state != LaneState::Queued && state != LaneState::Running
            );
        }
        assert_eq!(LaneState::parse("unknown"), None);
    }

    #[test]
    fn lane_attempt_transitions_allow_only_start_and_terminal_outcomes() {
        use LaneState::*;
        for (from, to) in [
            (Queued, Running),
            (Queued, Rejected),
            (Running, Done),
            (Running, Failed),
            (Running, Interrupted),
        ] {
            assert!(from.can_transition_to(to), "{from:?} -> {to:?}");
        }
        for terminal in [Done, Failed, Rejected, Interrupted] {
            assert!(terminal.is_terminal());
            for next in [Queued, Running, Done, Failed, Rejected, Interrupted] {
                assert!(
                    !terminal.can_transition_to(next),
                    "{terminal:?} -> {next:?}"
                );
            }
        }
        assert!(!Queued.can_transition_to(Done));
        assert!(!Running.can_transition_to(Queued));
    }

    #[test]
    fn verification_requires_admissible_verdict_commits_and_the_exact_reviewed_head() {
        assert!(verification_eligible("abc", "abc", 1, ReviewVerdict::Ok));
        assert!(verification_eligible("abc", "abc", 1, ReviewVerdict::Fixed));
        assert!(!verification_eligible("abc", "abc", 0, ReviewVerdict::Ok));
        assert!(!verification_eligible(
            "abc",
            "abc",
            1,
            ReviewVerdict::Rejected
        ));
        assert!(!verification_eligible("def", "abc", 1, ReviewVerdict::Ok));
    }
}
