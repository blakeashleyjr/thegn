//! Full Sprites lifecycle through the provider boundary and the shared fake API.

#[path = "sprites_mock.rs"]
mod sprites_mock;

use std::time::Duration;

use sprites_mock::{Mock, Recorded, rt, scoped, start_mock};
use thegn_svc::provider::{ExecFrame, ExecSpec, ProviderFiles, RemoteProvider};

fn ledger_state(ledger: &tempfile::TempDir, name: &str) -> Option<String> {
    thegn_svc::vps::registry::read_checked_at(ledger.path(), name)
        .unwrap()
        .map(|record| record.state)
}

fn requests(mock: &Mock) -> Vec<Recorded> {
    mock.recorded.lock().unwrap().clone()
}

async fn session_id(session: &mut thegn_svc::provider::ExecSession) -> String {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(id) = session.session_id.borrow().clone() {
                return id;
            }
            if session.session_id.changed().await.is_err() {
                if let Some(id) = session.session_id.borrow().clone() {
                    return id;
                }
                panic!("exec ended before announcing its session id");
            }
        }
    })
    .await
    .expect("the fake announces the exec session")
}

fn spec(argv: &[&str]) -> ExecSpec {
    ExecSpec {
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        tty: false,
        cols: 0,
        rows: 0,
        env: Vec::new(),
        cwd: None,
    }
}

fn route(record: &Recorded) -> String {
    let path = record.path.split('?').next().unwrap_or(&record.path);
    format!("{} {path}", record.method)
}

#[test]
fn sprites_lifecycle_happy_path() {
    let mock = start_mock();
    let (provider, ledger) = scoped(&mock.base_url, "tgtest1");
    let runtime = rt();

    runtime.block_on(provider.create()).unwrap();
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));

    // `wt new --env` seeds the workspace, then syncs files through the provider.
    runtime
        .block_on(provider.write("tgtest1", "/workspace/seed.txt", b"seed"))
        .unwrap();
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    assert_eq!(
        runtime
            .block_on(provider.read("tgtest1", "/workspace/seed.txt"))
            .unwrap(),
        b"seed"
    );
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));

    let (code, _) = runtime
        .block_on(provider.run_exec("tgtest1", &["true".into()], None, &[]))
        .unwrap();
    assert_eq!(code, 0);
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));

    let mut session = runtime
        .block_on(provider.open_exec("tgtest1", &spec(&["true"])))
        .unwrap();
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    let id = runtime.block_on(session_id(&mut session));
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    let mut reattached = runtime
        .block_on(provider.attach_exec("tgtest1", &id, 80, 24))
        .unwrap();
    let mut frames = Vec::new();
    while let Some(frame) = runtime.block_on(reattached.frames.recv()) {
        frames.push(frame);
    }
    assert!(frames.contains(&ExecFrame::Stdout(b"reattached\n".to_vec())));
    assert!(frames.contains(&ExecFrame::Exit(0)));
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));

    // `env pull` reads the synced file back before `wt rm` tears the sprite down.
    assert_eq!(
        runtime
            .block_on(provider.read("tgtest1", "/workspace/seed.txt"))
            .unwrap(),
        b"seed"
    );
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    runtime.block_on(provider.destroy("tgtest1")).unwrap();
    assert_eq!(ledger_state(&ledger, "tgtest1"), None);
    assert!(runtime.block_on(provider.list()).unwrap().is_empty());
    assert!(mock.inventory.lock().unwrap().is_empty());

    let calls: Vec<_> = requests(&mock).iter().map(route).collect();
    assert_eq!(
        calls,
        vec![
            "POST /v1/sprites".to_owned(),
            "PUT /v1/sprites/tgtest1/fs/write".to_owned(),
            "GET /v1/sprites/tgtest1/fs/read".to_owned(),
            "GET /v1/sprites/tgtest1/exec".to_owned(),
            "GET /v1/sprites/tgtest1/exec".to_owned(),
            "GET /v1/sprites/tgtest1/exec/1847".to_owned(),
            "GET /v1/sprites/tgtest1/fs/read".to_owned(),
            "DELETE /v1/sprites/tgtest1".to_owned(),
            "GET /v1/sprites/tgtest1".to_owned(),
            "GET /v1/sprites".to_owned(),
        ]
    );
}

#[test]
fn sprites_lifecycle_second_reattach_reuses_sprite() {
    let mock = start_mock();
    let (provider, ledger) = scoped(&mock.base_url, "tgtest1");
    let runtime = rt();

    runtime.block_on(provider.create()).unwrap();
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    let mut session = runtime
        .block_on(provider.open_exec("tgtest1", &spec(&["true"])))
        .unwrap();
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    let id = runtime.block_on(session_id(&mut session));
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    for _ in 0..2 {
        let mut attached = runtime
            .block_on(provider.attach_exec("tgtest1", &id, 80, 24))
            .unwrap();
        while runtime.block_on(attached.frames.recv()).is_some() {}
        assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    }

    let recorded = requests(&mock);
    assert_eq!(
        recorded
            .iter()
            .filter(|request| request.method == "POST" && request.path == "/v1/sprites")
            .count(),
        1,
        "reattaching twice reuses the existing sprite"
    );
    assert_eq!(
        mock.inventory.lock().unwrap().as_slice(),
        &["tgtest1".to_owned()]
    );
}

#[test]
fn sprites_lifecycle_wt_rm_deletes_sprite_and_ledger_row() {
    let mock = start_mock();
    let (provider, ledger) = scoped(&mock.base_url, "tgtest1");
    let runtime = rt();

    runtime.block_on(provider.create()).unwrap();
    assert_eq!(ledger_state(&ledger, "tgtest1").as_deref(), Some("ready"));
    runtime.block_on(provider.destroy("tgtest1")).unwrap();

    assert_eq!(ledger_state(&ledger, "tgtest1"), None);
    assert!(mock.inventory.lock().unwrap().is_empty());
    assert!(requests(&mock).iter().any(|request| {
        request.method == "DELETE" && request.path == "/v1/sprites/tgtest1"
    }));
}
