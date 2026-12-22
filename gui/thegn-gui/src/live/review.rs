//! Adapter for the proposed `review.v1` snapshot. It refuses to parse or
//! fabricate a snapshot unless the daemon advertises that exact feature.

use crate::net::review::{FEATURE, ReviewSnapshot};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewRead {
    Available(ReviewSnapshot),
    Unavailable(&'static str),
    Invalid,
}

pub fn from_hello_and_json(features: &[String], body: &serde_json::Value) -> ReviewRead {
    if !features.iter().any(|f| f == FEATURE) {
        return ReviewRead::Unavailable("not available on this daemon");
    }
    match serde_json::from_value(body.clone()) {
        Ok(snapshot) => ReviewRead::Available(snapshot),
        Err(_) => ReviewRead::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unadvertised_daemon_never_yields_fake_review_rows() {
        let body = serde_json::json!({"issues":[{"id":"fake"}]});
        assert_eq!(
            from_hello_and_json(&[], &body),
            ReviewRead::Unavailable("not available on this daemon")
        );
    }

    #[test]
    fn advertised_snapshot_is_deserialized() {
        let body = serde_json::json!({"checks":[{"id":"lint","workflow":"CI","name":"lint","state":"success"}]});
        let out = from_hello_and_json(&[FEATURE.into()], &body);
        assert!(matches!(out, ReviewRead::Available(s) if s.checks.len() == 1));
    }
}
