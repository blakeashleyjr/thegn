//! What a frontend does when the service it reached is older than it is.
//!
//! Sessions outlive upgrades, so after one the running daemon is usually *older*
//! than the terminal UI that meets it. A UI that needs the view stream and
//! finds a daemon without it must not quietly draw no chrome: it says so and
//! offers to restart the daemon (sessions migrate). A feature the UI could do
//! without is a smaller problem: it degrades that one thing.
//!
//! Pure: the required and offered feature names in, a verdict out. The handle
//! supplies the offered side ([`ControlHandle::features`](super::ControlHandle::features),
//! read from the service's greeting) and the caller supplies what it needs.

use thegn_proto::view::FEATURE_VIEWS_V1;

/// Features without which a frontend has no useful chrome at all, so a service
/// that lacks one needs replacing rather than working around. The view stream
/// is what every migrated zone draws from.
pub(crate) const RESTART_FEATURES: &[&str] = &[FEATURE_VIEWS_V1];

/// The verdict on a service's features against what a frontend requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Skew {
    /// The service offers everything required.
    Ok,
    /// Some required features are missing, none of them essential: carry on
    /// and disable what depends on them.
    Degraded { missing: Vec<String> },
    /// An essential feature is missing: show a "restart the daemon" prompt
    /// instead of silently drawing nothing. `missing` lists every missing
    /// feature, essential or not.
    RestartDaemon { missing: Vec<String> },
}

impl Skew {
    /// Whether the frontend can carry on without any change.
    pub(crate) fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }

    /// The missing features, if any, in the order they were required.
    pub(crate) fn missing(&self) -> &[String] {
        match self {
            Self::Ok => &[],
            Self::Degraded { missing } | Self::RestartDaemon { missing } => missing,
        }
    }
}

/// Judge `offered` (the service's advertised features; empty for a daemon that
/// predates feature lists) against `required`. A missing feature in
/// [`RESTART_FEATURES`] makes the verdict [`Skew::RestartDaemon`]; any other
/// missing feature is [`Skew::Degraded`]. A feature nobody requires is never
/// reported, so asking for less never produces a prompt.
pub(crate) fn skew_policy(required: &[&str], offered: &[String]) -> Skew {
    let mut missing: Vec<String> = Vec::new();
    for &feature in required {
        let present = offered.iter().any(|have| have == feature);
        if !present && !missing.iter().any(|seen| seen == feature) {
            missing.push(feature.to_owned());
        }
    }
    if missing.is_empty() {
        Skew::Ok
    } else if missing
        .iter()
        .any(|feature| RESTART_FEATURES.contains(&feature.as_str()))
    {
        Skew::RestartDaemon { missing }
    } else {
        Skew::Degraded { missing }
    }
}

/// The thegn version a remote server must run to offer `feature`.
///
/// First release carrying the native-client service features required here.
/// The current tagged build predates the native-client integration, so using
/// the package version would recommend a server that still lacks these views.
pub(crate) const VIEW_FEATURE_SERVER_VERSION: &str = "0.1.0-alpha.184";

pub(crate) fn feature_server_version(_feature: &str) -> &'static str {
    VIEW_FEATURE_SERVER_VERSION
}

/// The refusal a frontend shows when a **remote** service lacks any of
/// `missing` (the required features it did not advertise). A remote server
/// cannot be fixed by restarting a local daemon, so the message names the
/// server version to upgrade to instead. `None` when nothing is missing.
pub(crate) fn remote_feature_refusal(missing: &[String]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    Some(format!(
        "remote lacks {}; needs thegn >= {}",
        missing.join(", "),
        missing
            .iter()
            .map(|feature| feature_server_version(feature))
            .max()
            .unwrap_or(VIEW_FEATURE_SERVER_VERSION)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn everything_required_present_is_ok() {
        let verdict = skew_policy(
            &[FEATURE_VIEWS_V1, "attach-paste"],
            &offered(&["attach-paste", FEATURE_VIEWS_V1, "extra"]),
        );
        assert_eq!(verdict, Skew::Ok);
        assert!(verdict.is_ok());
        assert!(verdict.missing().is_empty());
    }

    #[test]
    fn nothing_required_is_always_ok() {
        assert_eq!(skew_policy(&[], &[]), Skew::Ok);
        assert_eq!(skew_policy(&[], &offered(&["anything"])), Skew::Ok);
    }

    #[test]
    fn a_daemon_that_predates_the_view_stream_needs_a_restart_not_silence() {
        // A daemon from before feature lists offers none at all.
        assert_eq!(
            skew_policy(&[FEATURE_VIEWS_V1], &[]),
            Skew::RestartDaemon {
                missing: vec![FEATURE_VIEWS_V1.to_owned()]
            }
        );
        // ...and so does one with features, just not that one.
        assert!(matches!(
            skew_policy(&[FEATURE_VIEWS_V1], &offered(&["observer-readonly"])),
            Skew::RestartDaemon { .. }
        ));
    }

    #[test]
    fn a_missing_nonessential_feature_degrades() {
        assert_eq!(
            skew_policy(
                &[FEATURE_VIEWS_V1, "attach-paste"],
                &offered(&[FEATURE_VIEWS_V1])
            ),
            Skew::Degraded {
                missing: vec!["attach-paste".to_owned()]
            }
        );
    }

    #[test]
    fn a_restart_lists_every_missing_feature_in_the_order_required() {
        let verdict = skew_policy(&["attach-paste", FEATURE_VIEWS_V1, "x"], &offered(&["x"]));
        assert_eq!(
            verdict,
            Skew::RestartDaemon {
                missing: vec!["attach-paste".to_owned(), FEATURE_VIEWS_V1.to_owned()]
            }
        );
        assert_eq!(verdict.missing().len(), 2);
    }

    #[test]
    fn a_feature_nobody_requires_is_never_reported_and_a_repeat_counts_once() {
        assert_eq!(
            skew_policy(&["a"], &offered(&[FEATURE_VIEWS_V1])),
            Skew::Degraded {
                missing: vec!["a".to_owned()]
            }
        );
        assert_eq!(
            skew_policy(&["a", "a"], &[]),
            Skew::Degraded {
                missing: vec!["a".to_owned()]
            }
        );
    }

    #[test]
    fn a_remote_refusal_fits_an_80_column_statusbar_and_names_features_and_minimum() {
        assert_eq!(remote_feature_refusal(&[]), None);
        let message = remote_feature_refusal(&[
            FEATURE_VIEWS_V1.to_owned(),
            thegn_proto::view::FEATURE_SIDEBAR_V1.to_owned(),
        ])
        .expect("missing features are refused");
        assert!(message.contains("views.v1"), "{message}");
        assert!(message.contains("sidebar.v1"), "{message}");
        assert!(
            message.contains(VIEW_FEATURE_SERVER_VERSION),
            "{message}"
        );
        let visible = crate::seg::take_cols(&message, 78);
        assert_eq!(visible, message, "statusbar clipped the refusal at 80 columns");
        assert!(visible.contains("views.v1"), "{visible}");
        assert!(visible.contains("sidebar.v1"), "{visible}");
    }
}
