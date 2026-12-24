//! Read-only shares overlay decisions.

use thegn_proto::view::SharesView;

pub const FEATURE: &str = thegn_proto::features::FEATURE_SHARES_V1;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SharesState {
    pub selected: usize,
    pub scroll: u32,
}

/// Expiry caption, computed from the client's wall clock.
pub fn expiry(expires_at_ms: Option<i64>, now_ms: u64) -> Option<String> {
    let Ok(expiry) = u64::try_from(expires_at_ms?) else {
        return Some("expired".into());
    };
    let left = expiry.saturating_sub(now_ms) / 1_000;
    Some(if expiry <= now_ms {
        "expired".into()
    } else {
        format!("expires in {}m", left.saturating_add(59) / 60)
    })
}

/// A concise explicit empty state for a valid but empty snapshot.
pub fn empty(view: &SharesView) -> bool {
    view.items.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_is_optional_and_uses_client_time() {
        assert_eq!(expiry(None, 0), None);
        assert_eq!(expiry(Some(120_000), 0).as_deref(), Some("expires in 2m"));
        assert_eq!(expiry(Some(120_000), 120_000).as_deref(), Some("expired"));
    }

    #[test]
    fn empty_is_distinct_from_missing_snapshot() {
        assert!(empty(&SharesView::default()));
    }
}
