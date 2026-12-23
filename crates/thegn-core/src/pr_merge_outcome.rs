//! Pure classification of a forge merge request and its observed PR state.

use crate::forge::{ForgeError, model::PrStatus};

/// What the forge did with a requested merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// A follow-up read observed the PR as merged.
    Confirmed,
    /// The forge accepted auto-merge and will act when its rules allow.
    AutoMergeArmed,
    /// The forge reports that the pull request is in its server merge queue.
    Queued,
    /// A direct merge request was accepted, but the PR remains open.
    Requested,
    /// The reviewed head changed before the provider accepted the merge.
    StaleHead { observed: String },
    /// A follow-up read observed the PR closed without merging (closed
    /// concurrently, or by the forge), so nothing was or will be merged.
    Closed,
    /// The provider definitively refused the operation.
    Rejected(String),
    /// The request may have been accepted, but its result could not be confirmed.
    Unknown(String),
}

/// Classify the operation result together with a read of the same PR identity.
pub fn classify_merge(
    direct: bool,
    result: &Result<(), ForgeError>,
    after: Option<&PrStatus>,
    expected_head: Option<&str>,
) -> MergeOutcome {
    if let Some(status) = after
        && status.state.eq_ignore_ascii_case("MERGED")
    {
        if status.head_ref_oid.is_empty() {
            return MergeOutcome::Unknown("forge reports merged but omitted the PR head".into());
        }
        return match expected_head {
            Some(head) if !head.is_empty() && status.head_ref_oid.eq_ignore_ascii_case(head) => {
                MergeOutcome::Confirmed
            }
            Some(head) if !head.is_empty() => MergeOutcome::Unknown(format!(
                "forge reports merged at unexpected head {}",
                status.head_ref_oid
            )),
            _ => MergeOutcome::Unknown("merged PR has no expected head evidence".into()),
        };
    }

    if let Some(status) = after
        && !status.state.is_empty()
        && !status.state.eq_ignore_ascii_case("OPEN")
    {
        return if status.state.eq_ignore_ascii_case("CLOSED") {
            MergeOutcome::Closed
        } else {
            MergeOutcome::Unknown("forge reports an unexpected PR state".into())
        };
    }

    // An omitted head is missing evidence, not proof that the head moved: the
    // merge request itself was fenced to `expected_head`, so fall through and
    // classify it from the operation result.
    if let Some(status) = after
        && !status.head_ref_oid.is_empty()
        && expected_head.is_some_and(|head| !status.head_ref_oid.eq_ignore_ascii_case(head))
    {
        return MergeOutcome::StaleHead {
            observed: status.head_ref_oid.clone(),
        };
    }

    // Server queue acceptance needs evidence of the reviewed head; a queued
    // observation without it may describe a different head and falls through
    // to the operation result.
    if let Some(status) = after
        && status.merge_state_status.eq_ignore_ascii_case("QUEUED")
        && expected_head
            .is_some_and(|head| !head.is_empty() && status.head_ref_oid.eq_ignore_ascii_case(head))
    {
        return MergeOutcome::Queued;
    }

    if let Err(error) = result {
        return match error {
            ForgeError::Offline | ForgeError::RateLimited => {
                MergeOutcome::Unknown(error.describe())
            }
            ForgeError::Other(_) if after.is_none() => MergeOutcome::Unknown(error.describe()),
            _ => MergeOutcome::Rejected(error.describe()),
        };
    }

    if direct {
        MergeOutcome::Requested
    } else {
        MergeOutcome::AutoMergeArmed
    }
}

#[cfg(test)]
mod tests {
    use super::{MergeOutcome, classify_merge};
    use crate::forge::{ForgeError, model::PrStatus};

    fn status(state: &str, head: &str) -> PrStatus {
        PrStatus {
            state: state.into(),
            head_ref_oid: head.into(),
            ..PrStatus::default()
        }
    }

    #[test]
    fn a_closed_follow_up_read_is_closed_not_requested_or_armed() {
        for direct in [true, false] {
            for result in [
                Ok(()),
                Err(ForgeError::Other("pull request is closed".into())),
            ] {
                assert_eq!(
                    classify_merge(
                        direct,
                        &result,
                        Some(&status("CLOSED", "reviewed")),
                        Some("reviewed")
                    ),
                    MergeOutcome::Closed
                );
            }
            // A closed PR whose head also moved is still closed, not stale.
            assert_eq!(
                classify_merge(
                    direct,
                    &Ok(()),
                    Some(&status("closed", "other")),
                    Some("reviewed")
                ),
                MergeOutcome::Closed
            );
            assert_eq!(
                classify_merge(
                    direct,
                    &Ok(()),
                    Some(&status("LOCKED", "reviewed")),
                    Some("reviewed")
                ),
                MergeOutcome::Unknown("forge reports an unexpected PR state".into())
            );
        }
        // A forge that reports no state keeps the old open-PR classification.
        assert_eq!(
            classify_merge(
                true,
                &Ok(()),
                Some(&status("", "reviewed")),
                Some("reviewed")
            ),
            MergeOutcome::Requested
        );
    }

