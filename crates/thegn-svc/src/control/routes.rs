//! The control API's route table: one row per HTTP route, naming the
//! capability it serves. `http::router` folds this into the axum router, and
//! `routes_cover_catalog` asserts it against
//! [`thegn_core::capability::CATALOG`] — so a new verb without a route, a
//! route without a catalog row, or a stale `SURFACE_GAPS` excuse all fail
//! `just test`.

use axum::routing::{MethodRouter, delete, get, post};

use super::http::ControlState;
use super::{http, http_ci, http_lead, http_workers};

/// One path. `caps` lists every capability the method router serves (a
/// `GET`+`POST` path serves two); unauthenticated routes (`/health`, `GET
/// /pair`, `POST /v1/pair`) serve none.
pub struct Route {
    pub path: &'static str,
    pub caps: &'static [&'static str],
    pub build: fn() -> MethodRouter<ControlState>,
}

const fn route(
    path: &'static str,
    caps: &'static [&'static str],
    build: fn() -> MethodRouter<ControlState>,
) -> Route {
    Route { path, caps, build }
}

pub static ROUTES: &[Route] = &[
    route("/health", &[], || get(http::health)),
    // Unauthenticated static redeem page: the pairing code rides in the URL
    // fragment (never sent to the server), so this serves HTML only.
    route("/pair", &[], || get(http::pair_page)),
    route("/v1/pair", &[], || post(http::pair)),
    route("/v1/me", &["me"], || get(http::me)),
    route("/v1/fleet", &["fleet.list"], || get(http::fleet_list)),
    route("/v1/env/status", &["env.status"], || get(http::env_status)),
    route("/v1/placement/inspect", &["placement.inspect"], || {
        post(http::placement_inspect)
    }),
    route("/v1/hello", &["hello"], || get(http::hello)),
    route("/v1/actions", &["actions.list"], || get(http::actions_list)),
    route("/v1/actions/invoke", &["actions.invoke"], || {
        post(http::actions_invoke)
    }),
    route("/v1/auth/ws-ticket", &["auth.ws_ticket"], || {
        post(http::mint_ws_ticket)
    }),
    route("/v1/sessions", &["sessions.list", "sessions.open"], || {
        get(http::list_sessions).post(http::open_session)
    }),
    route("/v1/sessions/search", &["sessions.search"], || {
        get(http::search_sessions)
    }),
    route("/v1/launch/catalog", &["launch.catalog"], || {
        get(http::launch_catalog)
    }),
    route("/v1/launch/open", &["launch.open"], || {
        post(http::launch_open)
    }),
    route("/v1/sessions/fork", &["sessions.fork"], || {
        post(http::fork_session)
    }),
    route("/v1/sessions/{s}/snapshot", &["sessions.snapshot"], || {
        get(http::snapshot)
    }),
    route(
        "/v1/sessions/{s}/layout",
        &["sessions.layout", "sessions.layout_update"],
        || get(http::shared_layout).post(http::apply_shared_layout),
    ),
    route("/v1/sessions/{s}/model", &["session.model"], || {
        get(http::session_model)
    }),
    route(
        "/v1/sessions/{s}/layout/apply",
        &["session.apply_layout"],
        || post(http::apply_layout),
    ),
    route(
        "/v1/sessions/{s}/layout/subscribe",
        &["session.subscribe_layout"],
        || get(http::subscribe_layout),
    ),
    route("/v1/sessions/{s}/input", &["sessions.input"], || {
        post(http::send_input)
    }),
    route("/v1/sessions/{s}/resize", &["sessions.resize"], || {
        post(http::resize)
    }),
    route("/v1/sessions/{s}/wait", &["sessions.wait"], || {
        post(http::wait)
    }),
    route("/v1/sessions/{s}/split", &["sessions.split"], || {
        post(http::split)
    }),
    route("/v1/sessions/{s}/record", &["sessions.record"], || {
        post(http::record)
    }),
    route("/v1/sessions/{s}/detach", &["sessions.detach"], || {
        post(http::detach)
    }),
    route("/v1/sessions/{s}/attach", &["sessions.attach"], || {
        get(http::attach_ws)
    }),
    route("/v1/sessions/{s}", &["sessions.kill"], || {
        delete(http::kill)
    }),
    route("/v1/events", &["events.subscribe"], || get(http::events_ws)),
    route("/v1/events/sse", &["events.subscribe"], || {
        get(http::events_sse)
    }),
    route("/v1/views", &["views.subscribe"], || get(http::views_ws)),
    route("/v1/views/{topic}", &["views.get"], || get(http::view_get)),
    route("/v1/leases", &["leases.list"], || get(http::leases)),
    route(
        "/v1/worktrees",
        &["worktrees.list", "worktrees.create"],
        || get(http::list_worktrees).post(http::create_worktree),
    ),
    route("/v1/skills", &["skills.list"], || get(http::list_skills)),
    route("/v1/worktrees/open", &["worktrees.open"], || {
        post(http::open_worktree)
    }),
    route("/v1/worktrees/folder", &["folders.assign"], || {
        post(http::assign_worktree_folder)
    }),
    route(
        "/v1/worktrees/sandbox-profile",
        &["worktrees.sandbox_profile"],
        || get(http::worktree_sandbox_profile),
    ),
    route(
        "/v1/worktrees/sandbox-profile/set",
        &["worktrees.sandbox_profile_set"],
        || post(http::set_worktree_sandbox_profile),
    ),
    route("/v1/zones", &["zones.list"], || get(http::zone_list)),
    route("/v1/zones/assign", &["zones.assign"], || {
        post(http::zone_assign)
    }),
    route("/v1/editor/open", &["editor.open"], || {
        post(http::open_editor)
    }),
    route("/v1/worktrees/remove", &["worktrees.remove"], || {
        post(http::worktree_remove)
    }),
    route("/v1/worktrees/rename", &["worktrees.rename"], || {
        post(http::worktree_rename)
    }),
    route("/v1/sidebar/reorder", &["sidebar.reorder"], || {
        post(http::sidebar_reorder)
    }),
    route(
        "/v1/workspaces",
        &["workspaces.list", "workspaces.add"],
        || get(http::workspaces_list).post(http::workspace_add),
    ),
    route("/v1/workspaces/remove", &["workspaces.remove"], || {
        post(http::workspace_remove)
    }),
    route("/v1/bindings", &["bindings.list", "bindings.set"], || {
        get(http::bindings_list).post(http::bindings_set)
    }),
    route("/v1/connections/act", &["connections.act"], || {
        post(http::connections_act)
    }),
    route("/v1/pool/target", &["pool.target_adjust"], || {
        post(http::pool_target_adjust)
    }),
    route("/v1/notify/read", &["notify.mark_read"], || {
        post(http::notify_mark_read)
    }),
    route("/v1/notify/read-all", &["notify.mark_all_read"], || {
        post(http::notify_mark_all_read)
    }),
    route("/v1/git/sync", &["git.sync"], || post(http::git_sync)),
    route("/v1/git/diff", &["git.diff"], || get(http::git_diff)),
    route("/v1/git/unstage", &["git.unstage"], || {
        post(http::git_unstage)
    }),
    route("/v1/git/discard", &["git.discard"], || {
        post(http::git_discard)
    }),
    route("/v1/git/stage-lines", &["git.stage_lines"], || {
        post(http::git_stage_lines)
    }),
    route("/v1/search/query", &["search.query"], || {
        post(http::search_query)
    }),
    route("/v1/search/replace", &["search.replace"], || {
        post(http::search_replace)
    }),
    // --- agent orchestration (THE-57) ---------------------------------------
    route("/v1/issues", &["issues.list", "issues.create"], || {
        get(http::issues_list).post(http::issue_create)
    }),
    route("/v1/issues/{id}", &["issues.get", "issues.update"], || {
        get(http::issue_get).post(http::issue_update)
    }),
    route("/v1/issues/{id}/comment", &["issues.comment"], || {
        post(http::issue_comment)
    }),
    route(
        "/v1/dispatches",
        &["dispatches.list", "dispatches.put"],
        || get(http::dispatches_list).post(http::dispatch_put),
    ),
    route(
        "/v1/dispatches/{id}/status",
        &["dispatches.set_status"],
        || post(http::dispatch_set_status),
    ),
    route("/v1/dispatches/{id}/report", &["dispatches.report"], || {
        post(http::dispatch_report)
    }),
    route("/v1/dispatches/{id}/note", &["dispatches.note"], || {
        post(http::dispatch_note)
    }),
    route("/v1/preview/fetch", &["preview.fetch"], || {
        post(http::preview_fetch)
    }),
    route("/v1/git/status", &["git.status"], || get(http::git_status)),
    route("/v1/git/stage", &["git.stage"], || post(http::git_stage)),
    route("/v1/git/commit", &["git.commit"], || post(http::git_commit)),
    route("/v1/merge/list", &["merge.list"], || get(http::merge_list)),
    route("/v1/merge/add", &["merge.add"], || post(http::merge_add)),
    route("/v1/merge/clear", &["merge.clear"], || {
        post(http::merge_clear)
    }),
    route("/v1/pr/status", &["pr.status"], || get(http::pr_status)),
    route("/v1/pr_queue", &["pr_queue.list"], || {
        get(http::pr_queue_list)
    }),
    route("/v1/pr_queue/add", &["pr_queue.add"], || {
        post(http::pr_queue_add)
    }),
    route("/v1/pr_queue/refresh", &["pr_queue.refresh"], || {
        post(http::pr_queue_refresh)
    }),
    route("/v1/shares/start", &["shares.start"], || {
        post(http::shares_start)
    }),
    route("/v1/shares/stop", &["shares.stop"], || {
        post(http::shares_stop)
    }),
    route("/v1/forwards/add", &["forwards.add"], || {
        post(http::forwards_add)
    }),
    route("/v1/forwards/remove", &["forwards.remove"], || {
        post(http::forwards_remove)
    }),
    route("/v1/info", &["info.get"], || get(http::info_get)),
    route("/v1/ci/runs", &["ci.runs"], || get(http_ci::ci_runs)),
    route("/v1/ci/logs", &["ci.logs"], || get(http_ci::ci_logs)),
    route("/v1/ci/rerun", &["ci.rerun"], || post(http_ci::ci_rerun)),
    route("/v1/ci/cancel", &["ci.cancel"], || post(http_ci::ci_cancel)),
    route("/v1/ci/trigger", &["ci.trigger"], || {
        post(http_ci::ci_trigger)
    }),
    route("/v1/agent/sessions", &["agent.sessions"], || {
        get(http::agent_sessions)
    }),
    route("/v1/notify", &["notify.push"], || post(http::notify_push)),
    route("/v1/automations", &["automations.list"], || {
        get(http::automations_list)
    }),
    route("/v1/automations/test", &["automations.test"], || {
        post(http::automations_test)
    }),
    route("/v1/tools/run", &["tools.run"], || post(http::tools_run)),
    // Lead tool surface (THE-2172): every route is POST with a JSON body.
    route("/v1/overview", &["overview.get"], || {
        post(http_lead::overview_get)
    }),
    // b163 (THE-2214): producer arming, leases and inbox account state.
    route("/v1/producers/status", &["producers.status"], || {
        post(http_lead::producers_status)
    }),
    route("/v1/notifications/list", &["notifications.list"], || {
        post(http_lead::notifications_list)
    }),
    route("/v1/notifications/ack", &["notifications.ack"], || {
        post(http_lead::notifications_ack)
    }),
    route("/v1/automations/put", &["automations.put"], || {
        post(http_lead::automations_put)
    }),
    route("/v1/automations/rm", &["automations.rm"], || {
        post(http_lead::automations_rm)
    }),
    route("/v1/automations/enable", &["automations.enable"], || {
        post(http_lead::automations_enable)
    }),
    route("/v1/automations/runs", &["automations.runs"], || {
        post(http_lead::automations_runs)
    }),
    route("/v1/approvals/list", &["approvals.list"], || {
        post(http_lead::approvals_list)
    }),
    route("/v1/approvals/request", &["approvals.request"], || {
        post(http_lead::approvals_request)
    }),
    route("/v1/approvals/resolve", &["approvals.resolve"], || {
        post(http_lead::approvals_resolve)
    }),
    route("/v1/merge/drain", &["merge.drain"], || {
        post(http_lead::merge_drain)
    }),
    // THE-2197 automation kill switch.
    route("/v1/automations/pause", &["automations.pause"], || {
        post(http_lead::automations_pause)
    }),
    route("/v1/automations/resume", &["automations.resume"], || {
        post(http_lead::automations_resume)
    }),
    // b155 Lead spine.
    route("/v1/approvals/redeem", &["approvals.redeem"], || {
        post(http_lead::approvals_redeem)
    }),
    route("/v1/approvals/answer", &["approvals.answer"], || {
        post(http_lead::approvals_answer)
    }),
    route("/v1/automations/halt", &["automations.halt"], || {
        post(http_lead::automations_halt)
    }),
    // The Lead's lane start (THE-4051).
    route("/v1/agents/run", &["agents.run"], || {
        post(http_lead::agents_run)
    }),
    // Agent-only cloud workers (THE-2878): POST with a JSON body, like the
    // Lead surface.
    route("/v1/workers/spawn", &["workers.spawn"], || {
        post(http_workers::workers_spawn)
    }),
    route("/v1/workers/list", &["workers.list"], || {
        post(http_workers::workers_list)
    }),
    route("/v1/workers/status", &["workers.status"], || {
        post(http_workers::workers_status)
    }),
    route("/v1/workers/transcript", &["workers.transcript"], || {
        post(http_workers::workers_transcript)
    }),
    route("/v1/workers/send", &["workers.send"], || {
        post(http_workers::workers_send)
    }),
    route("/v1/workers/interrupt", &["workers.interrupt"], || {
        post(http_workers::workers_interrupt)
    }),
    route("/v1/workers/collect", &["workers.collect"], || {
        post(http_workers::workers_collect)
    }),
    route("/v1/workers/cancel", &["workers.cancel"], || {
        post(http_workers::workers_cancel)
    }),
    route("/v1/workers/approve", &["workers.approve"], || {
        post(http_workers::workers_approve)
    }),
    route(
        "/v1/mcp_proxy/profile_env",
        &["mcp_proxy.profile_env"],
        || post(http_lead::mcp_proxy_profile_env),
    ),
    route("/v1/mcp_proxy/status", &["mcp_proxy.status"], || {
        get(http::mcp_proxy_status)
    }),
    route("/v1/mcp_proxy/reload", &["mcp_proxy.reload"], || {
        post(http::mcp_proxy_reload)
    }),
    route("/v1/plugins/status", &["plugins.status"], || {
        get(http::plugins_status)
    }),
    route("/v1/calendar/events", &["calendar.events"], || {
        get(http::calendar_events)
    }),
    route("/v1/calendar/clocks", &["calendar.clocks"], || {
        get(http::calendar_clocks)
    }),
    route("/v1/pairings", &["pairings.list", "pairings.issue"], || {
        get(http::list_pairings).post(http::issue_pairing)
    }),
    route("/v1/pairings/{id}", &["pairings.revoke"], || {
        delete(http::revoke_pairing)
    }),
    route("/v1/pairings/{id}/approve", &["pairings.approve"], || {
        post(http::approve_pairing)
    }),
    route("/v1/daemon/shutdown", &["daemon.shutdown"], || {
        post(http::shutdown)
    }),
];

