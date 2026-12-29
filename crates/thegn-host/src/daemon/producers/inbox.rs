//! The daemon's inbox producer (b163, THE-2214): polls each enabled
//! `[[inbox.accounts]]` entry of an implemented kind, diffs against the
//! account's seen-set (`inbox_account_state`), writes `inbox_item`
//! notification rows and submits `inbox_item` facts for new ids after the
//! baseline. Blocking; the owner runs it in `spawn_blocking`.
//!
//! - Accounts are polled when due (`last_poll_ms` + the account's effective
//!   interval), at most [`MAX_ACCOUNTS_PER_TICK`] per tick, rotating by name
//!   so none starves, and no account is started once its fetch could run past
//!   [`TICK_BUDGET`] (the first due account always starts; the elapsed-time
//!   check applies to remaining accounts, and the lease is renewed after the
//!   tick).
//! - The first successful poll of an account, or the first after its
//!   `config_digest` changed, is a baseline: at most
//!   `inbox::FIRST_POLL_SURFACE` rows are written directly, with no routing,
//!   no push and no automation event of any kind.
//! - Later polls emit each new item through the routed once-emitter (keyed on
//!   kind, source ref and message, so a crash between the emit and the state
//!   write cannot double-insert) and submit one `inbox_item` fact for it.
//! - Every item passes `inbox::sanitize_item` first. Item text reaches the
//!   notification `message` and `InboxFacts` (whose title rules see only as
//!   `message`); it never becomes argv, env, a path or a rule.
//! - Paused automation stops inbox polling too: the owner skips every
//!   producer's tick while paused.
//! - Offline (connectivity gate), a tick polls at most one due network
//!   account, and only when `connectivity::should_probe` allows it: the
//!   recovery probe of a daemon with no UI (THE-4619). A successful fetch by a
//!   network backend is online evidence; a `command` account's is not (its
//!   child may be local), so it never probes. A skipped tick writes nothing.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use thegn_core::automation::AutomationEventKind;
use thegn_core::config::{InboxAccount, InboxKind};
use thegn_core::db::Db;
use thegn_core::db_inbox::InboxAccountState;
use thegn_core::inbox::{InboxPage, diff, facts, message, sanitize_item, source_ref};
use thegn_core::store::NotificationStore;
use thegn_svc::inbox::{InboxBackend, InboxError};

use super::{TickCtx, TickOutcome};
use crate::automation_events::EventFacts;

/// At most this many accounts are polled per tick.
pub(crate) const MAX_ACCOUNTS_PER_TICK: usize = 16;

/// No account is started once its fetch timeout would carry the tick past
/// this. Below the shortest inbox lease (three 60 s cadences).
const TICK_BUDGET: Duration = Duration::from_secs(120);

/// The longest persisted cursor; a longer one is dropped (refetch from
/// scratch) rather than stored.
const MAX_CURSOR_CHARS: usize = 4096;

/// The notification kind (and fact kind) of inbox items.
const KIND: &str = "inbox_item";

/// The last account name polled; the next tick starts strictly after it.
static CURSOR: Mutex<Option<String>> = Mutex::new(None);

/// Builds the backend for an account (`thegn_svc::inbox::backend_for`;
/// tests inject a fake).
pub(crate) type BackendFor<'a> =
    &'a dyn Fn(&InboxAccount) -> Result<Box<dyn InboxBackend>, InboxError>;

/// Submits one automation fact (`automation_events::submit_fact`; tests
/// count calls).
pub(crate) type SubmitFact<'a> =
    &'a dyn Fn(AutomationEventKind, String, Option<String>, Option<String>, EventFacts);

/// One inbox tick. Blocking.
pub(crate) fn tick(ctx: &TickCtx) -> TickOutcome {
    tick_with(
        ctx,
        &thegn_svc::inbox::backend_for,
        &|kind, key, wt, msg, f| {
            crate::automation_events::submit_fact(kind, key, wt, msg, f);
        },
    )
}

/// The tick with its two side doors injected.
pub(crate) fn tick_with(
    ctx: &TickCtx,
    backend_for: BackendFor<'_>,
    submit: SubmitFact<'_>,
) -> TickOutcome {
    let inbox = &ctx.cfg.inbox;
    if !inbox.enabled {
        return TickOutcome::Skipped("inbox disabled");
    }
    let offline = crate::connectivity_gate::should_skip_refresh(
        &crate::hydrate::RefreshKind::Issues,
        thegn_core::connectivity::current(),
    );
    let Ok(db) = Db::open() else {
        return TickOutcome::Skipped("database unavailable");
    };
    let accounts: Vec<&InboxAccount> = inbox.implemented_enabled().collect();
    let keep: Vec<&str> = inbox
        .implemented_enabled()
        .map(|a| a.name.as_str())
        .collect();
    let mut due: Vec<(&InboxAccount, Option<InboxAccountState>)> = Vec::new();
    for account in accounts {
        let state = match db.inbox_state(&account.name) {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(target: "thegn::producers", account = %account.name, %error, "inbox state unreadable");
                continue;
            }
        };
        let interval_ms = ms(account.effective_poll_secs(inbox.poll_interval_secs));
        if is_due(state.as_ref(), interval_ms, ctx.now_ms) {
            due.push((account, state));
        }
    }
    due.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    let names: Vec<&str> = due.iter().map(|(a, _)| a.name.as_str()).collect();
    // Only a network account's success can end the offline state. Claim the
    // shared probe last, so a tick with none due leaves it to the others.
    if offline
        && (!due.iter().any(|(a, _)| reaches_network(a.kind))
            || !thegn_core::connectivity::should_probe())
    {
        return TickOutcome::Skipped("offline");
    }
    // Never offline: a probe tick must not drop the cursor and seen-set of an
    // account disabled for the outage.
    if !offline && let Err(error) = db.prune_inbox_states(&keep) {
        tracing::warn!(target: "thegn::producers", %error, "inbox state prune failed");
    }
    let mut start = {
        let cursor = CURSOR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rotation_start(&names, cursor.as_deref())
    };
    let limit = if offline {
        start = (start..due.len())
            .chain(0..start)
            .find(|i| reaches_network(due[*i].0.kind))
            .unwrap_or(start);
        1
    } else {
        MAX_ACCOUNTS_PER_TICK
    };
    let started = Instant::now();
    let mut work = 0;
    for (polled, (account, state)) in due
        .iter()
        .cycle()
        .skip(start)
        .take(due.len().min(limit))
        .enumerate()
    {
        // The first account of a tick always runs: its timeout is capped at
        // `MAX_TIMEOUT_SECS` (== TICK_BUDGET). The elapsed-time check applies
        // only to remaining accounts.
        if polled > 0 && started.elapsed() + fetch_timeout(account) > TICK_BUDGET {
            break;
        }
        work += poll_account(&db, account, state.clone(), ctx.now_ms, backend_for, submit);
        *CURSOR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(account.name.clone());
    }
    TickOutcome::Done { work }
}

