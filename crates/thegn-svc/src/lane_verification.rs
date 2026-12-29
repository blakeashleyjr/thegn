//! Exact-head verifier admission to a remote builder.
//!
//! The verifier receives the exact-commit source object so the runner can
//! recapture the pinned Git tree before staging it. The configured command and
//! test scope remain trusted verifier settings.

use std::time::Duration;

use crate::selected_job::{
    ExactCommitSource, RunnerRefusal, SelectedCancel, SelectedCompletion, SelectedFailure,
    SelectedJobResult,
};

/// Default wall-clock budget for one verifier run; matches the previous fixed value.
pub const DEFAULT_VERIFIER_DEADLINE: Duration = Duration::from_secs(60 * 60);

/// Test selection configured for the lane verifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestScope {
    /// Run only the configured verifier command.
    None,
    /// Run tests affected by the claimed commit.
    Affected,
    /// Run the complete configured test suite.
    All,
}

/// Trusted verifier settings forwarded unchanged to the selected builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifierConfig {
    pub command: String,
    pub tests: TestScope,
    pub deadline: Duration,
}

/// A verifier request bound to the lane claim's exact commit object.
#[derive(Debug, Clone)]
pub struct VerifierRequest {
    pub lane_id: i64,
    pub head_sha: String,
    pub source: ExactCommitSource,
    pub slice: VerifierSlice,
    pub command: String,
    pub tests: TestScope,
    pub deadline: Duration,
    pub cancel: SelectedCancel,
}

/// The only execution slice admitted by the lane verifier contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifierSlice {
    Lanes,
}

/// Proven completion, proven pre-launch unreachability, or an attempt whose
/// outcome remains uncertain and must not be submitted a second time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifierResult {
    Completed {
        attempt_id: Option<String>,
        exit_code: i32,
        output: String,
    },
    Unreachable {
        reason: String,
    },
    Refused {
        reason: String,
    },
    Indeterminate {
        attempt_id: Option<String>,
        reason: String,
        output: String,
    },
}

impl VerifierResult {
    /// Whether the builder reported a successful process exit.
    pub fn succeeded(&self) -> bool {
        matches!(self, Self::Completed { exit_code: 0, .. })
    }
}

/// Builder contract for an exact-head lane verifier job.
pub trait VerifierBuilder: Send + Sync {
    /// Return the runner receipt or its typed pre-launch/uncertain failure.
    fn submit(&self, request: &VerifierRequest) -> Result<SelectedJobResult, SelectedFailure>;
}

/// Route trusted verifier configuration through the exact-commit SSH runner.
impl VerifierBuilder for crate::ssh_job::SshSelectedRunner {
    fn submit(&self, request: &VerifierRequest) -> Result<SelectedJobResult, SelectedFailure> {
        if request.source.commit() != request.head_sha {
            return Err(SelectedFailure::Refused(RunnerRefusal::WrongSource));
        }
        self.submit_verifier(
            &request.source,
            request.slice,
            &request.command,
            request.tests,
            request.deadline,
            &request.cancel,
        )
        .map_err(SelectedFailure::Refused)
    }
}

/// Submit one claimed lane using only trusted verifier settings and its pinned
/// source. This blocks while the builder runs, so callers must invoke it from a
/// worker thread, never the host event loop. Cancelling `cancel` stops the
/// remote job; a token already cancelled returns `Refused` without contacting
/// the builder.
pub fn admit(
    builder: &dyn VerifierBuilder,
    lane_id: i64,
    claimed_head_sha: &str,
    source: &ExactCommitSource,
    config: &VerifierConfig,
    cancel: &SelectedCancel,
) -> VerifierResult {
    if cancel.is_cancelled() {
        return VerifierResult::Refused {
            reason: "verifier cancelled before submission".into(),
        };
    }
    if source.commit() != claimed_head_sha {
        return VerifierResult::Indeterminate {
            attempt_id: None,
            reason: "verifier source is not bound to the claimed commit".into(),
            output: String::new(),
        };
    }
    let request = VerifierRequest {
        lane_id,
        head_sha: claimed_head_sha.to_owned(),
        source: source.clone(),
        slice: VerifierSlice::Lanes,
        command: config.command.clone(),
        tests: config.tests,
        deadline: config.deadline,
        cancel: cancel.clone(),
    };
    match builder.submit(&request) {
        Ok(receipt) => translate_receipt(receipt),
        Err(SelectedFailure::Refused(RunnerRefusal::RunnerUnavailable(reason))) => {
            VerifierResult::Unreachable { reason }
        }
        Err(SelectedFailure::Refused(refusal)) => VerifierResult::Refused {
            reason: refusal.to_string(),
        },
        Err(SelectedFailure::Unproven(refusal)) => VerifierResult::Indeterminate {
            attempt_id: None,
            reason: refusal.to_string(),
            output: String::new(),
        },
    }
}

