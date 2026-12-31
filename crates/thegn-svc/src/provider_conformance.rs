//! Provider conformance suite (WS08-P1-08): one `suite` entry point run over
//! today's `RemoteProvider` and its optional traits, against the sprites fake
//! server, the Vercel `FakeApi`, Fly and VPS fakes, and the machine0 fake. The
//! cases are
//! `create_records_before_request`, `conformance_delete_missing_is_ok`,
//! `destroy_unrecorded_refused`, `inventory_contains_created`,
//! `run_captures_exit_and_output`, `exec_without_exit_fails`,
//! `stopped_run_is_retried_once`, `reads_never_resume`,
//! `inventory_partial_keeps_created`, `unfinished_listing_is_never_complete`,
//! `create_respects_cap`, `egress_never_widens`, `stop_resume_round_trip`,
//! `destroy_keeps_record_until_gone`, `destroy_is_idempotent`,
//! `conformance_create_refusal_leaves_no_inventory`,
//! `conformance_create_partial_leaves_no_inventory`,
//! `conformance_list_paginates_all`,
//! `conformance_auth_expired_surfaces_typed_error`, and `probe_report_shape`.
//! WS08-P1-08 extends this file rather than replacing it:
//! add cases to `suite`, keep the names stable.
//!
//! A case is *skipped* (never failed) only when the [`Fixture`] says the op is
//! unbacked (no probe, no `foreign`, `supports_run == false`).
//! A new `Fixture` field is optional; each fixture test pins its `report.skipped`
//! list so a skip is always visible.

use std::future::Future;

use crate::provider::{InventoryReport, Provider};

/// A probe over the fake control plane the fixture runs against.
pub type Probe<T> = Box<dyn Fn() -> T + Send + Sync>;

/// Counts the DELETE requests a fake has seen for one name.
pub type DeleteCounter = Box<dyn Fn(&str) -> usize + Send + Sync>;

/// Arms (`true`) or disarms (`false`) the fake so a DELETE of the name is accepted (2xx)
/// while the sandbox stays present on every later read.
pub type HoldSwitch = Box<dyn Fn(&str, bool) + Send + Sync>;

/// Arms (`true`) or disarms (`false`) a fake-wide behaviour.
pub type Switch = Box<dyn Fn(bool) + Send + Sync>;

/// Arms a definite create refusal before the fake creates a resource.
pub type CreateRefusal = Switch;

/// Arms a create failure after the fake has materialized the resource.
pub type PartialCreate = Switch;

/// Proves that an armed create fault was observed by the fake.
pub type FaultProbe = Box<dyn Fn() -> bool + Send + Sync>;

/// Arms a missing-delete response and reports whether the fake served it.
pub type MissingDelete = Box<dyn Fn(bool) -> bool + Send + Sync>;

/// Arms a two-page list and returns its expected IDs, plus the number of pages fetched.
pub type PaginatedList = Box<dyn Fn(bool) -> (Vec<String>, usize) + Send + Sync>;

/// Makes the fake refuse the next `n` one-shot runs as "the session stopped"
/// (refused in the response head: nothing started); `0` disarms.
pub type RunRefusal = Box<dyn Fn(u32) + Send + Sync>;

/// Whether the network policy the fake last accepted for a name lets every
/// domain through; `None` when the fake accepted none.
pub type EgressProbe = Box<dyn Fn(&str) -> Option<bool> + Send + Sync>;