fn ms(secs: u64) -> i64 {
    i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX)
}

/// Whether a successful fetch of this kind proves the network is up. A
/// `command` account runs an arbitrary child, which may be purely local.
fn reaches_network(kind: InboxKind) -> bool {
    kind != InboxKind::Command
}

/// Due when never polled, when the interval has passed, or when the stored
/// poll time is further ahead than one interval (the clock stepped back).
fn is_due(state: Option<&InboxAccountState>, interval_ms: i64, now_ms: i64) -> bool {
    let Some(state) = state else { return true };
    let next = state.last_poll_ms.saturating_add(interval_ms);
    next <= now_ms || state.last_poll_ms > now_ms.saturating_add(interval_ms)
}

/// Index of the first name strictly after `after` (wrapping to 0).
fn rotation_start(sorted: &[&str], after: Option<&str>) -> usize {
    after.map_or(0, |after| {
        sorted.iter().position(|name| *name > after).unwrap_or(0)
    })
}

/// The account's whole-fetch deadline (`timeout_secs`, clamped); shared with
/// `thegn inbox test` so the CLI honours it too.
pub(crate) fn fetch_timeout(account: &InboxAccount) -> Duration {
    Duration::from_secs(
        account
            .timeout_secs
            .clamp(1, thegn_core::config_inbox::MAX_TIMEOUT_SECS),
    )
}

/// Run one fetch on the shared background runtime (no runtime of our own,
/// no thread of our own), bounded by the account's timeout.
fn fetch(
    backend: &dyn InboxBackend,
    cursor: &str,
    max_items: usize,
    timeout: Duration,
) -> Result<InboxPage, InboxError> {
    thegn_svc::bg_runtime::block_on(async {
        tokio::time::timeout(timeout, backend.fetch(cursor, max_items)).await
    })
    .unwrap_or_else(|| Ok(Err(InboxError::Io("background runtime unavailable".into()))))
    .unwrap_or(Err(InboxError::Timeout))
}

/// Poll one account and persist its state. Returns the number of new items
/// surfaced after the baseline (baseline rows are not counted as work).
fn poll_account(
    db: &Db,
    account: &InboxAccount,
    state: Option<InboxAccountState>,
    now_ms: i64,
    backend_for: BackendFor<'_>,
    submit: SubmitFact<'_>,
) -> usize {
    let digest = account.config_digest();
    let mut state = state.unwrap_or_else(|| InboxAccountState {
        account: account.name.clone(),
        ..Default::default()
    });
    state.kind = account.kind.as_str().to_owned();
    let digest_changed = state.baselined && state.config_digest != digest;
    // A different source starts from scratch.
    let cursor = if digest_changed {
        String::new()
    } else {
        state.cursor.clone()
    };
    let max_items = account
        .max_items
        .clamp(1, thegn_core::config_inbox::MAX_ITEMS_CAP);
    let result = backend_for(account)
        .and_then(|backend| fetch(backend.as_ref(), &cursor, max_items, fetch_timeout(account)));
    let page = match result {
        Ok(page) => page,
        Err(error) => {
            record_error(db, state, now_ms, &error.to_string(), error.class());
            return 0;
        }
    };
    if reaches_network(account.kind) {
        thegn_core::connectivity::report_success();
    }
    let page = sanitize_page(page);
    let d = diff(&state.seen, state.baselined, digest_changed, &page);
    let kind = account.kind.as_str();
    let mut work = 0;
    for item in &d.new {
        let sref = source_ref(&account.name, &item.id);
        let msg = message(&account.name, item);
        if d.baseline {
            // Rows only: no routing, no push, no automation event.
            if let Err(error) = db.put_notification_once(KIND, &sref, &msg, "") {
                record_write_error(db, state, now_ms, &error);
                return work;
            }
            continue;
        }
        let inserted = match crate::automation_events::emit_once(db, KIND, &sref, &msg, "") {
            Ok(inserted) => inserted,
            Err(error) => {
                record_write_error(db, state, now_ms, &error);
                return work;
            }
        };
        // Not inserted: either a row for this exact item and message exists
        // (a replay after a crash before the state write: skip), or routing
        // declined to record it (no row at all: rules still see the fact).
        let fire = inserted || !db.has_notification(KIND, &sref).unwrap_or(true);
        if fire {
            submit(
                AutomationEventKind::InboxItem,
                sref,
                None,
                Some(msg),
                EventFacts {
                    inbox: Some(facts(kind, &account.name, item)),
                    ..Default::default()
                },
            );
            work += 1;
        }
    }
    let item_count = i64::try_from(page.items.len()).unwrap_or(i64::MAX);
    let next = InboxAccountState {
        config_digest: digest,
        cursor: page.cursor.unwrap_or_default(),
        seen: d.seen,
        baselined: true,
        last_poll_ms: now_ms,
        last_ok_ms: now_ms,
        last_error: String::new(),
        item_count,
        ..state
    };
    if let Err(error) = db.put_inbox_state(&next) {
        tracing::warn!(target: "thegn::producers", account = %account.name, %error, "inbox state write failed");
    }
    work
}