fn translate_receipt(receipt: SelectedJobResult) -> VerifierResult {
    let attempt_id = receipt.attempt_id;
    match receipt.completion {
        SelectedCompletion::Exited(exit_code) => VerifierResult::Completed {
            attempt_id,
            exit_code,
            output: receipt.log_tail,
        },
        SelectedCompletion::Cancelled => VerifierResult::Indeterminate {
            attempt_id,
            reason: "verifier run was cancelled".into(),
            output: receipt.log_tail,
        },
        completion => VerifierResult::Indeterminate {
            attempt_id,
            reason: format!("builder returned an unproven verifier outcome: {completion:?}"),
            output: receipt.log_tail,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selected_job::{Digest, SelectedCompletion};
    use std::sync::Mutex;

    struct FakeBuilder {
        seen: Mutex<Vec<VerifierRequest>>,
        result: Result<SelectedJobResult, SelectedFailure>,
    }

    impl VerifierBuilder for FakeBuilder {
        fn submit(&self, request: &VerifierRequest) -> Result<SelectedJobResult, SelectedFailure> {
            self.seen.lock().unwrap().push(request.clone());
            self.result.clone()
        }
    }

    fn source(commit: &str) -> ExactCommitSource {
        ExactCommitSource::new("/workspace", commit)
    }

    fn receipt(
        completion: SelectedCompletion,
        attempt_id: Option<&str>,
        output: &str,
    ) -> SelectedJobResult {
        SelectedJobResult {
            attempt_id: attempt_id.map(str::to_owned),
            runner: "ssh-build-host".into(),
            recipe: crate::selected_job::Recipe::CargoTest,
            source: Digest::of(b"pinned tree"),
            completion,
            log_tail: output.into(),
            truncated: false,
        }
    }

    fn fake(result: Result<SelectedJobResult, SelectedFailure>) -> FakeBuilder {
        FakeBuilder {
            seen: Mutex::new(Vec::new()),
            result,
        }
    }

    #[test]
    fn production_builder_contract_forwards_pinned_source_command_slice_and_scopes() {
        for tests in [TestScope::None, TestScope::Affected, TestScope::All] {
            let builder = fake(Ok(receipt(
                SelectedCompletion::Exited(0),
                Some("job-42"),
                "done",
            )));
            let source = source("abc123");
            let config = VerifierConfig {
                command: "cargo clippy --workspace --all-targets -- -D warnings".into(),
                tests,
                deadline: Duration::from_secs(90),
            };

            let result = admit(
                &builder,
                17,
                "abc123",
                &source,
                &config,
                &SelectedCancel::new(),
            );
            let seen = builder.seen.lock().unwrap();

            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].lane_id, 17);
            assert_eq!(seen[0].head_sha, "abc123");
            assert_eq!(seen[0].source.commit(), "abc123");
            assert_eq!(seen[0].slice, VerifierSlice::Lanes);
            assert_eq!(seen[0].command, config.command);
            assert_eq!(seen[0].tests, tests);
            assert_eq!(seen[0].deadline, config.deadline);
            assert_eq!(
                result,
                VerifierResult::Completed {
                    attempt_id: Some("job-42".into()),
                    exit_code: 0,
                    output: "done".into(),
                }
            );
        }
    }

    #[test]
    fn nonzero_exit_fails_even_when_output_is_benign_and_preserves_attempt_id() {
        let builder = fake(Ok(receipt(
            SelectedCompletion::Exited(2),
            Some("job-43"),
            "Finished successfully",
        )));

        let result = admit(
            &builder,
            18,
            "def456",
            &source("def456"),
            &VerifierConfig {
                command: "cargo test".into(),
                tests: TestScope::None,
                deadline: DEFAULT_VERIFIER_DEADLINE,
            },
            &SelectedCancel::new(),
        );

        assert!(!result.succeeded());
        assert_eq!(
            result,
            VerifierResult::Completed {
                attempt_id: Some("job-43".into()),
                exit_code: 2,
                output: "Finished successfully".into(),
            }
        );
    }

    #[test]
    fn unreachable_builder_is_typed_and_indeterminate_receipt_stays_distinct() {
        let unreachable = fake(Err(SelectedFailure::Refused(
            RunnerRefusal::RunnerUnavailable("ssh-build-host".into()),
        )));
        assert_eq!(
            admit(
                &unreachable,
                19,
                "789abc",
                &source("789abc"),
                &VerifierConfig {
                    command: "cargo clippy".into(),
                    tests: TestScope::Affected,
                    deadline: DEFAULT_VERIFIER_DEADLINE,
                },
                &SelectedCancel::new(),
            ),
            VerifierResult::Unreachable {
                reason: "ssh-build-host".into()
            },
        );

        let uncertain = fake(Ok(receipt(
            SelectedCompletion::Indeterminate,
            Some("job-maybe-running"),
            "connection lost",
        )));
        assert!(matches!(
            admit(
                &uncertain,
                19,
                "789abc",
                &source("789abc"),
                &VerifierConfig {
                    command: "cargo clippy".into(),
                    tests: TestScope::Affected,
                    deadline: DEFAULT_VERIFIER_DEADLINE,
                },
                &SelectedCancel::new(),
            ),
            VerifierResult::Indeterminate { attempt_id: Some(id), .. } if id == "job-maybe-running"
        ));
    }

    #[test]
    fn caller_cancel_token_is_shared_with_the_builder() {
        let builder = fake(Ok(receipt(
            SelectedCompletion::Exited(0),
            Some("job-50"),
            "done",
        )));
        let cancel = SelectedCancel::new();

        assert!(
            admit(
                &builder,
                20,
                "abc123",
                &source("abc123"),
                &VerifierConfig {
                    command: "cargo test".into(),
                    tests: TestScope::None,
                    deadline: DEFAULT_VERIFIER_DEADLINE,
                },
                &cancel,
            )
            .succeeded()
        );

        let seen = builder.seen.lock().unwrap();
        assert!(!seen[0].cancel.is_cancelled());
        cancel.cancel();
        assert!(seen[0].cancel.is_cancelled());
    }

    #[test]
    fn pre_cancelled_admit_returns_without_submitting() {
        let builder = fake(Ok(receipt(
            SelectedCompletion::Exited(0),
            Some("job-50"),
            "done",
        )));
        let cancel = SelectedCancel::new();
        cancel.cancel();

        let result = admit(
            &builder,
            20,
            "abc123",
            &source("abc123"),
            &VerifierConfig {
                command: "cargo test".into(),
                tests: TestScope::None,
                deadline: DEFAULT_VERIFIER_DEADLINE,
            },
            &cancel,
        );

        assert_eq!(
            result,
            VerifierResult::Refused {
                reason: "verifier cancelled before submission".into(),
            }
        );
        assert!(builder.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn cancelled_receipt_is_indeterminate_and_keeps_attempt_id() {
        let builder = fake(Ok(receipt(
            SelectedCompletion::Cancelled,
            Some("job-51"),
            "partial",
        )));

        assert_eq!(
            admit(
                &builder,
                21,
                "abc123",
                &source("abc123"),
                &VerifierConfig {
                    command: "cargo test".into(),
                    tests: TestScope::None,
                    deadline: DEFAULT_VERIFIER_DEADLINE,
                },
                &SelectedCancel::new(),
            ),
            VerifierResult::Indeterminate {
                attempt_id: Some("job-51".into()),
                reason: "verifier run was cancelled".into(),
                output: "partial".into(),
            }
        );
    }
}
