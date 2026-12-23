Verdict: implementation-ready

## Changes

- `crates/thegn-proto/src/control.rs`: added `ApprovalsAnswer` to the verb enum, all-verbs list, Write scope table, and serde round-trip list.
- `crates/thegn-proto/src/capability.rs`: registered `approvals.answer` on HTTP and CLI only and pinned its Write scope.
- `crates/thegn-core/src/device_policy.rs`: added the approval capability extension and made the new verb capability-only; added policy and target-fence tests.
- `crates/thegn-core/src/approval_request.rs`: added the shared 500-row ceiling, strict answer DTO, and strict-body test.
- `crates/thegn-core/src/lead_confine.rs`: refused the new answer verb for Lead-confined callers and added it to refusal coverage.
- `crates/thegn-core/src/mcp/state.rs`: asserted that `approvals.answer` is never listed or callable as an MCP tool.
- `crates/thegn-svc/src/control/mod.rs`: added the `approvals_answer` API method with the authenticated approver as a separate argument.
- `crates/thegn-svc/src/control/http.rs`: added the device-policy refusal audit helper.
- `crates/thegn-svc/src/control/http_lead.rs`: filtered device approval lists, added the device-only answer handler, rechecked the selected request's worktree, and tested filtering with trailing slashes and limit truncation.
- `crates/thegn-svc/src/control/routes.rs`: registered `POST /v1/approvals/answer` and its API call row.
- `crates/thegn-svc/src/control/route_types.rs`: described the answer request and response.
- `crates/thegn-svc/src/control/tests.rs`: added `device_approvals_list_is_filtered`, `device_answer_outside_allowlist_is_403`, `device_answer_is_audited`, and `approvals_redeem_still_requires_signed_inbox`; extended `b155_spine_verbs_scope_and_lead_rows` for the new Write capability and Lead refusal.
- `crates/thegn-host/src/daemon/lead_caps/approvals.rs`: resolves exactly the named unread request, records `device:<pairing_id>`, retires request rows and nonces through the existing resolve path, and adds `answer_resolves_the_named_row_with_device_approver`, `answer_unknown_or_answered_id_is_none`, and `answer_reject_revokes_and_voids_nonces`.
- `crates/thegn-host/src/daemon/service.rs`: forwards the new API method to the approval handler.
- `crates/thegn-host/src/cmd/pair.rs`: added `pair phone --worktree … [--approvals]`, shared pairing URL output, and `phone_approvals_flag_adds_answer_caps`.
- `docs/api/control-v1.json` and `docs/superpowers/specs/control-api.md`: recorded the new route.
- `docs/help/mobile-access.md`: documented app pairing, allowlist-only approval access, client biometric gating, device approver attribution, and the requester-supplied worktree trust boundary.
- `openspec/changes/device-approvals-answer/{proposal.md,tasks.md,specs/control-plane/spec.md}`: specified the behavior and scenarios.
- `delivery/index.json` and `delivery/issues.json`: registered the active OpenSpec change and THE-3194 mapping.

## Tests added

- `answer_body_is_strict`: rejects unknown `approver`/`issue_id` fields and a missing decision.
- `with_approvals_adds_list_and_answer_only`: verifies exactly eight policy capabilities, no redeem/resolve, and catalog entries for each capability.
- `answer_outside_allowlist_is_refused_by_check_target`: permits a trailing-slash equivalent allowlisted path and refuses a different worktree.
- `filter_approvals_for_device_filters_trailing_slashes_before_limit`: hides approval history, normalizes trailing slashes, and applies the requested limit after filtering.
- `phone_approvals_flag_adds_answer_caps`: checks the phone policy generated for the approvals flag.
- `answer_resolves_the_named_row_with_device_approver`: proves a selected notification resolves with `device:p1` attribution and is no longer pending.
- `answer_unknown_or_answered_id_is_none`: proves unknown and already answered ids do not resolve.
- `answer_reject_revokes_and_voids_nonces`: proves a reject revokes the approval and retires a push nonce.
- `device_approvals_list_is_filtered`: proves a device sees only its allowed pending row and no history, while an ordinary write token keeps the full reply.
- `device_answer_outside_allowlist_is_403`: proves an existing out-of-allowlist request is refused and audited as `device_policy`; also covers unknown ids, missing answer capability, and a non-device token.
- `device_answer_is_audited`: proves an allowed answer returns 200, is audited as `ok` against `notification:9`, and reaches the API with device attribution.
- `approvals_redeem_still_requires_signed_inbox`: proves a device policy that explicitly names redeem still receives 412 and does not invoke the API.
- `b155_spine_verbs_scope_and_lead_rows` (extended): verifies the route/capability scope and that Lead-confined callers are refused.

No Rust tests, builds, or compiler commands were run, as required by the lane brief.

## Validation and limits

- `git diff --check` passed.
- The required ratchet command completed with `ratchets-done` but emitted many `ERROR` lines from existing repository state, including ignored-result findings in unrelated crates, stale entries in `test/*-ratchet.txt`, and the pre-existing stale `cmd/pair.rs` entry in `test/cli-direct-connect-ratchet.txt`. No allowlist was widened or ratchet file changed.
- `python3 scripts/delivery_state.py validate` still reports repository-wide baseline errors: pre-existing delivery index ordering and unindexed active changes, archive-window/project reconciliation issues, and unrelated issue inventory ordering. The new change was sorted into the index and issue inventory; the validator did not report THE-3194 as an error.
- The list and answer lookup are bounded by `MAX_LIST_LIMIT = 500`; a pending row beyond that window is reported as unknown.
- Request worktree is requester-supplied free text. The app help and OpenSpec call out that the trusted approval description must be reviewed before answering.

## Uncertainty

- `crates/thegn-host/src/cmd/pair.rs`: `PairAction::Phone` uses the same verified `Config::serve.resolve_transport`, `auth::mint`, and `PairingUrl` fields as `PairAction::New`, but the new Clap variant could not be compiler-checked here.
- `crates/thegn-svc/src/control/http_lead.rs` and `crates/thegn-host/src/daemon/service.rs`: the new `BoxFuture` method and handler wiring were checked against neighboring signatures, but cannot be proven to satisfy all trait and lifetime bounds without the remote compile gate.
- The adapter tests and daemon DB tests were added but could not be executed locally under the no-test instruction.
- `crates/thegn-core/src/device_policy.rs`: the plan mentioned `NoWorktree` for an empty request worktree, but current `check_target` returns `WorktreeNotAllowed` for absent or empty worktrees. The new approval path preserves that existing refusal behavior; both outcomes deny the answer.

## Deliberate omissions

- `CHANGELOG.md` was not edited because the lane brief forbids it; the batch owner adds the changelog line.
- No daemon biometric enforcement was added because biometrics are app-side and the daemon cannot observe that gate. The mobile help and OpenSpec state the client requirement.
- No general session/worktree authorization changes were made; the new handler checks the selected approval worktree only.
- The planned distinct `NoWorktree` refusal for an empty approval worktree was not introduced because `check_target` currently treats missing and disallowed worktrees alike. Changing that shared behavior would affect existing device target checks beyond this issue.
