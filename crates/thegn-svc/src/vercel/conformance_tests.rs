//! The provider conformance suite run against the Vercel `FakeApi` (b160
//! lane 8; first slice of WS08-P1-08, see `crate::provider_conformance`).

use std::sync::Arc;

use super::provider_tests::{FakeApi, NAME, provider, tagged, view};
use super::*;
use crate::provider::Provider;
use crate::provider_conformance::{Fixture, suite};

#[tokio::test]
async fn vercel_passes_the_conformance_suite() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        stateful: true,
        ..FakeApi::default()
    });
    *fake.create.lock().unwrap() = Some(Ok(tagged(NAME, &controller)));
    *fake.ledger_probe.lock().unwrap() = Some(ledger.path().join(format!("{NAME}.json")));
    // A sandbox this controller did not create: no thegn tag at all.
    fake.by_name.lock().unwrap().insert(
        "tg-vercel-foreign".into(),
        view("tg-vercel-foreign", SessionStatus::Running, Some("sess_f")),
    );

    let mut vp = provider(&fake, ledger.path(), 1);
    vp.destroy_budget = std::time::Duration::from_millis(200);
    vp.poll = std::time::Duration::from_millis(20);
    let p = Provider::Vercel(vp);
    let (seen, counts, resumes) = (fake.clone(), fake.clone(), fake.clone());
    let refuse = fake.clone();
    let runs = fake.clone();
    let pages = fake.clone();
    let policies = fake.clone();
    let hold_fake = fake.clone();
    let ledger_path = ledger.path().to_path_buf();
    let fx = Fixture {
        created: NAME.into(),
        missing: "tg-vercel-missing".into(),
        foreign: Some("tg-vercel-foreign".into()),
        supports_run: true,
        run_expect: (0, "ok"),
        ledger_at_create: Some(Box::new(move || *seen.ledger_seen.lock().unwrap())),
        deletes_for: Some(Box::new(move || {
            let fake = counts.clone();
            Box::new(move |name: &str| {
                let want = format!("delete {name}");
                fake.calls().iter().filter(|c| **c == want).count()
            })
        })),
        resumes: Some(Box::new(move || resumes.count("resume"))),
        // The first suite case records the created sandbox in the ledger, so
        // max_instances = 1 makes the later cap+1 create refuse before HTTP.
        // The untagged foreign sandbox is filtered out of the ledger count.
        cap: Some(1),
        supports_stop: true,
        hold_after_delete: Some(Box::new(move |name, hold| {
            let mut gets = hold_fake.gets.lock().unwrap();
            if hold {
                gets.push_back(Some(view(name, SessionStatus::Running, Some("sess_h"))));
            } else {
                gets.clear();
            }
        })),
        recorded: Some(Box::new(move |name| {
            ledger_path.join(format!("{name}.json")).exists()
        })),
        // Vercel judges a missing exitCode in client.rs, below FakeApi (client test: `without an exit status`).
        drop_exit: None,
        refuse_runs_stopped: Some(Box::new(move |n| {
            *refuse.run_stopped.lock().unwrap() = n;
        })),
        runs: Some(Box::new(move || runs.count("run"))),
        unfinished_listing: Some(Box::new(move |on| {
            let mut pages = pages.pages.lock().unwrap();
            pages.clear();
            if on {
                pages.push_back((Vec::new(), Some("tgconf-loop".to_string())));
                pages.push_back((Vec::new(), Some("tgconf-loop".to_string())));
            }
        })),
        egress_allows_all: Some(Box::new(move |name| {
            let policies = policies.policies.lock().unwrap();
            let body = policies.get(name)?;
            let mode = body.get("mode").and_then(serde_json::Value::as_str);
            let wildcard = body
                .get("allowedDomains")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|domains| domains.iter().any(|domain| domain.as_str() == Some("*")));
            Some(mode == Some("allow-all") || wildcard)
        })),
        create_refusal: None,
        create_refusal_fired: None,
        partial_create: None,
        partial_create_fired: None,
        partial_create_materialized: None,
        missing_delete: None,
        paginated_list: None,
        expired_auth: None,
    };
    let report = suite(&p, &fx).await;
    report.assert_green();
    assert_eq!(
        report.skipped,
        vec![
            "conformance_delete_missing_is_ok",
            "conformance_create_refusal_leaves_no_inventory",
            "conformance_create_partial_leaves_no_inventory",
            "conformance_list_paginates_all",
            "conformance_auth_expired_surfaces_typed_error",
            "exec_without_exit_fails",
        ],
        "{report:?}"
    );
    assert!(
        report.passed.contains(&"stopped_run_is_retried_once")
            && report
                .passed
                .contains(&"unfinished_listing_is_never_complete")
            && report.passed.contains(&"egress_never_widens")
            && report.passed.contains(&"destroy_keeps_record_until_gone"),
        "{report:?}"
    );
    assert!(fake.count("stop") >= 1, "{report:?}");
    assert_eq!(fake.count("resume"), 1, "{report:?}");
}