    #[test]
    fn an_omitted_follow_up_head_is_not_reported_as_a_stale_head() {
        // The gh CLI path deserializes a missing `headRefOid` as "" through
        // `PrStatus`'s serde default (`forge/model.rs`, `github.rs`). An accepted,
        // head-fenced merge must not be reported as "head moved; nothing merged".
        assert_eq!(
            classify_merge(true, &Ok(()), Some(&status("OPEN", "")), Some("reviewed")),
            MergeOutcome::Requested
        );
        assert_eq!(
            classify_merge(false, &Ok(()), Some(&status("OPEN", "")), Some("reviewed")),
            MergeOutcome::AutoMergeArmed
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Other("rule blocked".into())),
                Some(&status("OPEN", "")),
                Some("reviewed")
            ),
            MergeOutcome::Rejected("rule blocked".into())
        );
        assert_eq!(
            classify_merge(true, &Ok(()), Some(&status("MERGED", "")), Some("reviewed")),
            MergeOutcome::Unknown("forge reports merged but omitted the PR head".into())
        );
        assert_eq!(
            classify_merge(true, &Ok(()), Some(&status("MERGED", "")), Some("")),
            MergeOutcome::Unknown("forge reports merged but omitted the PR head".into())
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Offline),
                Some(&status("MERGED", "")),
                Some("")
            ),
            MergeOutcome::Unknown("forge reports merged but omitted the PR head".into())
        );
    }

    #[test]
    fn a_queued_follow_up_without_the_reviewed_head_is_classified_from_the_result() {
        let queued = PrStatus {
            merge_state_status: "QUEUED".into(),
            ..status("OPEN", "")
        };
        assert_eq!(
            classify_merge(true, &Ok(()), Some(&queued), Some("reviewed")),
            MergeOutcome::Requested
        );
        assert_eq!(
            classify_merge(false, &Ok(()), Some(&queued), Some("reviewed")),
            MergeOutcome::AutoMergeArmed
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Unsupported("merge_pr expected head")),
                Some(&queued),
                Some("reviewed")
            ),
            MergeOutcome::Rejected("this forge does not support merge_pr expected head".into())
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Other("rule blocked".into())),
                Some(&queued),
                Some("reviewed")
            ),
            MergeOutcome::Rejected("rule blocked".into())
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Offline),
                Some(&queued),
                Some("reviewed")
            ),
            MergeOutcome::Unknown("forge unreachable".into())
        );
        let queued_reviewed = PrStatus {
            merge_state_status: "QUEUED".into(),
            ..status("OPEN", "reviewed")
        };
        assert_eq!(
            classify_merge(true, &Ok(()), Some(&queued_reviewed), Some("reviewed")),
            MergeOutcome::Queued
        );
    }

    #[test]
    fn classifies_confirmed_armed_requested_stale_rejected_and_unknown() {
        assert_eq!(
            classify_merge(
                true,
                &Ok(()),
                Some(&status("MERGED", "reviewed")),
                Some("reviewed")
            ),
            MergeOutcome::Confirmed
        );
        assert_eq!(
            classify_merge(
                false,
                &Ok(()),
                Some(&status("OPEN", "reviewed")),
                Some("reviewed")
            ),
            MergeOutcome::AutoMergeArmed
        );
        assert_eq!(
            classify_merge(
                true,
                &Ok(()),
                Some(&status("OPEN", "reviewed")),
                Some("reviewed")
            ),
            MergeOutcome::Requested
        );
        let queued = PrStatus {
            merge_state_status: "QUEUED".into(),
            ..status("OPEN", "reviewed")
        };
        assert_eq!(
            classify_merge(true, &Ok(()), Some(&queued), Some("reviewed")),
            MergeOutcome::Queued
        );
        assert_eq!(
            classify_merge(
                true,
                &Ok(()),
                Some(&status("MERGED", "different")),
                Some("reviewed")
            ),
            MergeOutcome::Unknown("forge reports merged at unexpected head different".into())
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Other("head mismatch".into())),
                Some(&status("OPEN", "new-head")),
                Some("reviewed")
            ),
            MergeOutcome::StaleHead {
                observed: "new-head".into()
            }
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Unsupported("merge_pr expected head")),
                Some(&status("OPEN", "reviewed")),
                Some("reviewed")
            ),
            MergeOutcome::Rejected("this forge does not support merge_pr expected head".into())
        );
        assert_eq!(
            classify_merge(true, &Err(ForgeError::Offline), None, Some("reviewed")),
            MergeOutcome::Unknown("forge unreachable".into())
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Other("unclear".into())),
                None,
                Some("reviewed")
            ),
            MergeOutcome::Unknown("unclear".into())
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Other("rule blocked".into())),
                Some(&status("OPEN", "reviewed")),
                Some("reviewed")
            ),
            MergeOutcome::Rejected("rule blocked".into())
        );
        assert_eq!(
            classify_merge(
                true,
                &Err(ForgeError::Other("no fence".into())),
                Some(&status("OPEN", "changed")),
                None
            ),
            MergeOutcome::Rejected("no fence".into())
        );
    }
}