/// Whether this host's ownership record for a name is on disk.
pub type RecordProbe = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// What one provider run of the suite works against.
#[derive(Default)]
pub struct Fixture {
    /// The sandbox the provider's `create` yields (and the provider owns).
    pub created: String,
    /// A name no sandbox has.
    pub missing: String,
    /// A sandbox the provider can see but did not create, when the fixture has one.
    pub foreign: Option<String>,
    /// Whether the provider can run a command in a sandbox.
    pub supports_run: bool,
    /// The `(exit code, output substring)` the fake's exec answers with.
    pub run_expect: (i32, &'static str),
    /// Whether the ownership ledger record existed when the create request
    /// arrived (the fake records it); `None` when the fixture cannot tell.
    pub ledger_at_create: Option<Probe<Option<bool>>>,
    /// How many DELETE requests the fake has seen for a name.
    pub deletes_for: Option<Probe<DeleteCounter>>,
    /// How many wakes the fake has seen (Vercel resume requests, Sprites exec
    /// upgrades); `None` skips `reads_never_resume`.
    pub resumes: Option<Probe<usize>>,
    /// The provider's instance cap (`max_instances`) when the fixture is
    /// configured with one the suite can fill; `None` skips `create_respects_cap`.
    pub cap: Option<usize>,
    /// Whether the fake backs `suspend` + `resume` (Fly, Vercel); `false`
    /// skips `stop_resume_round_trip`.
    pub supports_stop: bool,
    /// `None` (with `recorded`) skips `destroy_keeps_record_until_gone`.
    pub hold_after_delete: Option<HoldSwitch>,
    /// `None` skips `destroy_keeps_record_until_gone`.
    pub recorded: Option<RecordProbe>,
    /// Backs `exec_without_exit_fails`; `None` skips it.
    pub drop_exit: Option<Switch>,
    /// Backs `stopped_run_is_retried_once`; `None` skips it.
    pub refuse_runs_stopped: Option<RunRefusal>,
    /// One-shot run requests the fake saw, refused or not; `None` skips
    /// `stopped_run_is_retried_once`.
    pub runs: Option<Probe<usize>>,
    /// Backs `unfinished_listing_is_never_complete`; `None` skips it.
    pub unfinished_listing: Option<Switch>,
    /// Backs `egress_never_widens`; `None` skips it.
    pub egress_allows_all: Option<EgressProbe>,
    /// Arms a definite create refusal; `None` skips the case.
    pub create_refusal: Option<CreateRefusal>,
    /// True only after the fake returned its injected create refusal.
    pub create_refusal_fired: Option<FaultProbe>,
    /// Arms a partial create; `None` skips the case.
    pub partial_create: Option<PartialCreate>,
    /// True only after the fake materialized a resource and returned its injected error.
    pub partial_create_fired: Option<FaultProbe>,
    /// Whether the fake held the resource when it failed the injected partial
    /// create (the provider may have removed it before `create` returned).
    pub partial_create_materialized: Option<FaultProbe>,
    /// Backs an explicit missing-delete response for the configured provider path.
    pub missing_delete: Option<MissingDelete>,
    /// Arms a paginated fake listing; `None` skips the case.
    pub paginated_list: Option<PaginatedList>,
    /// Arms an HTTP 401 from lifecycle calls; `None` skips the typed-error case.
    pub expired_auth: Option<Switch>,
    /// True only after the fake refused a call with its injected HTTP 401.
    pub expired_auth_fired: Option<FaultProbe>,
}

/// The outcome of one suite run, case by case.
#[derive(Debug, Default)]
pub struct Report {
    pub passed: Vec<&'static str>,
    pub failed: Vec<(&'static str, String)>,
    pub skipped: Vec<&'static str>,
}

impl Report {
    /// Panic with every failure, if any.
    pub fn assert_green(&self) {
        assert!(self.failed.is_empty(), "conformance failures: {self:#?}");
    }

