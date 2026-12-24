//! Writes the Lead control-call log (`lead_events`, read by `thegn lead log`
//! and the Lead footer). Requests hand each call to a bounded queue and never
//! wait for SQLite; one task drains it and sleeps while the queue is empty.

use std::sync::{Arc, Mutex, PoisonError};

use thegn_core::db::Db;
use thegn_core::store::{LeadEventStore, NewLeadEvent};
use tokio::sync::mpsc;

/// Calls waiting to be written. A full queue drops (and logs) the call.
const QUEUE: usize = 1024;

/// Install the process's log sink and start its writer. Must run inside the
/// daemon's tokio runtime. A second call in one process does nothing.
pub(crate) fn start(db: Arc<Mutex<Db>>) {
    let (tx, rx) = mpsc::channel::<NewLeadEvent>(QUEUE);
    let installed = thegn_svc::control::lead_audit::install(Arc::new(move |event| {
        if let Err(error) = tx.try_send(event) {
            tracing::warn!(target: "thegn::daemon", %error, "Lead call log: call not recorded");
        }
    }));
    if installed {
        tokio::spawn(write(db, rx));
    }
}

async fn write(db: Arc<Mutex<Db>>, mut rx: mpsc::Receiver<NewLeadEvent>) {
    while let Some(event) = rx.recv().await {
        let db = Arc::clone(&db);
        let written = tokio::task::spawn_blocking(move || {
            let db = db.lock().unwrap_or_else(PoisonError::into_inner);
            db.insert_lead_event(&event)
        })
        .await;
        match written {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(target: "thegn::daemon", error = %format!("{error:#}"), "Lead call log: write failed");
            }
            Err(error) => {
                tracing::warn!(target: "thegn::daemon", %error, "Lead call log: write task failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_calls_are_written_in_order() {
        let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        let (tx, rx) = mpsc::channel(QUEUE);
        for resource in ["/w/a", "/w/b"] {
            tx.try_send(NewLeadEvent {
                at_ms: 1,
                pairing_id: "p1".into(),
                label: "lead:g/0".into(),
                capability: "workers.spawn".into(),
                resource: resource.into(),
                outcome: "ok".into(),
                refusal: None,
                args: None,
            })
            .unwrap();
        }
        drop(tx);
        write(Arc::clone(&db), rx).await;
        let rows = db.lock().unwrap().lead_events(0, 10).unwrap();
        let resources: Vec<_> = rows.iter().map(|row| row.resource.as_str()).collect();
        assert_eq!(resources, ["/w/b", "/w/a"]);
    }
}