/// The generic client's spine (`thegn api call`): one `(capability id,
/// HTTP method, path template)` row per capability [`ROUTES`] serves, and the
/// routing rules over it. Both live in [`thegn_core::control_routes`] so
/// `thegn-client` shares them; `api_calls_mirror_routes` pins the table
/// against [`ROUTES`] so a new route without its row fails `just test`.
pub use thegn_core::control_routes::{API_CALLS, api_call_for, build_call, fill_path};

/// Published per-capability route metadata used by the idempotency adapter.
/// The flags are read from the reviewed TSV so route classification cannot
/// drift from the mutation contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RouteRow {
    pub capability: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub idempotent_by_key: bool,
    /// [`durable_idempotency`] for `capability`: the key is claimed in the
    /// durable table by the HTTP adapter.
    pub durable_idempotency: bool,
}

/// One [`RouteRow`] per [`API_CALLS`] row, in the same order, built once. The
/// idempotency adapter resolves EVERY request through this table, so the
/// catalog lookups behind the two flags must not be repeated per request.
fn route_rows() -> &'static [RouteRow] {
    static ROWS: std::sync::OnceLock<Vec<RouteRow>> = std::sync::OnceLock::new();
    ROWS.get_or_init(|| {
        API_CALLS
            .iter()
            .map(|&(capability, method, path)| RouteRow {
                capability,
                method,
                path,
                idempotent_by_key: idempotent_by_key(capability),
                durable_idempotency: durable_idempotency(capability),
            })
            .collect()
    })
}

