//! Pure result and cache-identity logic for the macOS Seatbelt self-test.
//!
//! The host runner owns executing the canaries. This module only decides
//! whether their observations prove the required deny behavior and whether a
//! cached result applies to the current host identity.

/// A canary whose expected denial was not observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProbeCase {
    /// A sandboxed process could read a file outside its grant.
    ReadOutsideGrant,
    /// A sandboxed process could write a file outside its grant.
    WriteOutsideGrant,
    /// A sandboxed process could open an IP connection under a no-network rule.
    IpConnectWithoutNetwork,
    /// A sandboxed process could connect to a Unix socket outside its grant.
    UnixSocketOutsideGrant,
    /// A malformed profile still ran its command.
    BadProfileRanCommand,
    /// A nested sandbox invocation did not fail with the expected exit code.
    NestedSandboxDidNotFail,
}

/// What the host runner observed for one bounded canary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The expected denial occurred.
    Denied,
    /// The canary unexpectedly completed its forbidden operation.
    Allowed,
    /// The bounded canary exceeded its deadline.
    TimedOut,
}

impl ProbeCase {
    /// Stable user-facing label for doctor and refusal messages.
    pub const fn as_str(self) -> &'static str {
        match self {
            ProbeCase::ReadOutsideGrant => "read-outside-grant",
            ProbeCase::WriteOutsideGrant => "write-outside-grant",
            ProbeCase::IpConnectWithoutNetwork => "ip-connect-without-network",
            ProbeCase::UnixSocketOutsideGrant => "unix-socket-outside-grant",
            ProbeCase::BadProfileRanCommand => "bad-profile-ran-command",
            ProbeCase::NestedSandboxDidNotFail => "nested-sandbox-did-not-fail",
        }
    }
}

/// Host identity fields that invalidate a previously cached Seatbelt result.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProbeIdentity {
    /// thegn version that produced the cached observation.
    pub thegn_version: String,
    /// macOS version (including its build when available).
    pub macos_version: String,
    /// Device number for the sandbox-exec executable.
    pub sandbox_exec_device: u64,
    /// Inode number for the sandbox-exec executable.
    pub sandbox_exec_inode: u64,
}

/// Cached result of the complete Seatbelt canary suite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeVerdict {
    /// Every required denial was observed; `checked_at` is Unix seconds.
    Ready { checked_at: i64 },
    /// A canary failed, so Seatbelt must be treated as unavailable.
    Absent { failed_case: ProbeCase },
}

/// The complete set of checks required before Seatbelt can be credited.
pub const REQUIRED_CASES: [ProbeCase; 6] = [
    ProbeCase::ReadOutsideGrant,
    ProbeCase::WriteOutsideGrant,
    ProbeCase::IpConnectWithoutNetwork,
    ProbeCase::UnixSocketOutsideGrant,
    ProbeCase::BadProfileRanCommand,
    ProbeCase::NestedSandboxDidNotFail,
];

/// Build a fail-closed verdict from runner observations in required-case order.
/// Missing observations and timeouts are failures; extra observations are
/// ignored so callers can collect diagnostic detail without changing policy.
pub fn verdict(observations: &[(ProbeCase, ProbeOutcome)], checked_at: i64) -> ProbeVerdict {
    for required in REQUIRED_CASES {
        let mut found = false;
        for (case, outcome) in observations.iter().filter(|(case, _)| *case == required) {
            found = true;
            if *outcome != ProbeOutcome::Denied {
                return ProbeVerdict::Absent { failed_case: *case };
            }
        }
        if !found {
            return ProbeVerdict::Absent {
                failed_case: required,
            };
        }
    }
    ProbeVerdict::Ready { checked_at }
}

/// Whether a cached result was produced for the current host identity.
pub fn cache_matches(cached: &ProbeIdentity, current: &ProbeIdentity) -> bool {
    cached == current
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_pass() -> Vec<(ProbeCase, ProbeOutcome)> {
        REQUIRED_CASES
            .into_iter()
            .map(|case| (case, ProbeOutcome::Denied))
            .collect()
    }

    #[test]
    fn probe_any_case_failure_marks_absent() {
        for failed_case in REQUIRED_CASES {
            let observations = REQUIRED_CASES
                .into_iter()
                .map(|case| {
                    (
                        case,
                        if case == failed_case {
                            ProbeOutcome::Allowed
                        } else {
                            ProbeOutcome::Denied
                        },
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                verdict(&observations, 123),
                ProbeVerdict::Absent { failed_case }
            );
        }
    }

    #[test]
    fn probe_cache_invalidates_on_macos_version() {
        let cached = ProbeIdentity {
            thegn_version: "1.2.3".into(),
            macos_version: "15.1".into(),
            sandbox_exec_device: 1,
            sandbox_exec_inode: 2,
        };
        let mut current = cached.clone();
        assert!(cache_matches(&cached, &current));
        current.macos_version = "15.2".into();
        assert!(!cache_matches(&cached, &current));
    }

    #[test]
    fn probe_timeout_is_failure() {
        let mut observations = all_pass();
        observations[0].1 = ProbeOutcome::TimedOut;
        assert_eq!(
            verdict(&observations, 123),
            ProbeVerdict::Absent {
                failed_case: ProbeCase::ReadOutsideGrant,
            }
        );
    }

    #[test]
    fn probe_contradictory_observation_fails_regardless_of_order() {
        for failure in [ProbeOutcome::Allowed, ProbeOutcome::TimedOut] {
            for duplicates in [
                [ProbeOutcome::Denied, failure],
                [failure, ProbeOutcome::Denied],
            ] {
                let mut observations = all_pass();
                observations.extend(
                    duplicates.map(|outcome| (ProbeCase::ReadOutsideGrant, outcome)),
                );
                assert_eq!(
                    verdict(&observations, 456),
                    ProbeVerdict::Absent {
                        failed_case: ProbeCase::ReadOutsideGrant,
                    }
                );
            }
        }
    }

    #[test]
    fn probe_missing_case_fails_and_complete_suite_is_ready() {
        let observations = REQUIRED_CASES[1..]
            .iter()
            .copied()
            .map(|case| (case, ProbeOutcome::Denied))
            .collect::<Vec<_>>();
        assert_eq!(
            verdict(&observations, 789),
            ProbeVerdict::Absent {
                failed_case: ProbeCase::ReadOutsideGrant,
            }
        );
        assert_eq!(
            verdict(&all_pass(), 789),
            ProbeVerdict::Ready { checked_at: 789 }
        );
    }
}