    fn record(&mut self, case: &'static str, result: Result<(), String>) {
        match result {
            Ok(()) => self.passed.push(case),
            Err(why) => self.failed.push((case, why)),
        }
    }
}

fn ensure(cond: bool, why: impl FnOnce() -> String) -> Result<(), String> {
    if cond { Ok(()) } else { Err(why()) }
}

fn complete_inventory_rows(
    inventory: InventoryReport,
) -> Result<Vec<crate::provider::SandboxInfo>, String> {
    match inventory {
        InventoryReport::Complete(rows) => Ok(rows),
        InventoryReport::Partial { reason, .. } => Err(format!(
            "inventory is partial; absence is not established: {reason}"
        )),
    }
}

fn conformance_argv() -> [String; 3] {
    ["sh".into(), "-c".into(), "echo conformance".into()]
}

async fn case<F: Future<Output = Result<(), String>>>(
    report: &mut Report,
    name: &'static str,
    run: Option<F>,
) {
    match run {
        Some(run) => {
            let result = run.await;
            report.record(name, result);
        }
        None => report.skipped.push(name),
    }
}

/// Run every conformance case against `p`.
pub async fn suite(p: &Provider, fx: &Fixture) -> Report {
    let mut report = Report::default();

    case(
        &mut report,
        "create_records_before_request",
        fx.ledger_at_create.as_ref().map(|probe| async move {
            p.create()
                .await
                .map_err(|e| format!("create failed: {e:#}"))?;
            ensure(probe() == Some(true), || {
                "the ledger record was not on disk when the create request arrived".into()
            })
        }),
    )
    .await;

    case(
        &mut report,
        "conformance_delete_missing_is_ok",
        fx.missing_delete.as_ref().map(|arm| async move {
            // Whether a DELETE goes out is the provider's business: a sandbox
            // this host recorded is deleted 404-tolerantly, an unrecorded one
            // is only probed. The contract is that teardown is idempotent.
            arm(true);
            let first = p.destroy(&fx.missing).await;
            let second = p.destroy(&fx.missing).await;
            let observed = arm(false);
            first.map_err(|e| format!("destroying a missing sandbox failed: {e:#}"))?;
            second.map_err(|e| format!("repeated missing destroy failed: {e:#}"))?;
            ensure(observed, || {
                "the fake did not serve its missing-delete response".into()
            })
        }),
    )
    .await;

    case(
        &mut report,
        "destroy_unrecorded_refused",
        fx.foreign.as_ref().map(|foreign| async move {
            let count = fx.deletes_for.as_ref().map(|probe| probe());
            ensure(p.destroy(foreign).await.is_err(), || {
                format!("destroy of unrecorded {foreign} succeeded")
            })?;
            let after = count.as_ref().map_or(0, |c| c(foreign));
            ensure(after == 0, || {
                format!("a DELETE for unrecorded {foreign} was sent")
            })
        }),
    )
    .await;

    case(
        &mut report,
        "inventory_contains_created",
        Some(async {
            let ids = match p.inventory().await {
                Ok(InventoryReport::Complete(rows)) => rows,
                Ok(InventoryReport::Partial { rows, .. }) => rows,
                Err(e) => return Err(format!("inventory failed: {e:#}")),
            };
            ensure(ids.iter().any(|row| row.id == fx.created), || {
                format!("inventory lacks {}: {ids:?}", fx.created)
            })
        }),
    )
    .await;

    case(
        &mut report,
        "conformance_create_refusal_leaves_no_inventory",
        fx.create_refusal.as_ref().map(|arm| async move {
            p.destroy(&fx.created)
                .await
                .map_err(|e| format!("prepare refused create: {e:#}"))?;
            let check = async {
                arm(true);
                let result = p.create().await;
                arm(false);
                ensure(
                    fx.create_refusal_fired
                        .as_ref()
                        .is_some_and(|probe| probe()),
                    || "the fake did not fire its create refusal".into(),
                )?;
                ensure(result.is_err(), || "a refused create succeeded".into())?;
                let inventory = p
                    .inventory()
                    .await
                    .map_err(|e| format!("inventory after refused create failed: {e:#}"))?;
                let rows = complete_inventory_rows(inventory)?;
                ensure(!rows.iter().any(|row| row.id == fx.created), || {
                    format!("refused create left {} in inventory: {rows:?}", fx.created)
                })
            }
            .await;
            let restore = async {
                p.destroy(&fx.created)
                    .await
                    .map_err(|e| format!("clear fixture before restore: {e:#}"))?;
                p.create()
                    .await
                    .map_err(|e| format!("restore fixture: {e:#}"))?;
                Ok(())
            }
            .await;
            check.and(restore)
        }),
    )
    .await;

    case(
        &mut report,
        "conformance_create_partial_leaves_no_inventory",
        fx.partial_create.as_ref().map(|arm| async move {
            let check = async {
                p.destroy(&fx.created)
                    .await
                    .map_err(|e| format!("prepare partial create: {e:#}"))?;
                arm(true);
                let result = p.create().await;
                arm(false);
                ensure(
                    fx.partial_create_fired
                        .as_ref()
                        .is_some_and(|probe| probe()),
                    || "the fake did not fire its partial-create fault".into(),
                )?;
                ensure(
                    fx.partial_create_materialized
                        .as_ref()
                        .is_some_and(|probe| probe()),
                    || "the fake did not materialize the resource before failing".into(),
                )?;
                ensure(result.is_err(), || "a partial create succeeded".into())?;
                let inventory = p
                    .inventory()
                    .await
                    .map_err(|e| format!("inventory after partial create failed: {e:#}"))?;
                let rows = complete_inventory_rows(inventory)?;
                ensure(!rows.iter().any(|row| row.id == fx.created), || {
                    format!("partial create left {} in inventory: {rows:?}", fx.created)
                })
            }
            .await;
            let cleanup = p
                .destroy(&fx.created)
                .await
                .map_err(|e| format!("cleanup partial create: {e:#}"));
            let restore = async {
                p.destroy(&fx.created)
                    .await
                    .map_err(|e| format!("clear fixture before restore: {e:#}"))?;
                p.create()
                    .await
                    .map_err(|e| format!("restore fixture: {e:#}"))?;
                Ok(())
            }
            .await;
            check.and(cleanup).and(restore)
        }),
    )
    .await;

    case(
        &mut report,
        "conformance_list_paginates_all",
        fx.paginated_list.as_ref().map(|arm| async move {
            let (expected, pages_before) = arm(true);
            let result = p.list().await;
            let (_, pages_after) = arm(false);
            let ids = result.map_err(|e| format!("paginated list failed: {e:#}"))?;
            ensure(
                !expected.is_empty() && expected.iter().all(|id| ids.contains(id)),
                || format!("paginated list returned {ids:?}, expected {expected:?}"),
            )?;
            ensure(pages_after >= pages_before + 2, || {
                format!(
                    "paginated listing fetched {pages_after} pages; expected two distinct pages"
                )
            })
        }),
    )
    .await;

    case(
        &mut report,
        "conformance_auth_expired_surfaces_typed_error",
        fx.expired_auth.as_ref().map(|arm| async move {
            arm(true);
            let result = p.inventory().await;
            arm(false);
            ensure(
                fx.expired_auth_fired.as_ref().is_some_and(|probe| probe()),
                || "the fake did not fire its auth refusal".into(),
            )?;
            match result {
                Err(error)
                    if error
                        .downcast_ref::<crate::provider::ProviderAuthExpired>()
                        .is_some() =>
                {
                    Ok(())
                }
                Err(error) => Err(format!("auth expiry was not typed: {error:#}")),
                Ok(inventory) => Err(format!("expired auth returned {inventory:?}")),
            }
        }),
    )
    .await;

    case(
        &mut report,
        "run_captures_exit_and_output",
        fx.supports_run.then_some(async {
            let argv = conformance_argv();
            let (code, out) = p
                .run_exec(&fx.created, &argv, None, &[])
                .await
                .map_err(|e| format!("run_exec failed: {e:#}"))?;
            let (want_code, want_out) = fx.run_expect;
            ensure(code == want_code && out.contains(want_out), || {
                format!("got ({code}, {out:?}), want ({want_code}, ..{want_out:?}..)")
            })
        }),
    )
    .await;

    case(
        &mut report,
        "exec_without_exit_fails",
        fx.drop_exit.as_ref().map(|arm| async move {
            arm(true);
            let result = p
                .run_exec(&fx.created, &conformance_argv(), None, &[])
                .await;
            arm(false);
            match result {
                Ok((code, out)) => Err(format!(
                    "an exec stream with no exit status returned ({code}, {out:?})"
                )),
                Err(_) => Ok(()),
            }
        }),
    )
    .await;

    case(
        &mut report,
        "stopped_run_is_retried_once",
        fx.refuse_runs_stopped
            .as_ref()
            .zip(fx.runs.as_ref())
            .map(|(refuse, runs)| async move {
                refuse(1);
                let before = runs();
                let first_result = p
                    .run_exec(&fx.created, &conformance_argv(), None, &[])
                    .await;
                let first = runs().saturating_sub(before);

                refuse(2);
                let before = runs();
                let second_result = p
                    .run_exec(&fx.created, &conformance_argv(), None, &[])
                    .await;
                let second = runs().saturating_sub(before);

                refuse(0);
                ensure(first_result.is_ok() && first == 2, || {
                    "a run refused once because the session stopped was not retried exactly once"
                        .into()
                })?;
                ensure(second_result.is_err() && second == 2, || {
                    "a second stop refusal was retried past the one allowed retry".into()
                })
            }),
    )
    .await;

    case(
        &mut report,
        "reads_never_resume",
        fx.resumes.as_ref().map(|probe| async move {
            let before = probe();
            p.list().await.map_err(|e| format!("list failed: {e:#}"))?;
            p.inventory()
                .await
                .map_err(|e| format!("inventory failed: {e:#}"))?;
            let after = probe();
            ensure(after == before, || {
                format!("reads resumed a sandbox ({before} -> {after})")
            })
        }),
    )
    .await;

    case(
        &mut report,
        "inventory_partial_keeps_created",
        Some(async {
            // A Partial listing must still carry every row it did read: the
            // created sandbox may never vanish from a degraded report.
            match p.inventory().await {
                Ok(InventoryReport::Complete(_)) => Ok(()),
                Ok(InventoryReport::Partial { rows, .. }) => {
                    ensure(rows.iter().any(|row| row.id == fx.created), || {
                        format!("partial inventory dropped {}: {rows:?}", fx.created)
                    })
                }
                Err(e) => Err(format!("inventory failed: {e:#}")),
            }
        }),
    )
    .await;

    case(
        &mut report,
        "unfinished_listing_is_never_complete",
        fx.unfinished_listing.as_ref().map(|arm| async move {
            arm(true);
            let inventory = p.inventory().await;
            arm(true);
            let list = p.list().await;
            arm(false);

            ensure(
                !matches!(&inventory, Ok(InventoryReport::Complete(_))),
                || "an unfinished listing was reported Complete".into(),
            )?;
            if let Ok(InventoryReport::Partial { rows, .. }) = &inventory {
                ensure(rows.iter().any(|row| row.id == fx.created), || {
                    format!("partial inventory dropped {}: {rows:?}", fx.created)
                })?;
            }
            ensure(list.is_err(), || {
                "list() accepted an unfinished listing".into()
            })
        }),
    )
    .await;

    case(
        &mut report,
        "create_respects_cap",
        fx.cap.map(|cap| async move {
            // Fill the cap, then the cap+1 create must be refused. Creates the
            // fake already satisfied count toward the cap (idempotent by name).
            let mut refused = false;
            for _ in 0..=cap {
                if p.create().await.is_err() {
                    refused = true;
                    break;
                }
            }
            ensure(refused, || {
                format!("create {} succeeded past the cap of {cap}", cap + 1)
            })
        }),
    )
    .await;

    case(
        &mut report,
        "egress_never_widens",
        fx.egress_allows_all.as_ref().map(|probe| async move {
            let allow = ["a.example".to_string()];
            let shadowed = p.set_network_policy(&fx.created, &allow, &allow).await;
            if shadowed.is_ok() {
                ensure(probe(&fx.created) == Some(false), || {
                    "an allow list emptied by blocks was applied as allow-all".into()
                })?;
            }
            let applied = p.set_network_policy(&fx.created, &allow, &[]).await;
            ensure(applied.is_ok(), || {
                "a non-empty allow list was refused".into()
            })?;
            ensure(probe(&fx.created) == Some(false), || {
                "an allow list was applied as allow-all".into()
            })
        }),
    )
    .await;

    case(
        &mut report,
        "stop_resume_round_trip",
        fx.supports_stop.then_some(async {
            p.suspend(&fx.created)
                .await
                .map_err(|e| format!("suspend failed: {e:#}"))?;
            p.suspend(&fx.created)
                .await
                .map_err(|e| format!("second suspend not idempotent: {e:#}"))?;
            p.resume(&fx.created)
                .await
                .map_err(|e| format!("resume failed: {e:#}"))
        }),
    )
    .await;

    case(
        &mut report,
        "destroy_keeps_record_until_gone",
        fx.hold_after_delete.as_ref().zip(fx.recorded.as_ref()).map(
            |(hold, recorded)| async move {
                ensure(recorded(&fx.created), || {
                    "the ownership record was not present before destroy".into()
                })?;
                hold(&fx.created, true);
                let result = p.destroy(&fx.created).await;
                hold(&fx.created, false);
                ensure(result.is_err(), || {
                    "destroy reported success while the sandbox was still present".into()
                })?;
                ensure(recorded(&fx.created), || {
                    "the ownership record was dropped before the sandbox was proven gone".into()
                })
            },
        ),
    )
    .await;

    // Last: it removes the sandbox the cases above work against.
    case(
        &mut report,
        "destroy_is_idempotent",
        Some(async {
            // Idempotence is the contract, not the request count: a provider
            // may re-send a 404-tolerant DELETE for a sandbox it recorded.
            p.destroy(&fx.created)
                .await
                .map_err(|e| format!("first destroy failed: {e:#}"))?;
            p.destroy(&fx.created)
                .await
                .map_err(|e| format!("second destroy failed: {e:#}"))?;
            let ids = match p.inventory().await {
                Ok(InventoryReport::Complete(rows)) => rows,
                Ok(InventoryReport::Partial { rows, .. }) => rows,
                Err(e) => return Err(format!("inventory failed: {e:#}")),
            };
            ensure(!ids.iter().any(|row| row.id == fx.created), || {
                format!("destroyed {} still in inventory: {ids:?}", fx.created)
            })
        }),
    )
    .await;

    let shape = std::panic::catch_unwind(|| {
        let mut cfg = thegn_core::config::Config::default();
        cfg.host_discovery.tailnet.enabled = false;
        crate::conformance::assert_report_invariants(&crate::seam::registry::probes(&cfg));
    });
    report.record(
        "probe_report_shape",
        shape.map_err(|_| "assert_report_invariants panicked".to_string()),
    );

    report
}
