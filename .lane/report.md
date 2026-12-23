Verdict: partial

## Changes

- `crates/thegn-host/src/daemon/lead_caps/approvals.rs`: lane approval requests now use the uniquely matching dispatch worktree after checking its current HEAD. Approval lists accept worktree filters and apply them before the cap. Device answer resolution rechecks current pending state, allowed worktrees, and trusted description before mutation.
- `crates/thegn-core/src/approval_request.rs`, `lead_bar.rs`, `overview.rs`: added the trusted description to pending approval data, updated its existing struct literals, and added schema derives for the answer wire type and decision.
- `crates/thegn-core/src/device_policy.rs`: marked `with_approvals` as `#[must_use]`.
- `crates/thegn-host/src/daemon/service.rs`, `crates/thegn-svc/src/control/mod.rs`: passed the authenticated device allowlist to daemon answer resolution.
- `crates/thegn-svc/src/control/http.rs`, `http_lead.rs`: recognized approval answers as deferred-audit device targets; validate typed device list limits, send the allowlist to the daemon, expose trusted descriptions, and authenticate/check scope before strict answer decoding.
- `crates/thegn-svc/src/control/tests.rs`: updated the existing device approval acceptance tests to send the bound Iroh peer identity, use the recognized `phone-nonce` redeem fixture, pin the authenticated pairing id, and assert refusal does not emit an `ok` record. Updated the route sweep's answer fixture.
- `crates/thegn-svc/src/control/route_types.rs`, `crates/thegn-svc/tests/control_schema.rs`, `docs/api/control-v1.json`, `docs/superpowers/specs/control-api.md`: registered the answer schema and corrected the sorted route row and catalog summary.
- `test/mutating-verbs.tsv`, `test/verb-handle-exemptions.tsv`: added the mutation semantics and device-only handle exemption.
- `docs/help/mobile-access.md`, `openspec/changes/device-approvals-answer/proposal.md`, `tasks.md`: describe stored worktree and trusted description semantics, remove the worktree-binding non-goal, and track the companion app biometric gate as outstanding work.
- `.lane/commit-msg.txt`: replaced the deleted prior message with a fix-pass commit message.

## Tests

- `device_approvals_list_is_filtered`: existing test now uses bound device transport for device listing and the ordinary transport for the ordinary token.
- `device_answer_outside_allowlist_is_403`: existing test now uses bound transport and asserts the refused notification has no success audit.
- `approvals_redeem_still_requires_signed_inbox`: existing test now uses bound device transport and the recognized `phone-nonce` fake value.
- `device_answer_is_audited`: existing test now uses bound transport, pins `device:<pairing_id>`, checks one success audit, and checks a read-only device is refused.
- `device_token_route_sweep_allows_exactly_the_policy`: existing test now supplies a valid answer body fixture.

No test or build command was run, per the lane restriction. `git diff --check` reported no whitespace errors.

The requested ratchet command completed and printed `ratchets-done`, but it also emitted numerous `ERROR` lines from pre-existing unrelated ratchet drift (ignored-result, db-open, and stale allowlist entries across the repository). The lint-ratchet requirement is therefore not satisfied; no unrelated allowlists were changed.

## Remaining work and uncertainties

- `crates/thegn-host/src/cmd/pair.rs`: the `pair phone` path still emits HTTP `PairingUrl` values although redemption requires a bound Iroh endpoint. The direct/relay invitation conversion and command-level persisted-policy/redemption regression are not implemented. The matching CLI/help invocation is also not documented. This is a material remaining acceptance gap.
- `crates/thegn-svc/src/control/http_lead.rs` and `crates/thegn-host/src/daemon/lead_caps/approvals.rs`: the HTTP answer handler still uses a list response for preflight. A real out-of-allowlist row filtered by the daemon can therefore produce 404 instead of the required 403. The daemon answer's exact lookup still uses the 500-row pending helper, so a target behind more than 500 unrelated rows can be hidden. No regressions for these cases or for the list cap/malformed limits were added.
- `crates/thegn-svc/src/control/tests.rs`: no forged-worktree/list-omission test, forged-reason/unverified-description test, >500-row test, or pending-between-list-and-answer test was added. The existing tests were corrected, but they do not cover all requested regressions.
- The `ApprovalsAnswer` schema snapshot in `docs/api/control-v1.json` was edited by hand because schema generation requires the forbidden test command. Its exact match to the current `schemars` output is unverified.
- No compile or test run was allowed. In particular, the changed `pending_with_ttl` and `answer_in` signatures and all answer API call sites were source-searched, but their type correctness is unverified by the compiler.

## Deliberately not completed

- The direct/relay phone invitation conversion and command-level coverage were left incomplete because the current `pair phone` command has no endpoint/address inputs needed by the existing direct invitation machinery.
- The companion app biometric implementation remains outside this Rust worktree; its two reply-setting regression states are recorded as open delivery work.
- Remote merge gates and OpenSpec validation were not run because the lane forbids build/test commands and no remote validation was requested in this fix pass.