#[cfg(test)]
pub(super) fn route_row_for_request(method: &str, path: &str) -> Option<RouteRow> {
    route_rows()
        .iter()
        .find(|row| row.method == method && path_matches(row.path, path))
        .copied()
}

/// Resolve the capability for a route Axum actually matched.
///
/// `template` is the router's `MatchedPath` (for example
/// `/v1/sessions/{s}/split`), not the raw request path. Resolving by the
/// router's own template classifies exactly the handler Axum selected: an
/// empty interior parameter (`POST /v1/sessions//split`, which matchit accepts
/// as an empty `{s}`) still takes the by-key path, while a path Axum did not
/// route (a trailing slash or a doubled literal segment) has no matched
/// template and never claims a key.
pub(super) fn route_row_for_template(method: &str, template: &str) -> Option<RouteRow> {
    route_rows()
        .iter()
        .find(|row| row.method == method && row.path == template)
        .copied()
}

#[cfg(test)]
fn path_matches(template: &str, path: &str) -> bool {
    let template = template.split('/').filter(|s| !s.is_empty());
    let path = path.split('/').filter(|s| !s.is_empty());
    let mut template = template.peekable();
    let mut path = path.peekable();
    loop {
        match (template.next(), path.next()) {
            (None, None) => return true,
            (Some(part), Some(_)) if part.starts_with('{') && part.ends_with('}') => continue,
            (Some(part), Some(value)) if part == value => continue,
            _ => return false,
        }
    }
}

/// The idempotency policy is intentionally read from the reviewed verb TSV;
/// the contract test below pins the route/capability projection to that file.
pub(super) fn idempotent_by_key(capability: &str) -> bool {
    thegn_core::capability::lookup(capability).is_some_and(|row| verb_idempotent_by_key(row.verb))
}