/// Sanitize every item (dropping the invalid), keep only well-formed
/// removed ids, and drop an over-long or control-laden cursor.
fn sanitize_page(page: InboxPage) -> InboxPage {
    let valid_id = |id: &String| {
        sanitize_item(thegn_core::inbox::InboxItem {
            id: id.clone(),
            ..Default::default()
        })
        .is_some_and(|clean| clean.id == *id)
    };
    InboxPage {
        items: page.items.into_iter().filter_map(sanitize_item).collect(),
        removed: page.removed.into_iter().filter(valid_id).collect(),
        cursor: page
            .cursor
            .filter(|c| c.chars().count() <= MAX_CURSOR_CHARS && !c.chars().any(char::is_control)),
        mode: page.mode,
        truncated: page.truncated,
    }
}

/// A failed fetch: stamp the poll time and the scrubbed error, nothing else
/// (the seen-set, cursor and baseline survive).
fn record_error(
    db: &Db,
    state: InboxAccountState,
    now_ms: i64,
    error: &str,
    class: thegn_svc::inbox::InboxErrorClass,
) {
    tracing::debug!(target: "thegn::producers", account = %state.account, ?class, "inbox fetch failed");
    let next = InboxAccountState {
        last_poll_ms: now_ms,
        // `put_inbox_state` strips control characters and caps the length.
        last_error: thegn_core::ci_log::redact(error),
        ..state
    };
    if let Err(error) = db.put_inbox_state(&next) {
        tracing::warn!(target: "thegn::producers", account = %next.account, %error, "inbox state write failed");
    }
}

