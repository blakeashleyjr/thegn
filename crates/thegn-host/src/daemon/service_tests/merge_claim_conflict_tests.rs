use super::*;
use thegn_svc::control::ControlErrorCode;

#[test]
fn claimed_refusal_is_a_conflict() {
    let claim = merge_queue_control_error(anyhow::Error::new(thegn_core::store::MergeClaimActive));
    assert!(matches!(&claim, ControlError::Conflict(_)));
    assert_eq!(claim.code(), ControlErrorCode::Conflict);

    let kept = merge_queue_control_error(anyhow::Error::new(crate::merge_ops::ClearKeptClaimed {
        removed: 1,
        kept: vec!["/r/a".into()],
    }));
    assert!(matches!(&kept, ControlError::Conflict(_)));

    let partial = anyhow::Error::new(crate::merge_ops::ClearPartialFailure {
        removed: 2,
        kept: vec!["/repo/claimed".into()],
        cause: anyhow::Error::new(std::io::Error::other("database failure /private/db")),
    });
    assert!(
        partial
            .downcast_ref::<crate::merge_ops::ClearPartialFailure>()
            .is_some()
    );
    let classified = merge_queue_control_error(partial);
    match classified {
        ControlError::Conflict(message) => {
            assert!(message.contains("removed 2 row(s)"));
            assert!(message.contains("kept 1 claimed row(s)"));
            assert!(!message.contains("database failure"));
            assert!(!message.contains("/private"));
        }
        other => panic!("expected conflict, got {other:?}"),
    }

    let internal = merge_queue_control_error(anyhow::anyhow!("x"));
    assert!(matches!(&internal, ControlError::Internal(_)));
}
