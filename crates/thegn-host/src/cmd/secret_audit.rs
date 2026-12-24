//! Host-side persistence worker for value-free credential audit events.

pub(crate) fn install_persistence_sink() {
    let (sender, receiver) = std::sync::mpsc::sync_channel(512);
    if !thegn_core::secret_audit::install_persistence_sink(sender) {
        return;
    }
    let result = std::thread::Builder::new()
        .name("credential-audit-writer".into())
        .spawn(move || {
            let db = match thegn_core::db::Db::open() {
                Ok(db) => db,
                Err(error) => {
                    tracing::debug!(%error, "credential audit DB unavailable");
                    return;
                }
            };
            while let Ok(row) = receiver.recv() {
                if let Err(error) = db.record_credential_audit(&row) {
                    tracing::warn!(%error, "could not persist credential audit row");
                }
            }
        });
    if let Err(error) = result {
        tracing::warn!(%error, "could not start credential audit writer");
    }
}