fn record_write_error(db: &Db, state: InboxAccountState, now_ms: i64, error: &anyhow::Error) {
    tracing::warn!(target: "thegn::producers", account = %state.account, %error, "inbox notification write failed");
    record_error(
        db,
        state,
        now_ms,
        "notification write failed",
        thegn_svc::inbox::InboxErrorClass::Transient,
    );
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use thegn_core::config::Config;
    use thegn_core::inbox::{InboxItem, PageMode};
    use thegn_svc::inbox::InboxCaps;

    use super::*;

    /// Serialises the tests that share [`CURSOR`].
    static SERIAL: Mutex<()> = Mutex::new(());

    struct Fake(Result<InboxPage, InboxError>);

    impl InboxBackend for Fake {
        fn kind(&self) -> &'static str {
            "command"
        }
        fn caps(&self) -> InboxCaps {
            InboxCaps::default()
        }
        fn fetch<'a>(
            &'a self,
            _cursor: &'a str,
            _max_items: usize,
        ) -> BoxFuture<'a, Result<InboxPage, InboxError>> {
            let result = self.0.clone();
            Box::pin(async move { result })
        }
    }

    fn cfg(accounts: &[&str]) -> Arc<Config> {
        let mut cfg = Config::default();
        cfg.inbox.enabled = true;
        cfg.inbox.accounts = accounts
            .iter()
            .map(|name| InboxAccount {
                name: (*name).into(),
                kind: InboxKind::Command,
                command: vec!["true".into()],
                ..Default::default()
            })
            .collect();
        Arc::new(cfg)
    }

    fn page(ids: impl IntoIterator<Item = usize>) -> InboxPage {
        InboxPage {
            items: ids
                .into_iter()
                .map(|i| InboxItem {
                    id: format!("m{i}"),
                    title: format!("item {i}\u{202E}"),
                    updated_at: Some(i as i64),
                    ..Default::default()
                })
                .collect(),
            mode: PageMode::Snapshot,
            ..Default::default()
        }
    }

    fn rows(db: &Db) -> Vec<thegn_core::notification::Notification> {
        db.get_all_notifications(10_000)
            .unwrap()
            .into_iter()
            .filter(|n| n.kind.as_str() == KIND)
            .collect()
    }

    /// Run one tick against a fixed backend result; returns (outcome, facts).
    fn run(
        cfg: &Arc<Config>,
        now_ms: i64,
        result: Result<InboxPage, InboxError>,
    ) -> (TickOutcome, Vec<(String, EventFacts, Option<String>)>) {
        let submitted = RefCell::new(Vec::new());
        let outcome = tick_with(
            &TickCtx {
                cfg: cfg.clone(),
                now_ms,
            },
            &|_| Ok(Box::new(Fake(result.clone())) as Box<dyn InboxBackend>),
            &|kind, key, _wt, msg, facts| {
                assert_eq!(kind, AutomationEventKind::InboxItem);
                submitted.borrow_mut().push((key, facts, msg));
            },
        );
        (outcome, submitted.into_inner())
    }

    #[test]
    fn first_poll_baselines_then_one_new_item_is_one_row_and_one_fact() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        let cfg = cfg(&["work"]);
        let (outcome, submitted) = run(&cfg, 1_000_000, Ok(page(0..30)));
        assert_eq!(outcome, TickOutcome::Done { work: 0 });
        assert!(submitted.is_empty(), "no fact on the baseline");
        let db = Db::open().unwrap();
        let first = rows(&db);
        assert_eq!(first.len(), thegn_core::inbox::FIRST_POLL_SURFACE);
        assert!(first.iter().all(|n| !n.message.contains('\u{202E}')));
        let state = db.inbox_state("work").unwrap().unwrap();
        assert!(state.baselined);
        assert_eq!(state.seen.len(), 30);
        assert_eq!(state.item_count, 30);

        // Not due yet: nothing happens.
        let (outcome, submitted) = run(&cfg, 1_000_001, Ok(page(0..31)));
        assert_eq!(outcome, TickOutcome::Done { work: 0 });
        assert!(submitted.is_empty());

        // Due: one new id is one row and one fact.
        let later = 1_000_000 + 300_000;
        let (outcome, submitted) = run(&cfg, later, Ok(page(0..31)));
        assert_eq!(outcome, TickOutcome::Done { work: 1 });
        assert_eq!(rows(&db).len(), first.len() + 1);
        assert_eq!(submitted.len(), 1);
        let (key, facts, msg) = &submitted[0];
        assert_eq!(key, "inbox:work:m30");
        assert_eq!(msg.as_deref(), Some("[work] item 30"));
        let inbox = facts.inbox.as_ref().unwrap();
        assert_eq!(
            (
                inbox.account.as_str(),
                inbox.item_id.as_str(),
                inbox.kind.as_str()
            ),
            ("work", "m30", "command")
        );
    }

    #[test]
    fn identical_provider_ids_are_isolated_by_account_and_empty_accounts_stay_empty() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        let cfg = cfg(&["work", "personal", "empty"]);
        let empty = InboxPage::default();
        let outcome = tick_with(
            &TickCtx {
                cfg,
                now_ms: 1_000_000,
            },
            &|account| {
                let result = if account.name == "empty" {
                    Ok(empty.clone())
                } else {
                    Ok(page([0]))
                };
                Ok(Box::new(Fake(result)) as Box<dyn InboxBackend>)
            },
            &|_, _, _, _, _| {},
        );
        assert_eq!(outcome, TickOutcome::Done { work: 0 });
        let db = Db::open().unwrap();
        let mut sources: Vec<_> = rows(&db).into_iter().map(|row| row.source_ref).collect();
        sources.sort();
        assert_eq!(sources, ["inbox:personal:m0", "inbox:work:m0"]);
        assert_eq!(db.inbox_state("work").unwrap().unwrap().seen, ["m0"]);
        assert_eq!(db.inbox_state("personal").unwrap().unwrap().seen, ["m0"]);
        assert!(db.inbox_state("empty").unwrap().unwrap().seen.is_empty());
    }

    #[test]
    fn repeated_ids_keep_read_state_account_scoped_across_failed_refresh_and_reopen() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        let cfg = cfg(&["work", "personal", "empty"]);
        let empty = InboxPage::default();
        tick_with(
            &TickCtx {
                cfg: cfg.clone(),
                now_ms: 1_000_000,
            },
            &|account| {
                let page = if account.name == "empty" {
                    empty.clone()
                } else {
                    page([0])
                };
                Ok(Box::new(Fake(Ok(page))) as Box<dyn InboxBackend>)
            },
            &|_, _, _, _, _| {},
        );

        let db = Db::open().unwrap();
        let mut first_panel = crate::panel::PanelData::default();
        crate::hydrate_feed::populate_notifications(
            &db,
            std::path::Path::new("/repo"),
            &Config::default(),
            &crate::panel::scope::PanelScope::default(),
            &mut first_panel,
        );
        assert_eq!(first_panel.notifications.len(), 2);
        assert!(
            !first_panel
                .notifications
                .iter()
                .any(|row| row.source_ref.starts_with("inbox:empty:"))
        );
        let mut ui = crate::panel::PanelUi {
            open: crate::panel::Section::Notifications,
            ..Default::default()
        };
        let visible = crate::panel::sections::notifications::visible_indices(&first_panel, &ui);
        let work_cursor = visible
            .iter()
            .position(|&index| first_panel.notifications[index].source_ref == "inbox:work:m0")
            .unwrap();
        ui.notifications_cursor = work_cursor;
        let selected =
            crate::panel::sections::notifications::selected_notification(&first_panel, &ui)
                .unwrap();
        assert_eq!(selected.source_ref, "inbox:work:m0");
        assert_eq!(db.mark_notification_read(selected.id).unwrap(), 1);

        tick_with(
            &TickCtx {
                cfg,
                now_ms: 1_300_000,
            },
            &|account| {
                let result = match account.name.as_str() {
                    "personal" => Err(InboxError::Auth("expired token".into())),
                    "work" => Ok(page([0])),
                    _ => Ok(empty.clone()),
                };
                Ok(Box::new(Fake(result)) as Box<dyn InboxBackend>)
            },
            &|_, _, _, _, _| {},
        );
        drop(db);

        let reopened = Db::open().unwrap();
        let work_state = reopened.inbox_state("work").unwrap().unwrap();
        let personal_state = reopened.inbox_state("personal").unwrap().unwrap();
        let empty_state = reopened.inbox_state("empty").unwrap().unwrap();
        assert_eq!(work_state.last_ok_ms, 1_300_000);
        assert_eq!(empty_state.last_ok_ms, 1_300_000);
        assert_eq!(personal_state.last_ok_ms, 1_000_000);
        assert_eq!(
            personal_state.last_error,
            "authentication failed: expired token"
        );

        let mut model = crate::chrome::FrameModel::default();
        crate::hydrate_feed::populate_notifications(
            &reopened,
            std::path::Path::new("/repo"),
            &Config::default(),
            &crate::panel::scope::PanelScope::default(),
            &mut model.panel,
        );
        let mut ui = crate::panel::PanelUi {
            open: crate::panel::Section::Notifications,
            ..Default::default()
        };
        // Work's row was marked read, so render with read rows shown to see
        // both account chips; the default (unread-only) view is checked below.
        ui.notifications_show_read = true;
        let rendered =
            crate::panel::sections::notifications::content(&crate::panel::sections::SectionCtx {
                model: &model,
                ui: &ui,
                pipeline_lane: None,
                cols: 80,
                rows: 20,
            });
        let rendered_text = rendered
            .iter()
            .filter_map(|row| match &row.line {
                crate::seg::Line::Segs(segs) => Some(
                    segs.iter()
                        .map(|part| part.text.as_str())
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered_text.contains("[personal] inbox refresh failed: authentication failed"));
        assert!(rendered_text.contains("[work]"));
        assert!(rendered_text.contains("item 0"));
        assert!(!rendered_text.contains("[empty]"));
        ui.notifications_show_read = false;

        let mut rows = rows(&reopened);
        rows.sort_by(|a, b| a.source_ref.cmp(&b.source_ref));
        assert_eq!(
            rows.iter()
                .map(|row| row.source_ref.as_str())
                .collect::<Vec<_>>(),
            ["inbox:personal:m0", "inbox:work:m0"]
        );
        // Sorted by source ref: rows[0] is personal (failed), rows[1] is work.
        assert!(
            rows[1].read,
            "work's read state survives refresh and reopen"
        );
        assert!(!rows[0].read, "the failed account's row stays unread");
        assert!(empty_state.seen.is_empty());

        let unread = crate::panel::sections::notifications::visible_indices(&model.panel, &ui);
        assert_eq!(unread.len(), 1, "read rows stay hidden by default");
        assert_eq!(
            model.panel.notifications[unread[0]].source_ref,
            "inbox:personal:m0"
        );
        ui.notifications_show_read = true;
        let visible = crate::panel::sections::notifications::visible_indices(&model.panel, &ui);
        assert_eq!(visible.len(), 2, "show-read restores both account rows");
        let mut selected_refs = Vec::new();
        for cursor in 0..visible.len() {
            ui.notifications_cursor = cursor;
            let selected =
                crate::panel::sections::notifications::selected_notification(&model.panel, &ui)
                    .unwrap();
            selected_refs.push(selected.source_ref.clone());
            assert_eq!(
                thegn_core::inbox::parse_source_ref(&selected.source_ref),
                Some(if selected.read {
                    ("work", "m0")
                } else {
                    ("personal", "m0")
                }),
                "selection resolves to the selected account's provider item"
            );
        }
        selected_refs.sort();
        assert_eq!(
            selected_refs,
            ["inbox:personal:m0".to_owned(), "inbox:work:m0".to_owned()]
        );
    }

    #[test]
    fn a_replayed_new_item_is_not_inserted_or_fired_twice() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        let cfg = cfg(&["work"]);
        run(&cfg, 0, Ok(page(0..2)));
        let db = Db::open().unwrap();
        // A crash after the emit but before the state write: the row exists,
        // the seen-set does not have the id.
        let item = &page(2..3).items[0];
        let sanitized = sanitize_item(item.clone()).unwrap();
        db.put_notification_once(KIND, "inbox:work:m2", &message("work", &sanitized), "")
            .unwrap();
        let (_, submitted) = run(&cfg, 300_000, Ok(page(0..3)));
        assert!(submitted.is_empty(), "the replay fires nothing");
        assert_eq!(rows(&db).len(), 3);
        assert!(
            db.inbox_state("work")
                .unwrap()
                .unwrap()
                .seen
                .contains(&"m2".to_owned())
        );
    }

    #[test]
    fn todoist_backend_refreshes_durably_and_surfaces_revoked_credentials() {
        use std::io::{Read, Write};

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Self;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let token = "todoist-lane-token-2215";
        let _state =
            crate::daemon::support::IsolatedState::with_env(&[("THE_2215_TODOIST_TOKEN", token)]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let served_requests = requests.clone();
        let responses = [
            (
                "200 OK",
                r#"{"results":[{"id":"old","content":"baseline"}],"next_cursor":null}"#,
            ),
            (
                "200 OK",
                concat!(
                    r#"{"results":[{"id":"old","content":"baseline"},"#,
                    r#"{"id":"new","content":"after baseline"}],"next_cursor":null}"#,
                ),
            ),
            (
                "200 OK",
                concat!(
                    r#"{"results":[{"id":"old","content":"baseline"},"#,
                    r#"{"id":"new","content":"after baseline"}],"next_cursor":null}"#,
                ),
            ),
            ("401 Unauthorized", "{}"),
        ];
        let server = std::thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                served_requests
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).into_owned());
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\n\
                     content-type: application/json\r\n\
                     content-length: {}\r\n\
                     connection: close\r\n\
                     \r\n\
                     {body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let mut todoist = (*cfg(&["tasks"])).clone();
        todoist.inbox.accounts[0].kind = InboxKind::Todoist;
        todoist.inbox.accounts[0].token = "env:THE_2215_TODOIST_TOKEN".into();
        todoist.inbox.accounts[0].base_url = base_url;
        let todoist = Arc::new(todoist);
        let submitted = RefCell::new(Vec::new());
        let submit = |kind, key, _wt, msg, facts| {
            assert_eq!(kind, AutomationEventKind::InboxItem);
            submitted.borrow_mut().push((key, facts, msg));
        };
        let capture = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .without_time()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);

        let tick = |now_ms| {
            tick_with(
                &TickCtx {
                    cfg: todoist.clone(),
                    now_ms,
                },
                &thegn_svc::inbox::backend_for,
                &submit,
            )
        };
        assert_eq!(tick(0), TickOutcome::Done { work: 0 });
        assert!(submitted.borrow().is_empty(), "baseline submits no fact");
        assert_eq!(tick(300_000), TickOutcome::Done { work: 1 });
        assert_eq!(tick(600_000), TickOutcome::Done { work: 0 });
        assert_eq!(tick(900_000), TickOutcome::Done { work: 0 });
        server.join().unwrap();

        let submitted = submitted.into_inner();
        assert_eq!(submitted.len(), 1);
        assert_eq!(submitted[0].0, "inbox:tasks:new");
        assert_eq!(submitted[0].1.inbox.as_ref().unwrap().item_id, "new");

        let db = Db::open().unwrap();
        let durable = rows(&db);
        assert_eq!(durable.len(), 2);
        assert_eq!(
            durable
                .iter()
                .filter(|row| row.source_ref == "inbox:tasks:new")
                .count(),
            1
        );
        let state = db.inbox_state("tasks").unwrap().unwrap();
        assert_eq!(state.last_error, "authentication failed: HTTP 401");

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests.iter().all(|request| {
            request
                .to_ascii_lowercase()
                .contains(&format!("bearer {token}"))
        }));
        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("inbox fetch failed"), "log: {log}");
        assert!(!log.contains(token), "token leaked into logs: {log}");
    }

    #[test]
    fn an_error_records_last_error_and_keeps_seen() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        let cfg = cfg(&["work"]);
        run(&cfg, 0, Ok(page(0..3)));
        let db = Db::open().unwrap();
        let before = db.inbox_state("work").unwrap().unwrap();
        let (outcome, submitted) = run(
            &cfg,
            300_000,
            Err(InboxError::Auth(format!(
                "bad\u{1b}[31m token {}",
                "x".repeat(400)
            ))),
        );
        assert_eq!(outcome, TickOutcome::Done { work: 0 });
        assert!(submitted.is_empty());
        let after = db.inbox_state("work").unwrap().unwrap();
        assert_eq!(after.seen, before.seen);
        assert_eq!(after.cursor, before.cursor);
        assert_eq!(after.last_ok_ms, before.last_ok_ms);
        assert!(after.baselined);
        assert_eq!(after.last_poll_ms, 300_000);
        assert!(after.last_error.starts_with("authentication failed"));
        assert!(after.last_error.chars().count() <= 200);
        assert!(!after.last_error.chars().any(char::is_control));
    }

    #[test]
    fn a_successful_refresh_clears_the_previous_account_error() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        let cfg = cfg(&["work"]);
        run(&cfg, 0, Ok(page(0..1)));
        run(&cfg, 300_000, Err(InboxError::Auth("expired token".into())));
        let db = Db::open().unwrap();
        assert_eq!(
            db.inbox_state("work").unwrap().unwrap().last_error,
            "authentication failed: expired token"
        );

        run(&cfg, 600_000, Ok(page(0..1)));
        assert!(
            db.inbox_state("work")
                .unwrap()
                .unwrap()
                .last_error
                .is_empty()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn command_backend_acceptance_runs_through_polling_persistence_and_restart() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        *CURSOR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

        let dir = tempfile::tempdir().unwrap();
        let mode_file = dir.path().join("mode");
        let secret_file = dir.path().join("token");
        let pid_file = dir.path().join("child.pid");
        let leader_file = dir.path().join("leader.pid");
        std::fs::write(&mode_file, "baseline").unwrap();
        std::fs::write(&secret_file, "inbox-acceptance-secret").unwrap();
        thegn_core::fsperm::restrict_to_owner(&secret_file).unwrap();

        let command = r#"
test "$TOKEN" = inbox-acceptance-secret || exit 91
case "$(cat "$MODE_FILE")" in
  baseline) printf '%s\n' '{"method":"items","params":{"items":[{"id":"same","title":"Baseline"},{"id":"same","title":"Duplicate"}],"cursor":"base"}}' ;;
  update) printf '%s\n' '{"method":"items","params":{"items":[{"id":"same","title":"Baseline"},{"id":"new","title":"A\u202e title"},{"id":"new","title":"Duplicate"}],"cursor":"next"}}' ;;
  malformed) printf '%s\n' '{"method":"items","params":{"items":[{"id":"partial"}],"cursor":"partial"}}' '{"method":"items","params":{"items":"malformed","cursor":"broken"}}' ;;
  oversized) printf '%s\n' '{"method":"items","params":{"items":[{"id":"partial"}]}}'; printf '%1048577s' x ;;
  slow) sleep 120 & echo $! > "$PID_FILE"; echo $$ > "$LEADER_FILE"; wait ;;
