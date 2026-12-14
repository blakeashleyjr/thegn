//! UI action for requesting a live daemon-session fork.
//!
//! The handler only validates the focused pane and starts the async control
//! request. The daemon writes the normal adopt intent, so placement returns
//! through the existing intent drain and never blocks the render loop.

use std::future::Future;

use crate::hydrate::RefreshKind;
use crate::panes::Panes;
use termwiz::terminal::TerminalWaker;
use thegn_core::config::Config;
use thegn_svc::control::ForkSpec;
use tokio::sync::mpsc::UnboundedSender;

/// Request a sibling fork for the focused pane. Returns the immediate status
/// to show in the compositor.
pub(crate) fn request(
    panes: &Panes,
    focused: u32,
    cfg: &Config,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
) -> String {
    let Some(pane) = panes.table.get(&focused) else {
        return "Fork: focused pane is not a live session".into();
    };
    let Some(provider) = pane.provider_session() else {
        return "Fork: focused pane is not daemon-backed".into();
    };
    if provider.provider != "daemon" {
        return "Fork: focused pane is not a daemon session".into();
    }
    let session = provider.session;
    let daemon = cfg.daemon.clone();
    let wake = waker.clone();
    let refresh_tx = refresh_tx.clone();
    let shown = session.clone();
    let log_source = shown.clone();
    let result = async move {
        let client = crate::daemon::client::connect_daemon(&daemon)
            .await
            .ok_or_else(|| anyhow::anyhow!("pane daemon is not reachable"))?;
        client
            .fork(&ForkSpec {
                session,
                harness: None,
                agent: None,
                cwd: None,
                worktree: None,
                scrollback: false,
                adopt: true,
                tab: false,
            })
            .await
    };
    spawn_fork_request(
        result,
        refresh_tx,
        move || {
            let _ = wake.wake(); // best-effort: wake the compositor after fork completion
        },
        log_source,
    );
    format!("Forking daemon session {shown}…")
}

fn spawn_fork_request<F>(
    result: F,
    refresh_tx: UnboundedSender<RefreshKind>,
    wake: impl Fn() + Send + 'static,
    log_source: String,
) where
    F: Future<Output = anyhow::Result<thegn_svc::control::SessionInfo>> + Send + 'static,
{
    tokio::spawn(async move {
        match result.await {
            Ok(info) => tracing::debug!(
                target: "thegn::daemon",
                source = %log_source,
                child = %info.id,
                "UI session fork requested"
            ),
            Err(error) => report_failure(&refresh_tx, &log_source, &error),
        }
        wake();
    });
}

fn report_failure(refresh_tx: &UnboundedSender<RefreshKind>, source: &str, error: &anyhow::Error) {
    tracing::warn!(
        target: "thegn::daemon",
        source = %source,
        "UI session fork failed: {error}"
    );
    if let Err(send_error) = refresh_tx.send(RefreshKind::Toast {
        message: format!("Session fork failed: {error}"),
        priority: thegn_core::notification::Priority::Alert,
    }) {
        tracing::debug!(
            target: "thegn::daemon",
            error = %send_error,
            "UI session fork failure toast receiver is gone"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::spawn_fork_request;

    #[tokio::test]
    async fn failed_fork_worker_sends_an_alert_toast() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        spawn_fork_request(
            async {
                Err::<thegn_svc::control::SessionInfo, _>(anyhow::anyhow!(
                    "daemon refused fork"
                ))
            },
            tx,
            || {},
            "session-1".into(),
        );

        assert!(matches!(
            rx.recv().await,
            Some(crate::hydrate::RefreshKind::Toast {
                message,
                priority: thegn_core::notification::Priority::Alert,
            }) if message.contains("daemon refused fork")
        ));
    }

    #[test]
    fn action_is_named_for_help_and_palette() {
        assert_eq!(
            crate::keymap::Action::from_key("fork-session")
                .expect("registered action")
                .key(),
            "fork-session"
        );
    }
}