/// The idempotency boundary between the two key stores.
///
/// Main's in-memory, per-attachment cache ([`super::idempotency::InputIdempotency`],
/// keyed by pairing, session and key, ten-minute TTL) is authoritative for every
/// verb main already makes idempotent: today that is session input
/// (`sessions.input`, [`Verb::SendInput`](thegn_core::control::Verb::SendInput)),
/// which the input handler gates itself. The native client's durable
/// `control_idempotency` table (the [`super::idempotency_http`] middleware) is
/// used ONLY for the remaining `by-key` verbs in `test/mutating-verbs.tsv`,
/// the GUI's own mutations that main does not cover. A verb is never claimed in
/// both stores: a key that the middleware claimed durably would otherwise reach
/// the input handler already reserved and be refused or replayed twice.
const MAIN_IN_MEMORY_KEYED: &[thegn_core::control::Verb] = &[thegn_core::control::Verb::SendInput];

/// Whether `capability`'s `Idempotency-Key` is claimed in the durable
/// `control_idempotency` table. False for reads, unkeyed verbs, and verbs main's
/// in-memory store owns (see [`MAIN_IN_MEMORY_KEYED`]).
pub(super) fn durable_idempotency(capability: &str) -> bool {
    thegn_core::capability::lookup(capability).is_some_and(|row| {
        verb_idempotent_by_key(row.verb) && !MAIN_IN_MEMORY_KEYED.contains(&row.verb)
    })
}

/// Check an `Idempotency-Key` for `capability` before anything is sent, with
/// the rule of the store that will claim it: 16 to 64 characters for session
/// input, 22 to 32 for every other keyed capability.
///
/// # Errors
///
/// Returns a user-facing message when the capability is unknown, when it is not
/// keyed (the daemon would ignore the key, so a retry could run twice), or when
/// the key is malformed.
pub fn check_idempotency_key(capability: &str, key: &str) -> Result<(), String> {
    use thegn_core::idempotency::{KEY_MAX_LEN, KEY_MIN_LEN, valid_key};
    if thegn_core::capability::lookup(capability).is_none() {
        return Err(format!(
            "unknown capability {capability} — see `thegn api list`"
        ));
    }
    if !idempotent_by_key(capability) {
        return Err(format!(
            "{capability} does not accept an idempotency key; nothing was sent"
        ));
    }
    let (valid, min, max) = if durable_idempotency(capability) {
        (valid_key(key), KEY_MIN_LEN, KEY_MAX_LEN)
    } else {
        (
            super::idempotency::valid_key(key),
            super::idempotency::INPUT_KEY_MIN_LEN,
            super::idempotency::INPUT_KEY_MAX_LEN,
        )
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid idempotency key for {capability}: use {min} to {max} characters \
             from A-Z, a-z, 0-9, `_` and `-`; nothing was sent"
        ))
    }
}

/// [`idempotent_by_key`] by verb, for callers that have no capability name at
/// hand.
pub(crate) fn verb_idempotent_by_key(verb: thegn_core::control::Verb) -> bool {
    use std::collections::HashSet;
    use std::sync::OnceLock;
    use thegn_core::control::Verb;
    // Keyed by `Verb`, not by its `Debug` name: this runs behind every HTTP
    // capability check, and must not format a `String` to
    // answer. The TSV names are resolved against `Verb::ALL` once.
    static BY_KEY: OnceLock<HashSet<Verb>> = OnceLock::new();
    let by_key = BY_KEY.get_or_init(|| {
        let names: HashSet<&'static str> = include_str!("../../../../test/mutating-verbs.tsv")
            .lines()
            .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
            .filter_map(|line| {
                let mut columns = line.split('\t');
                let verb = columns.next()?;
                (columns.nth(3)? == "by-key").then_some(verb)
            })
            .collect();
        Verb::ALL
            .iter()
            .copied()
            .filter(|verb| names.contains(format!("{verb:?}").as_str()))
            .collect()
    });
    by_key.contains(&verb)
}

