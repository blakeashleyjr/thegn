//! Exact-head verifier admission to a remote builder.
//!
//! The configured command is operator-owned lane configuration. It is carried
//! as data through this boundary and is never derived from a lane, issue, or
//! builder response.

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
}

/// A verifier request bound to the lane claim's exact commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifierRequest {
    pub lane_id: i64,
    pub head_sha: String,
    pub command: String,
    pub tests: TestScope,
}

/// Authoritative completion or typed indication that the builder was unreachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifierResult {
    Completed {
        job_id: String,
        exit_code: i32,
        output: String,
    },
    Unreachable {
        reason: String,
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
    fn submit(&self, request: &VerifierRequest) -> VerifierResult;
}

/// Submit one claimed lane to its builder using only trusted verifier settings.
///
/// The builder's job id and exit code are returned verbatim as authoritative
/// completion evidence. This blocks while the builder runs, so callers must
/// invoke it from a worker thread, never the host event loop.
pub fn admit(
    builder: &dyn VerifierBuilder,
    lane_id: i64,
    claimed_head_sha: &str,
    config: &VerifierConfig,
) -> VerifierResult {
    builder.submit(&VerifierRequest {
        lane_id,
        head_sha: claimed_head_sha.to_owned(),
        command: config.command.clone(),
        tests: config.tests,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeBuilder {
        seen: Mutex<Vec<VerifierRequest>>,
        result: VerifierResult,
    }

    impl VerifierBuilder for FakeBuilder {
        fn submit(&self, request: &VerifierRequest) -> VerifierResult {
            self.seen.lock().unwrap().push(request.clone());
            self.result.clone()
        }
    }

    fn fake(result: VerifierResult) -> FakeBuilder {
        FakeBuilder {
            seen: Mutex::new(Vec::new()),
            result,
        }
    }

    #[test]
    fn admission_forwards_configured_command_scope_and_claimed_head() {
        for tests in [TestScope::None, TestScope::Affected, TestScope::All] {
            let builder = fake(VerifierResult::Completed {
                job_id: "builder-job-42".into(),
                exit_code: 0,
                output: "finished".into(),
            });
            let config = VerifierConfig {
                command: "cargo clippy --workspace --all-targets -- -D warnings".into(),
                tests,
            };

            let result = admit(&builder, 17, "abc123", &config);

            assert_eq!(
                builder.seen.lock().unwrap().as_slice(),
                &[VerifierRequest {
                    lane_id: 17,
                    head_sha: "abc123".into(),
                    command: config.command,
                    tests,
                }]
            );
            assert_eq!(
                result,
                VerifierResult::Completed {
                    job_id: "builder-job-42".into(),
                    exit_code: 0,
                    output: "finished".into(),
                }
            );
        }
    }

    #[test]
    fn nonzero_exit_fails_even_when_output_is_benign() {
        let builder = fake(VerifierResult::Completed {
            job_id: "builder-job-43".into(),
            exit_code: 2,
            output: "Finished successfully".into(),
        });

        let result = admit(
            &builder,
            18,
            "def456",
            &VerifierConfig {
                command: "cargo test".into(),
                tests: TestScope::None,
            },
        );

        assert!(!result.succeeded());
        assert_eq!(
            result,
            VerifierResult::Completed {
                job_id: "builder-job-43".into(),
                exit_code: 2,
                output: "Finished successfully".into(),
            }
        );
    }

    #[test]
    fn unreachable_builder_is_returned_as_a_typed_result() {
        let builder = fake(VerifierResult::Unreachable {
            reason: "builder did not answer".into(),
        });

        let result = admit(
            &builder,
            19,
            "789abc",
            &VerifierConfig {
                command: "cargo clippy".into(),
                tests: TestScope::Affected,
            },
        );

        assert_eq!(
            result,
            VerifierResult::Unreachable {
                reason: "builder did not answer".into(),
            }
        );
        assert!(!result.succeeded());
    }
}
