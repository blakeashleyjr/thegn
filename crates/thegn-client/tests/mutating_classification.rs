//! The client decides locally whether a timed-out request is a mutation
//! (`OutcomeUnknown`) or a read (plain timeout). That decision must follow the
//! daemon's own policy, not a hand-kept list: every callable route is checked
//! against the capability catalog's required scope.

use thegn_client::is_mutating_request;
use thegn_proto::capability::CATALOG;
use thegn_proto::control::{Scope, required_scope};
use thegn_svc::control::routes::API_CALLS;

/// Fill a route template's `{placeholders}` with a plausible value.
fn concrete(template: &str) -> String {
    let mut out = String::new();
    let mut in_placeholder = false;
    for c in template.chars() {
        match c {
            '{' => {
                in_placeholder = true;
                out.push('x');
            }
            '}' => in_placeholder = false,
            _ if in_placeholder => {}
            _ => out.push(c),
        }
    }
    out
}

#[test]
fn the_client_classification_matches_the_required_scope_of_every_route() {
    let mut checked = 0;
    for (id, method, template) in API_CALLS {
        if *method == "WS" {
            continue;
        }
        let row = CATALOG
            .iter()
            .find(|c| c.id.0 == *id)
            .unwrap_or_else(|| panic!("API_CALLS row {id} has no catalog row"));
        // A GET never changes state, whatever scope it needs (`pairings.list`
        // is admin-only); a non-GET changes state unless the daemon's policy
        // makes it a read-scoped POST.
        let mutating = *method != "GET" && required_scope(row.verb) != Scope::Read;
        assert_eq!(
            is_mutating_request(method, &concrete(template)),
            mutating,
            "{id} ({method} {template}): the client's mutation test disagrees with the daemon's \
             required scope; a read that times out must stay a plain timeout, a mutation must \
             be OutcomeUnknown"
        );
        checked += 1;
    }
    assert!(
        checked > 80,
        "the route table shrank unexpectedly: {checked}"
    );
}

#[test]
fn a_get_is_never_a_mutation_and_a_query_string_does_not_change_the_verdict() {
    assert!(!is_mutating_request("GET", "/v1/git/status?worktree=x"));
    assert!(is_mutating_request("POST", "/v1/git/stage?trace=1"));
    assert!(!is_mutating_request("POST", "/v1/search/query?x=1"));
}
