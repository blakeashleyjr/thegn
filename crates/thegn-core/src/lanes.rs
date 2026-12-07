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

/// One defect found while reviewing the lane's changes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneDefect {
    pub path: String,
    pub line: u32,
    pub text: String,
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

#[cfg(test)]
mod tests {
    use super::{
        LaneDefect, LaneState, LaneVerdict, QueuedLane, ReviewVerdict, has_slot, next_queued,
        verdict_is_autoland_eligible,
    };

    #[test]
    fn typed_verdict_round_trips_and_unknown_fields_are_rejected() {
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
        assert_eq!(serde_json::from_str::<LaneVerdict>(&encoded).unwrap(), verdict);
        assert!(serde_json::from_str::<LaneVerdict>(
            r#"{"verdict":"ok","defects":[],"tests_added":[],"already_done":true,"summary":"done","extra":true}"#
        )
        .is_err());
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
        assert!(verdict_is_autoland_eligible(Some(&make(ReviewVerdict::Fixed))));
        assert!(!verdict_is_autoland_eligible(Some(&make(ReviewVerdict::Rejected))));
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
}