esac
"#;
        let account = InboxAccount {
            name: "work".into(),
            kind: InboxKind::Command,
            command: vec!["sh".into(), "-c".into(), command.into()],
            env: [
                ("TOKEN".into(), format!("file:{}", secret_file.display())),
                ("MODE_FILE".into(), mode_file.to_string_lossy().into_owned()),
                ("PID_FILE".into(), pid_file.to_string_lossy().into_owned()),
                (
                    "LEADER_FILE".into(),
                    leader_file.to_string_lossy().into_owned(),
                ),
            ]
            .into_iter()
            .collect(),
            timeout_secs: 1,
            ..Default::default()
        };
        let mut config = Config::default();
        config.inbox.enabled = true;
        config.inbox.accounts = vec![account];
        let config = Arc::new(config);

        let probe = thegn_svc::inbox::probes(&config);
        assert_eq!(probe.len(), 1);
        assert!(probe[0].availability.is_ready(), "{probe:?}");

        let submitted = RefCell::new(Vec::new());
        let tick = |now_ms| {
            tick_with(
                &TickCtx {
                    cfg: config.clone(),
                    now_ms,
                },
                &thegn_svc::inbox::backend_for,
                &|kind, key, _wt, msg, facts| {
                    assert_eq!(kind, AutomationEventKind::InboxItem);
                    submitted.borrow_mut().push((key, msg, facts));
                },
            )
        };

        assert_eq!(tick(1_000_000), TickOutcome::Done { work: 0 });
        let db = Db::open().unwrap();
        let state = db.inbox_state("work").unwrap().unwrap();
        assert_eq!(state.cursor, "base");
        assert_eq!(state.seen, ["same"]);
        assert_eq!(rows(&db).len(), 1, "duplicate provider ids make one row");
        assert!(submitted.borrow().is_empty(), "baseline creates no facts");

        std::fs::write(&mode_file, "update").unwrap();
        assert_eq!(tick(1_300_000), TickOutcome::Done { work: 1 });
        let after_update = db.inbox_state("work").unwrap().unwrap();
        assert_eq!(after_update.cursor, "next");
        assert!(after_update.seen.contains(&"new".to_owned()));
        let inbox_rows = rows(&db);
        assert_eq!(inbox_rows.len(), 2);
        assert!(
            inbox_rows
                .iter()
                .all(|row| row.source_ref.starts_with("inbox:work:"))
        );
        assert!(
            !inbox_rows
                .iter()
                .any(|row| row.message.contains('\u{202e}'))
        );
        let facts = submitted.borrow();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].0, "inbox:work:new");
        let inbox_fact = facts[0].2.inbox.as_ref().unwrap();
        assert_eq!(
            (inbox_fact.account.as_str(), inbox_fact.item_id.as_str()),
            ("work", "new")
        );
        drop(facts);

        // Reopen the store and replay the persisted provider result as after a
        // daemon restart: the account seen-set suppresses a second row or fact.
        drop(db);
        assert_eq!(tick(1_600_000), TickOutcome::Done { work: 0 });
        let db = Db::open().unwrap();
        assert_eq!(rows(&db).len(), 2);
        assert_eq!(submitted.borrow().len(), 1);

        let persisted = db.inbox_state("work").unwrap().unwrap();
        for (mode, now_ms) in [("malformed", 1_900_000), ("oversized", 2_200_000)] {
            std::fs::write(&mode_file, mode).unwrap();
            assert_eq!(tick(now_ms), TickOutcome::Done { work: 0 });
            let failed = db.inbox_state("work").unwrap().unwrap();
            assert_eq!(failed.seen, persisted.seen, "{mode} changed the seen-set");
            assert_eq!(failed.cursor, persisted.cursor, "{mode} changed the cursor");
            assert_eq!(
                failed.last_ok_ms, persisted.last_ok_ms,
                "{mode} marked success"
            );
            assert!(
                !failed.last_error.is_empty(),
                "{mode} did not record an error"
            );
            assert_eq!(rows(&db).len(), 2, "{mode} published a partial page");
        }

        std::fs::write(&mode_file, "slow").unwrap();
        assert_eq!(tick(2_500_000), TickOutcome::Done { work: 0 });
        let failed = db.inbox_state("work").unwrap().unwrap();
        assert_eq!(failed.seen, persisted.seen);
        assert_eq!(failed.cursor, persisted.cursor);
        assert!(
            failed.last_error.contains("timed out"),
            "{}",
            failed.last_error
        );
        let child_pid = wait_numeric_pid(&pid_file);
        let leader_pid = wait_numeric_pid(&leader_file);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if process_terminated(child_pid) && process_reaped(leader_pid) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "poll timeout left child {child_pid} or unreaped command {leader_pid}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(target_os = "linux")]
    fn wait_numeric_pid(path: &std::path::Path) -> u32 {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(contents) = std::fs::read_to_string(path)
                && let Ok(pid) = contents.trim().parse::<u32>()
                && pid > 0
            {
                return pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "command did not publish pid at {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(target_os = "linux")]
    fn process_terminated(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    }

    #[cfg(target_os = "linux")]
    fn process_reaped(pid: u32) -> bool {
        !std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    #[test]
    fn a_disabled_accounts_state_is_pruned() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        run(&cfg(&["a", "b"]), 0, Ok(page(0..1)));
        let db = Db::open().unwrap();
        assert_eq!(db.inbox_states().unwrap().len(), 2);
        let mut only_a = (*cfg(&["a", "b"])).clone();
        only_a.inbox.accounts[1].enabled = false;
        run(&Arc::new(only_a), 1, Ok(page(0..1)));
        let names: Vec<_> = db
            .inbox_states()
            .unwrap()
            .into_iter()
            .map(|s| s.account)
            .collect();
        assert_eq!(names, ["a"]);
    }

    #[test]
    fn a_digest_change_rebaselines_without_facts() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        let cfg1 = cfg(&["work"]);
        run(&cfg1, 0, Ok(page(0..2)));
        let mut changed = (*cfg1).clone();
        changed.inbox.accounts[0].command = vec!["other".into()];
        let (_, submitted) = run(&Arc::new(changed), 300_000, Ok(page(5..8)));
        assert!(submitted.is_empty(), "a new source is a baseline");
    }

    /// `timeout_secs = 120` is the documented maximum. It equals the tick
    /// budget, so the account (and every account rotated after it) must still
    /// be polled rather than refused by the budget check on every tick.
    #[test]
    fn an_account_at_the_maximum_timeout_is_still_polled() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = crate::daemon::support::IsolatedState::new();
        *CURSOR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let mut slow = (*cfg(&["a", "b"])).clone();
        slow.inbox.accounts[0].timeout_secs = thegn_core::config_inbox::MAX_TIMEOUT_SECS;
        run(&Arc::new(slow), 0, Ok(page(0..1)));
        let db = Db::open().unwrap();
        let state = db.inbox_state("a").unwrap();
        assert!(
            state.is_some_and(|s| s.baselined),
            "the 120 s account was never polled"
        );
        assert!(db.inbox_state("b").unwrap().is_some());
    }

    #[test]
    fn disabled_inbox_ticks_nothing() {
        let mut off = (*cfg(&["work"])).clone();
        off.inbox.enabled = false;
        let (outcome, submitted) = run(&Arc::new(off), 0, Ok(page(0..1)));
        assert_eq!(outcome, TickOutcome::Skipped("inbox disabled"));
        assert!(submitted.is_empty());
    }

    #[test]
    fn due_and_rotation_rules() {
        let state = |last_poll_ms| InboxAccountState {
            last_poll_ms,
            ..Default::default()
        };
        assert!(is_due(None, 60_000, 0));
        assert!(!is_due(Some(&state(1_000)), 60_000, 60_999), "not due");
        assert!(is_due(Some(&state(1_000)), 60_000, 61_000));
        assert!(
            is_due(Some(&state(10_000_000)), 60_000, 1_000),
            "a poll time from a clock that stepped back"
        );
        let names = ["a", "b", "c"];
        assert_eq!(rotation_start(&names, None), 0);
        assert_eq!(rotation_start(&names, Some("a")), 1);
        assert_eq!(rotation_start(&names, Some("c")), 0, "wraps");
        assert_eq!(rotation_start(&names, Some("bb")), 2, "a removed name");
    }

    #[test]
    fn sanitize_page_drops_bad_ids_and_cursors() {
        let raw = InboxPage {
            items: vec![
                InboxItem {
                    id: "ok".into(),
                    ..Default::default()
                },
                InboxItem {
                    id: "bad id".into(),
                    ..Default::default()
                },
            ],
            removed: vec!["x".into(), "../etc".into(), "y\n".into()],
            cursor: Some("c\u{7}".into()),
            mode: PageMode::Delta,
            truncated: true,
        };
        let clean = sanitize_page(raw);
        assert_eq!(clean.items.len(), 1);
        assert_eq!(clean.removed, ["x"]);
        assert_eq!(clean.cursor, None);
        assert!(clean.truncated && clean.mode == PageMode::Delta);
        let long = sanitize_page(InboxPage {
            cursor: Some("c".repeat(MAX_CURSOR_CHARS + 1)),
            ..Default::default()
        });
        assert_eq!(long.cursor, None);
    }

    /// THE-4619: offline, one due network account is polled per probe and its
    /// success ends the offline state; command accounts never take the probe.
    #[test]
    fn an_offline_daemon_recovers_through_one_inbox_probe() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::inbox::tests::an_offline_daemon_recovers_through_one_inbox_probe",
        ) {
            return;
        }
        use thegn_core::connectivity::{self, Connectivity};

        let _state = crate::testenv::IsolatedState::new();
        let command_only = cfg(&["a", "b"]);
        let mut mixed = (*cfg(&["a", "b", "c", "d"])).clone();
        for account in &mut mixed.inbox.accounts[2..] {
            account.kind = InboxKind::Todoist;
        }
        let polled = RefCell::new(Vec::new());
        let tick = |cfg: &Arc<Config>, now_ms: i64| {
            polled.borrow_mut().clear();
            let outcome = tick_with(
                &TickCtx {
                    cfg: cfg.clone(),
                    now_ms,
                },
                &|account| {
                    polled.borrow_mut().push(account.name.clone());
                    Ok(Box::new(Fake(Ok(page([0])))) as Box<dyn InboxBackend>)
                },
                &|_, _, _, _, _| {},
            );
            (outcome, polled.borrow().clone())
        };
        let skipped = (TickOutcome::Skipped("offline"), Vec::new());

        connectivity::install_thresholds(3, 3_600_000);
        for _ in 0..3 {
            connectivity::report_failure();
        }
        assert_eq!(connectivity::current(), Connectivity::Offline);

        // A command account proves nothing about the network: no poll, and
        // the first probe stays available.
        assert_eq!(tick(&command_only, 1_000_000), skipped);
        let mixed = Arc::new(mixed);
        connectivity::install_forced(Some(Connectivity::Offline));
        assert_eq!(tick(&mixed, 1_000_000), skipped);
        connectivity::install_forced(None);

        // One account only, the network one.
        let (_, names) = tick(&mixed, 1_000_000);
        assert_eq!(names, ["c"]);
        assert_eq!(connectivity::current(), Connectivity::Online);
        let (_, names) = tick(&mixed, 1_000_000);
        assert_eq!(names, ["d", "a", "b"], "every due account is polled again");
    }

    #[test]
    fn a_skipped_offline_tick_keeps_a_disabled_accounts_baseline() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::inbox::tests::a_skipped_offline_tick_keeps_a_disabled_accounts_baseline",
        ) {
            return;
        }
        use thegn_core::connectivity::{self, Connectivity};

        let _state = crate::testenv::IsolatedState::new();
        run(&cfg(&["a", "b"]), 1_000_000, Ok(page([0])));
        connectivity::install_forced(Some(Connectivity::Offline));
        let (outcome, _) = run(&cfg(&["a"]), 2_000_000, Ok(page([0])));
        assert_eq!(outcome, TickOutcome::Skipped("offline"));
        let state = Db::open().unwrap().inbox_state("b").unwrap();
        assert!(state.is_some_and(|s| s.baselined));
    }

    #[test]
    fn an_offline_tick_with_nothing_due_leaves_the_probe_to_others() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::inbox::tests::an_offline_tick_with_nothing_due_leaves_the_probe_to_others",
        ) {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let mut network = (*cfg(&["work"])).clone();
        network.inbox.accounts[0].kind = InboxKind::Todoist;
        let cfg = Arc::new(network);
        run(&cfg, 1_000_000, Ok(page([0])));
        for _ in 0..3 {
            thegn_core::connectivity::report_failure();
        }
        let (outcome, _) = run(&cfg, 1_000_001, Ok(page([0])));
        assert_eq!(outcome, TickOutcome::Skipped("offline"));
        assert!(thegn_core::connectivity::should_probe(), "still unclaimed");
    }
}
