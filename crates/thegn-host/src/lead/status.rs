//! The Lead indicator's facts, gathered on the hydration thread (batch 180): DB reads and two process-global cells, never on the event loop.

use std::sync::{Mutex, OnceLock};

use thegn_core::lead_bar::LeadLocal;

fn failure_cell() -> &'static Mutex<Option<String>> {
    static CELL: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

/// Record the outcome of a Lead tab launch: Err sets the refusal text, Ok clears it.
pub(crate) fn note_launch<T>(result: &anyhow::Result<T>) {
    let mut failure = failure_cell().lock().unwrap_or_else(|p| p.into_inner());
    *failure = result.as_ref().err().map(|e| format!("{e:#}"));
}

pub(crate) fn launch_failure() -> Option<String> {
    failure_cell()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// None without `[lead]` (unless the stable clamp removed it: then `disabled`)
/// or under the e2e freeze.
pub(crate) fn gather_local(
    cfg: &thegn_core::config::Config,
    session: &crate::session::Session,
) -> Option<LeadLocal> {
    if crate::e2e_freeze::active() {
        return None;
    }
    local_facts(cfg, session, || crate::lead::clamped_off(cfg))
}

/// `gather_local` past the freeze check; `clamped_off` is consulted only
/// without `[lead]`.
fn local_facts(
    cfg: &thegn_core::config::Config,
    session: &crate::session::Session,
    clamped_off: impl FnOnce() -> bool,
) -> Option<LeadLocal> {
    if !crate::lead::enabled(cfg) {
        return clamped_off().then(|| LeadLocal {
            disabled: true,
            started: false,
            tabs: 0,
            launch_error: None,
            output_age_secs: None,
            quiet_grace_secs: cfg.activity.quiet_grace(),
        });
    }

    let (started, tabs) = session
        .worktrees
        .iter()
        .find(|g| {
            crate::lead::group::is_lead_group(&g.name)
                && g.kind == crate::session::GroupKind::Terminal
        })
        .map_or((false, 0), |g| (true, g.tabs.len()));
    let now_ms = thegn_core::util::now_ms();
    Some(LeadLocal {
        disabled: false,
        started,
        tabs,
        launch_error: launch_failure(),
        output_age_secs: crate::agent_output::snapshot_lead_output()
            .map(|stamp| now_ms as f64 / 1000.0 - stamp),
        quiet_grace_secs: cfg.activity.quiet_grace(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    fn configured() -> thegn_core::config::Config {
        thegn_core::config::Config {
            lead: Some(thegn_core::config_lead::LeadConfig::default()),
            ..Default::default()
        }
    }

    #[test]
    fn facts_are_disabled_only_when_the_clamp_removed_the_lead() {
        let _guard = test_guard();
        let session = crate::session::Session::default();
        let none = thegn_core::config::Config::default();

        let clamped = local_facts(&none, &session, || true).expect("disabled facts");
        assert!(clamped.disabled && !clamped.started);
        assert_eq!((clamped.tabs, clamped.launch_error), (0, None));
        assert!(local_facts(&none, &session, || false).is_none());

        let on = local_facts(&configured(), &session, || true).expect("Lead facts");
        assert!(!on.disabled);
    }

    #[test]
    fn launch_failure_is_serialized_and_cleared() {
        let _guard = test_guard();

        note_launch(&Err::<(), _>(anyhow::anyhow!("no bwrap")));
        assert_eq!(launch_failure().as_deref(), Some("no bwrap"));
        note_launch(&Ok::<(), anyhow::Error>(()));
        assert_eq!(launch_failure(), None);
    }
}