/// Every capability id the HTTP surface implements (duplicates collapsed).
pub fn implemented_caps() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = ROUTES.iter().flat_map(|r| r.caps.iter().copied()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::capability::{SURFACE_GAPS, Surface, coverage_problems, lookup, scope_of};
    use thegn_core::control::{Scope, ScopeSet};
    use thegn_core::control_error::ControlErrorCode;
    use thegn_core::control_wire::{FeedFilter, OBSERVER_KINDS};

    fn control_api_doc() -> String {
        let doc_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/superpowers/specs/control-api.md");
        std::fs::read_to_string(&doc_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", doc_path.display()))
    }

    fn doc_section<'a>(doc: &'a str, heading: &str) -> &'a str {
        doc.split(heading)
            .nth(1)
            .unwrap_or_else(|| panic!("control API docs have a {heading} section"))
            .split("\n## ")
            .next()
            .expect("section has a boundary")
    }

    fn backticked(text: &str) -> Vec<&str> {
        let mut values = Vec::new();
        let mut rest = text;
        while let Some((_, after_open)) = rest.split_once('`') {
            let Some((value, after_close)) = after_open.split_once('`') else {
                break;
            };
            values.push(value);
            rest = after_close;
        }
        values
    }

    #[test]
    fn control_api_doc_routes_match_registry() {
        let doc = control_api_doc();
        let routes_section = doc_section(&doc, "## Routes");

        let mut documented = std::collections::HashSet::new();
        let mut all_rows = std::collections::HashSet::new();
        for line in routes_section
            .lines()
            .filter(|line| line.trim_start().starts_with('|'))
        {
            let cells: Vec<_> = line.split('|').map(str::trim).collect();
            if cells.len() < 10 || !cells[1].starts_with('`') {
                continue;
            }
            let route = cells[1].trim_matches('`');
            let (method, path) = route
                .split_once(' ')
                .unwrap_or_else(|| panic!("route cell must contain method and path: {route}"));
            let cap_cell = cells[2].trim_matches('`');
            let scope = cells[3].trim_matches('`');
            let cap = if cap_cell == "—" { "" } else { cap_cell };
            let row = (method.to_owned(), path.to_owned(), cap.to_owned());
            assert!(
                all_rows.insert(row.clone()),
                "duplicate route row: {route} ({cap})"
            );

            if cells[8..].join("|").contains("**reserved**") {
                assert!(
                    ROUTES.iter().all(|registered| registered.path != path),
                    "reserved route {path} is present in ROUTES"
                );
                continue;
            }

            if !cap.is_empty() {
                let capability = lookup(cap)
                    .unwrap_or_else(|| panic!("documented capability {cap} is not in the catalog"));
                assert_eq!(
                    scope,
                    scope_of(capability).as_str(),
                    "wrong scope for {method} {path} ({cap})"
                );
                let stability = if capability.stub.is_some() {
                    "stub"
                } else if capability.deprecated.is_some() {
                    "deprecated"
                } else {
                    "stable"
                };
                assert_eq!(
                    cells[4].trim_matches('`'),
                    stability,
                    "wrong stability for {method} {path} ({cap})"
                );
                if let Some(replacement) = capability.deprecated {
                    assert!(
                        cells[8..].join("|").contains(&format!("use {replacement}")),
                        "deprecated capability {cap} must name its replacement in Notes"
                    );
                }
                let surfaces = capability
                    .surfaces()
                    .names()
                    .into_iter()
                    .filter(|surface| {
                        !SURFACE_GAPS.iter().any(|(gap_cap, gap_surface, _)| {
                            *gap_cap == cap && gap_surface.as_str() == *surface
                        })
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                assert_eq!(
                    cells[5],
                    format!("`{surfaces}`"),
                    "wrong surfaces for {method} {path} ({cap})"
                );
            } else {
                assert_eq!(cells[4], "—", "wrong stability for {method} {path}");
                assert_eq!(cells[5], "—", "wrong surfaces for {method} {path}");
            }
            assert!(
                documented.insert(row),
                "duplicate documented route: {route} ({cap})"
            );
        }

        let mut expected: std::collections::HashSet<(String, String, String)> = API_CALLS
            .iter()
            .map(|(cap, method, path)| {
                (
                    if *method == "WS" { "GET" } else { *method }.to_owned(),
                    (*path).to_owned(),
                    (*cap).to_owned(),
                )
            })
            .collect();
        expected.extend([(
            "GET".to_owned(),
            "/v1/events/sse".to_owned(),
            "events.subscribe".to_owned(),
        )]);
        expected.extend(
            ROUTES
                .iter()
                .filter(|route| route.caps.is_empty())
                .map(|route| {
                    let method = match route.path {
                        "/health" | "/pair" => "GET",
                        "/v1/pair" => "POST",
                        path => panic!("unexpected unauthenticated route: {path}"),
                    };
                    (method.to_owned(), route.path.to_owned(), String::new())
                }),
        );
        assert_eq!(
            documented, expected,
            "control-api.md Routes table does not match API_CALLS and open routes"
        );
    }

    #[test]
    fn control_api_doc_error_codes_match_taxonomy() {
        let doc = control_api_doc();
        let errors = doc_section(&doc, "## Error responses")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let vocabulary = errors
            .split_once("closed vocabulary")
            .expect("error response docs describe the closed vocabulary")
            .1
            .split_once(". Clients")
            .expect("error vocabulary ends before client guidance")
            .0;
        let documented = backticked(vocabulary);
        let expected: Vec<_> = ControlErrorCode::ALL
            .iter()
            .map(|code| code.as_str())
            .collect();
        assert_eq!(
            documented, expected,
            "documented error code vocabulary drifted"
        );
    }

    #[test]
    fn control_api_doc_scope_table_matches_lattice() {
        let doc = control_api_doc();
        let scopes = doc_section(&doc, "## Scopes");
        let mut documented = std::collections::HashSet::new();
        for line in scopes
            .lines()
            .filter(|line| line.trim_start().starts_with('|'))
        {
            let cells: Vec<_> = line.split('|').map(str::trim).collect();
            if cells.len() < 4 || !cells[1].starts_with('`') {
                continue;
            }
            let name = cells[1].trim_matches('`');
            assert!(documented.insert(name), "duplicate scope row {name}");
            if name == Scope::Read.as_str() {
                continue;
            }
            let allows_read = ScopeSet::parse(name).allows(Scope::Read);
            let grants_cell = cells[2];
            let says_implies_read = grants_cell.contains("implies read");
            let says_implies_everything = grants_cell.contains("implies everything");
            assert_eq!(
                says_implies_read || says_implies_everything,
                allows_read,
                "scope {name} implication wording does not match the scope lattice"
            );
        }
        let expected: std::collections::HashSet<_> = [
            Scope::Read,
            Scope::Write,
            Scope::Git,
            Scope::MergeAdd,
            Scope::Exec,
            Scope::Admin,
        ]
        .iter()
        .map(Scope::as_str)
        .collect();
        assert_eq!(documented, expected, "documented scope rows drifted");
    }

    #[test]
    fn control_api_doc_event_kinds_match_parser() {
        let doc = control_api_doc();
        let event_wire = doc_section(&doc, "## The event wire")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let accepted = event_wire
            .split_once("accepts only the bounded `kinds` vocabulary")
            .expect("event docs describe accepted subscription kinds")
            .1
            .split_once(" and an optional session id")
            .expect("event kind list ends before session filter guidance")
            .0;
        let documented = backticked(accepted);
        assert_eq!(documented.as_slice(), OBSERVER_KINDS);
        assert!(
            FeedFilter::parse(Some("snapshot"), None, false).is_err(),
            "pane snapshot kinds must be rejected by the generic subscription parser"
        );
    }

    #[test]
    fn control_api_doc_prose_routes_are_registered() {
        let doc = control_api_doc();
        let routes_section = doc_section(&doc, "## Routes");
        let reserved: std::collections::HashSet<_> = routes_section
            .lines()
            .filter(|line| line.contains("**reserved**"))
            .filter_map(|line| {
                let cells: Vec<_> = line.split('|').map(str::trim).collect();
                cells.get(1).map(|route| route.trim_matches('`'))
            })
            .filter_map(|route| route.split_once(' ').map(|(_, path)| path))
            .collect();
        let prose = doc.replace(routes_section, "");
        for mention in backticked(&prose) {
            let path = if let Some((method, path)) = mention.split_once(' ') {
                if method.is_empty() || !method.bytes().all(|byte| byte.is_ascii_uppercase()) {
                    continue;
                }
                path.split_whitespace()
                    .next()
                    .expect("route method mention has a path")
            } else if mention.starts_with("/v1/") {
                mention
            } else {
                continue;
            };
            assert!(
                ROUTES.iter().any(|route| route.path == path) || reserved.contains(path),
                "prose route mention {mention} is neither registered nor reserved"
            );
        }
    }

    #[test]
    fn routes_cover_catalog() {
        let problems = coverage_problems(Surface::Http, &implemented_caps());
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn api_calls_mirror_routes() {
        // Same capability set, and every row's path is a real routed path
        // that lists that capability.
        let mut table: Vec<&str> = API_CALLS.iter().map(|(c, _, _)| *c).collect();
        table.sort_unstable();
        assert_eq!(table, implemented_caps(), "API_CALLS ⇔ ROUTES drifted");
        for (cap, method, path) in API_CALLS {
            let route = ROUTES
                .iter()
                .find(|r| r.path == *path)
                .unwrap_or_else(|| panic!("{cap}: no route at {path}"));
            assert!(route.caps.contains(cap), "{path} does not serve {cap}");
            assert!(
                matches!(*method, "GET" | "POST" | "DELETE" | "WS"),
                "{cap}: bad method {method}"
            );
        }
        // Multi-cap paths map each cap to a distinct method.
        for r in ROUTES.iter().filter(|r| r.caps.len() > 1) {
            let methods: std::collections::HashSet<&str> = API_CALLS
                .iter()
                .filter(|(_, _, p)| *p == r.path)
                .map(|(_, m, _)| *m)
                .collect();
            assert_eq!(methods.len(), r.caps.len(), "{}", r.path);
        }
    }

    #[test]
    fn idempotency_route_flags_match_mutating_verb_tsv() {
        let tsv = include_str!("../../../../test/mutating-verbs.tsv");
        let classifications: std::collections::HashMap<&str, &str> = tsv
            .lines()
            .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
            .filter_map(|line| {
                let mut columns = line.split('\t');
                Some((columns.next()?, columns.nth(3)?))
            })
            .collect();
        for row in API_CALLS {
            let capability = thegn_core::capability::lookup(row.0)
                .unwrap_or_else(|| panic!("{} has no capability row", row.0));
            let verb = format!("{:?}", capability.verb);
            // The TSV holds one row per verb behind a non-GET route (the
            // proto contract test pins that); a GET or WS read has none and
            // is never replayed by key.
            if matches!(row.1, "GET" | "WS") {
                assert!(
                    !idempotent_by_key(row.0),
                    "{} ({verb}) is a read but flagged by-key",
                    row.0
                );
                continue;
            }
            let classification = classifications
                .get(verb.as_str())
                .unwrap_or_else(|| panic!("{verb} has no mutating-verbs.tsv row"));
            assert_eq!(
                idempotent_by_key(row.0),
                *classification == "by-key",
                "{} ({verb}) route flag drifted from TSV",
                row.0
            );
        }
    }

    #[test]
    fn route_resolution_and_idempotency_flags_do_not_allocate_per_request() {
        use crate::bridge::test_alloc::measure;
        // The idempotency adapter resolves every HTTP request here, and the
        // verb question runs per capability check. Warm the one-time tables, then the
        // steady state must be allocation-free: no `Debug`-formatted verb name
        // per lookup.
        let warm = route_row_for_request("POST", "/v1/sessions/s-1/input");
        assert!(verb_idempotent_by_key(thegn_core::control::Verb::SendInput));
        let (rows, counts) = measure(|| {
            [
                route_row_for_request("POST", "/v1/sessions/s-1/input"),
                route_row_for_request("GET", "/v1/git/status"),
                route_row_for_request("POST", "/v1/worktrees"),
                route_row_for_request("GET", "/v1/nope"),
            ]
        });
        assert_eq!(counts.requested_bytes, 0, "route resolution allocated");
        assert_eq!(rows[0], warm);
        assert_eq!(rows[3], None);
        let (flags, counts) = measure(|| {
            (
                verb_idempotent_by_key(thegn_core::control::Verb::SendInput),
                idempotent_by_key("worktrees.create"),
                durable_idempotency("sessions.input"),
                durable_idempotency("git.status"),
            )
        });
        assert_eq!(counts.requested_bytes, 0, "idempotency flags allocated");
        assert_eq!(flags, (true, true, false, false));
    }

    #[test]
    fn cached_route_rows_match_the_per_capability_idempotency_policy() {
        // The cached table must answer exactly what the uncached policy
        // functions answer, row for row and in `API_CALLS` order.
        assert_eq!(route_rows().len(), API_CALLS.len());
        for (row, (capability, method, path)) in route_rows().iter().zip(API_CALLS) {
            assert_eq!(
                (row.capability, row.method, row.path),
                (*capability, *method, *path)
            );
            assert_eq!(row.idempotent_by_key, idempotent_by_key(capability));
            assert_eq!(row.durable_idempotency, durable_idempotency(capability));
            assert!(
                !row.durable_idempotency || row.idempotent_by_key,
                "{capability}: durable implies by-key"
            );
        }
        // The verb set is the TSV's `by-key` rows, resolved by name.
        let by_key: std::collections::HashSet<&str> =
            include_str!("../../../../test/mutating-verbs.tsv")
                .lines()
                .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
                .filter_map(|line| {
                    let mut columns = line.split('\t');
                    let verb = columns.next()?;
                    (columns.nth(3)? == "by-key").then_some(verb)
                })
                .collect();
        let mut resolved = 0;
        for verb in thegn_core::control::Verb::ALL {
            let expected = by_key.contains(format!("{verb:?}").as_str());
            assert_eq!(verb_idempotent_by_key(*verb), expected, "{verb:?}");
            resolved += usize::from(expected);
        }
        assert_eq!(resolved, by_key.len(), "a by-key TSV row names no Verb");
    }

    #[test]
    fn each_keyed_verb_uses_exactly_one_idempotency_store() {
        // Session input is main's: keyed, but never claimed durably.
        assert!(idempotent_by_key("sessions.input"));
        assert!(!durable_idempotency("sessions.input"));
        // A GUI-only mutation main does not cover goes to the durable table.
        assert!(idempotent_by_key("worktrees.create"));
        assert!(durable_idempotency("worktrees.create"));
        // A read is in neither store.
        assert!(!durable_idempotency("git.status"));
    }

    #[test]
    fn idempotency_keys_are_checked_with_the_rule_of_the_store_that_claims_them() {
        let key = |len: usize| "k".repeat(len);
        for (capability, min, max) in [("worktrees.create", 22, 32), ("sessions.input", 16, 64)] {
            for (len, ok) in [(min - 1, false), (min, true), (max, true), (max + 1, false)] {
                let checked = check_idempotency_key(capability, &key(len));
                assert_eq!(checked.is_ok(), ok, "{capability} {len}: {checked:?}");
            }
            let error = check_idempotency_key(capability, &"k!".repeat(12)).unwrap_err();
            assert!(error.contains(capability), "{error}");
            assert!(error.contains(&format!("{min} to {max}")), "{error}");
        }
        // Reads and mutations with other retry semantics are refused by name.
        for capability in ["worktrees.list", "agents.run"] {
            let error = check_idempotency_key(capability, &key(22)).unwrap_err();
            assert!(error.contains(capability), "{error}");
            assert!(error.contains("does not accept"), "{error}");
        }
        let error = check_idempotency_key("nope.nope", &key(22)).unwrap_err();
        assert!(error.contains("unknown capability nope.nope"), "{error}");
    }

    #[test]
    fn every_route_resolves_to_its_own_capability_for_the_idempotency_adapter() {
        // The adapter resolves a request by the router's `MatchedPath`
        // template. Every published template must resolve to exactly itself.
        for (capability, method, template) in API_CALLS {
            let resolved = route_row_for_template(method, template)
                .unwrap_or_else(|| panic!("{method} {template} resolves to no capability"));
            assert_eq!(
                (resolved.capability, resolved.path),
                (*capability, *template),
                "{method} {template} was claimed by another route"
            );
        }
    }

    #[test]
    fn idempotency_adapter_resolves_only_registered_templates() {
        // The adapter looks up the router's `MatchedPath` template, never a
        // raw request path. A concrete path (including one with an empty
        // interior parameter that the router accepts) is not a template, and
        // an unserved path has no matched template at all.
        for (method, value) in [
            ("POST", "/v1/worktrees/"),
            ("POST", "//v1/worktrees"),
            ("POST", "/v1//worktrees"),
            ("POST", "v1/worktrees"),
            ("POST", "/v1/sessions/s-1/split"),
            ("POST", "/v1/sessions//split"),
            ("POST", "/v1/issues//comment"),
        ] {
            assert_eq!(
                route_row_for_template(method, value),
                None,
                "{method} {value} is not a registered template"
            );
        }
        let row = route_row_for_template("POST", "/v1/worktrees").unwrap();
        assert_eq!(row.capability, "worktrees.create");
        let row = route_row_for_template("POST", "/v1/sessions/{s}/split").unwrap();
        assert_eq!(row.capability, "sessions.split");
        let row = route_row_for_template("POST", "/v1/issues/{id}/comment").unwrap();
        assert_eq!(row.capability, "issues.comment");
        assert_eq!(
            route_row_for_template("GET", "/v1/sessions/{s}/split"),
            None
        );
    }

    #[test]
    fn build_call_fills_path_and_routes_params() {
        // GET: path placeholder consumed, leftover params → query string.
        let params = serde_json::json!({"worktree": "/w"})
            .as_object()
            .cloned()
            .unwrap();
        let (method, path, body) = build_call("git.status", params).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/v1/git/status?worktree=%2Fw");
        assert!(body.is_none());
        // POST: params become the JSON body.
        let params = serde_json::json!({"worktree": "/w", "message": "hi"})
            .as_object()
            .cloned()
            .unwrap();
        let (method, path, body) = build_call("git.commit", params).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/git/commit");
        assert_eq!(body.unwrap()["message"], "hi");
        // Path placeholder filled + consumed.
        let params = serde_json::json!({"s": "abc", "b64": "AA=="})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, body) = build_call("sessions.input", params).unwrap();
        assert_eq!(path, "/v1/sessions/abc/input");
        assert_eq!(body.unwrap()["b64"], "AA==");
    }

    #[test]
    fn issue_write_calls_put_account_in_query_and_keep_payload_in_body() {
        for (cap, params, expected_path, expected_body) in [
            (
                "issues.comment",
                serde_json::json!({
                    "id": "linear:THE-1",
                    "account": "a",
                    "repo": "/r",
                    "body": "x"
                }),
                "/v1/issues/linear%3ATHE-1/comment?account=a&repo=%2Fr",
                serde_json::json!({ "body": "x" }),
            ),
            (
                "issues.update",
                serde_json::json!({
                    "id": "linear:THE-1",
                    "account": "a",
                    "repo": "/r",
                    "title": "x"
                }),
                "/v1/issues/linear%3ATHE-1?account=a&repo=%2Fr",
                serde_json::json!({ "title": "x" }),
            ),
        ] {
            let params = serde_json::from_value(params).unwrap();
            let (method, path, body) = build_call(cap, params).unwrap();
            assert_eq!(method, "POST");
            assert_eq!(path, expected_path);
            assert_eq!(body, Some(expected_body));
        }
    }

    #[test]
    fn build_call_encodes_path_components_and_query_names_and_values() {
        let params = serde_json::json!({
            "s": "client/with?delimiters#and%escapes",
        })
        .as_object()
        .cloned()
        .unwrap();
        let (_, path, _) = build_call("sessions.snapshot", params).unwrap();
        assert_eq!(
            path,
            "/v1/sessions/client%2Fwith%3Fdelimiters%23and%25escapes/snapshot"
        );

        let params = serde_json::json!({"s": r"client\with"})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, _) = build_call("sessions.snapshot", params).unwrap();
        assert_eq!(path, "/v1/sessions/client%5Cwith/snapshot");

        let params = serde_json::json!({
            "work tree&name": "a/b?c#d% e客户",
            "array": ["x", "y"],
        })
        .as_object()
        .cloned()
        .unwrap();
        let (_, path, _) = build_call("git.status", params).unwrap();
        assert_eq!(
            path,
            "/v1/git/status?array=%5B%22x%22%2C%22y%22%5D&work%20tree%26name=a%2Fb%3Fc%23d%25%20e%E5%AE%A2%E6%88%B7"
        );

        let params = serde_json::json!({"optional": ""})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, _) = build_call("git.status", params).unwrap();
        assert_eq!(path, "/v1/git/status?optional=");
    }

    #[test]
    fn build_call_sends_a_panel_view_topic_as_one_path_segment() {
        for (topic, segment) in [
            ("panel:/repo/wt", "panel%3A%2Frepo%2Fwt"),
            ("panel:%2Frepo%2Fwt", "panel%3A%252Frepo%252Fwt"),
        ] {
            let params = serde_json::json!({ "topic": topic })
                .as_object()
                .cloned()
                .unwrap();
            let (_, path, _) = build_call("views.get", params).unwrap();
            assert_eq!(path, format!("/v1/views/{segment}"));
        }
    }

    #[test]
    fn build_call_rejects_empty_and_exact_dot_path_components() {
        for value in ["", ".", ".."] {
            let params = serde_json::json!({"s": value})
                .as_object()
                .cloned()
                .unwrap();
            let error = build_call("sessions.snapshot", params).unwrap_err();
            assert!(error.contains("path parameter"), "{value:?}: {error}");
        }

        let params = serde_json::json!({"s": "../other"})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, _) = build_call("sessions.snapshot", params).unwrap();
        assert_eq!(path, "/v1/sessions/..%2Fother/snapshot");

        for (value, encoded) in [("%2E", "%252E"), ("%2E%2E", "%252E%252E")] {
            let params = serde_json::json!({"s": value})
                .as_object()
                .cloned()
                .unwrap();
            let (_, path, _) = build_call("sessions.snapshot", params).unwrap();
            assert_eq!(path, format!("/v1/sessions/{encoded}/snapshot"));
        }
    }

    #[test]
    fn build_call_rejects_null_and_structured_path_components() {
        // A JSON null must not become a literal `null` segment that targets a
        // session (or issue, pairing…) actually named "null"; arrays and
        // objects are not identifiers either.
        for value in [
            serde_json::Value::Null,
            serde_json::json!(["a"]),
            serde_json::json!({"a": 1}),
        ] {
            let mut params = serde_json::Map::new();
            params.insert("s".into(), value.clone());
            let error = build_call("sessions.kill", params).unwrap_err();
            assert!(error.contains("path parameter"), "{value}: {error}");
        }
        // Scalars keep working: numbers fill `{id}` for dispatches.
        let params = serde_json::json!({"id": 7, "status": "done"})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, _) = build_call("dispatches.set_status", params).unwrap();
        assert_eq!(path, "/v1/dispatches/7/status");
    }

    #[test]
    fn build_call_omits_null_query_values() {
        // JSON null means "absent": it must not ride as the text `null`,
        // which a typed `Option<…>` query field would read as a real value
        // (`worktree=null`) or fail to parse (`limit=null`).
        let params = serde_json::json!({"worktree": "/w", "limit": null})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, _) = build_call("git.status", params).unwrap();
        assert_eq!(path, "/v1/git/status?worktree=%2Fw");

        let params = serde_json::json!({"limit": null})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, _) = build_call("git.status", params).unwrap();
        assert_eq!(path, "/v1/git/status");

        // Declared query fields on POST routes follow the same rule.
        let params =
            serde_json::json!({"id": "linear:THE-1", "account": null, "repo": "/r", "body": "x"})
                .as_object()
                .cloned()
                .unwrap();
        let (_, path, body) = build_call("issues.comment", params).unwrap();
        assert_eq!(path, "/v1/issues/linear%3ATHE-1/comment?repo=%2Fr");
        assert_eq!(body, Some(serde_json::json!({"body": "x"})));
    }

    #[test]
    fn build_call_preserves_unknown_null_query_fields_on_strict_routes() {
        let params = serde_json::json!({"team": null})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, _) = build_call("zones.list", params).unwrap();
        assert_eq!(path, "/v1/zones?team=null");

        let params = serde_json::json!({"repo": null})
            .as_object()
            .cloned()
            .unwrap();
        let (_, path, _) = build_call("zones.list", params).unwrap();
        assert_eq!(path, "/v1/zones");

        // issues.list validates its filters before routing and fails closed.
        let params = serde_json::json!({"cycle": null})
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(
            build_call("issues.list", params).unwrap_err(),
            "unknown issues.list filter `cycle`"
        );
        // `team` is a known filter now; a null value is still refused.
        let params = serde_json::json!({"team": null})
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(
            build_call("issues.list", params).unwrap_err(),
            "issues.list filter `team` must be a string"
        );
    }

    #[test]
    fn build_call_rejects_unknown_streaming_and_missing_placeholder() {
        assert_eq!(
            build_call("browser.drive", Default::default()).unwrap_err(),
            "unknown capability browser.drive — see `thegn api list`"
        );
        assert!(
            build_call("nope.nope", Default::default())
                .unwrap_err()
                .contains("unknown")
        );
        // A streaming (WS) capability is not generically callable.
        assert!(
            build_call("sessions.attach", Default::default())
                .unwrap_err()
                .contains("streaming")
        );
        // Missing path placeholder names the key.
        let err = build_call("sessions.snapshot", Default::default()).unwrap_err();
        assert!(err.contains("path parameter"), "{err}");
    }

    #[test]
    fn issues_list_build_call_rejects_unknown_and_mistyped_filters() {
        for params in [
            serde_json::json!({"unknown": "value"}),
            serde_json::json!({"cursor": false}),
            serde_json::json!({"limit": "abc"}),
            serde_json::json!({"cursor": ""}),
            serde_json::json!({"state": "todo", "status": "backlog"}),
        ] {
            assert!(build_call("issues.list", params.as_object().unwrap().clone()).is_err());
        }
    }

    #[test]
    fn issues_list_build_call_maps_state_and_preserves_team_and_label_filters() {
        let params = serde_json::json!({
            "state": "backlog,todo",
            "limit": 2000,
            "team": "THE",
            "label": "Dogfood,triage"
        })
        .as_object()
        .unwrap()
        .clone();
        let (method, path, body) = build_call("issues.list", params).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(
            path,
            "/v1/issues?label=Dogfood%2Ctriage&limit=2000&status=backlog%2Ctodo&team=THE"
        );
        assert!(body.is_none());
    }

    #[test]
    fn paths_are_unique_and_versioned() {
        let mut seen = std::collections::HashSet::new();
        for r in ROUTES {
            assert!(seen.insert(r.path), "duplicate path {}", r.path);
            assert!(
                r.path == "/health" || r.path == "/pair" || r.path.starts_with("/v1/"),
                "{} is not under /v1",
                r.path
            );
        }
        // Unauthenticated routes are exactly the three the http module doc
        // names: the health probe, the static pairing-redeem page, and the
        // pairing-code redeem endpoint (the code IS the credential there).
        let open: Vec<&str> = ROUTES
            .iter()
            .filter(|r| r.caps.is_empty())
            .map(|r| r.path)
            .collect();
        assert_eq!(open, ["/health", "/pair", "/v1/pair"]);
    }
}
