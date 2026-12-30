---
id: device-pairing-security
title: Device pairing security model
parent: daemon-and-sessions
---

# Device pairing security model

Part of [[daemon-and-sessions]]. This page states what a paired phone can and
cannot do through the control API. The sandbox has its own page:
[[sandbox-security-model]]. A row marked ⚠ is a gap: it is not true yet.

<!-- Reviewer note: every claim below is followed by a proof comment naming
the test that asserts it, or a source citation marked "source, not a test" or
"source-based exception". The help parser drops these comments, so they never
show in the overlay or help search. -->

## Read this first

- The default phone policy grants seven capabilities. The scopes on the token do
  not widen that list.
- A phone token does nothing until you run `thegn pair approve <id>`.
- A phone can redeem its pairing code only over an Iroh connection.
- The redeeming Iroh endpoint id is bound to the token and checked on every
  later request.
- A phone token expires after 30 days idle, and always after 90 days from
  creation.
- `thegn pair phone` issues the invitation as a QR code or an owner-only file,
  never as an HTTP link.
- If you lose a phone, run `thegn pair revoke <id>`.

<!-- proof: default seven: thegn_core::device_policy::tests::phone_default_allows_exactly_seven_capabilities;
scopes do not widen: thegn_svc::control::tests::device_token_with_admin_scope_still_cannot_issue_pairings and device_token_allowed_verbs_pass;
approval required: thegn_svc::control::auth::tests::redeem_device_code_always_parks_for_approval;
parked token refuses auth: thegn_core::db_control::tests::parked_token_needs_approval;
Iroh-only redeem: thegn_svc::control::auth::tests::redeem_device_code_without_iroh_peer_is_refused_and_not_consumed;
peer binding at redeem: thegn_svc::control::auth::tests::redeem_device_code_copies_policy_and_binds_peer;
peer check per request: thegn_svc::control::tests::device_token_from_bound_peer_is_ok;
expiry defaults: thegn_core::config_daemon::tests::device_token_days_default_30_and_90;
phone issuance: thegn-host tests/serve_iroh_relay_process.rs pair_phone_prints_a_qr_code_and_no_http_link;
lost phone revoke: thegn_svc::control::tests::missing_revoked_and_expired_tokens_are_401 (revoked token is 401) -->

## Pairing

A pairing code is single-use, except for the phone retry described below. thegn
stores only its hash. A code expires after its `--ttl-mins`.

<!-- proof: single use and expiry on stored rows: thegn_core::db_control::tests::redeem_pairing_code_is_single_use_and_atomic (it seeds an already-hashed row);
wrong-secret redeem does not consume: thegn_svc::control::auth::tests::redeem_flow_mints_scoped_token_once;
hash only: source, not a test: crates/thegn-svc/src/control/auth.rs mint stores token_hash = hash_secret(secret);
TTL: source, not a test: crates/thegn-host/src/cmd/pair.rs New computes expires from ttl_mins -->

A phone code redeems only over an Iroh connection. Over Unix or plain TCP the
redeem is refused, and the code stays unused. A caller that holds the live
code's secret is told to use Iroh. A wrong secret or a dead code gets the same
refusal as an unknown code. thegn records the Iroh endpoint id of the
connection that redeemed it.

<!-- proof: thegn_svc::control::tests::device_code_over_tcp_is_401_and_still_redeemable_over_iroh (the refusal names Iroh);
thegn_svc::control::auth::tests::redeem_device_code_without_iroh_peer_is_refused_and_not_consumed (non-Iroh peers are refused and the code stays redeemed_at = None; a wrong secret does not consume);
thegn_svc::control::auth::tests::redeem_device_code_copies_policy_and_binds_peer (bound_peer set) -->

If the reply is lost, the same phone can redeem the same code again until the
code expires, as long as you have not approved or revoked its token. The retry
keeps the pairing id and replaces the token, so the earlier token stops
working. Any other endpoint is refused.

<!-- proof: thegn_svc::control::auth::tests::redeem_device_code_again_from_the_same_endpoint_replaces_the_parked_token;
thegn_svc::control::auth::tests::redeem_device_code_again_is_refused_for_other_peers_dead_codes_and_decided_tokens;
thegn_core::db_control::tests::replace_parked_phone_token_needs_a_live_code_the_same_peer_and_no_decision -->

Every later request with that phone token must come from the same Iroh
endpoint. A copied token from another Iroh endpoint, plain TCP or the local
Unix socket is refused with 401. A phone token with no bound endpoint is
refused too.

<!-- proof: thegn_svc::control::tests::device_token_from_other_iroh_peer_is_401 (bound peer gets OK, other peer gets 401);
thegn_svc::control::tests::device_token_from_bound_peer_is_ok (matching peer gets OK; unbound row gets 401);
thegn_svc::control::tests::device_token_from_tcp_is_401;
thegn_svc::control::tests::device_token_from_unix_socket_is_401_even_with_local_admin_off;
source, not a test: crates/thegn-svc/src/control/http.rs device_peer_matches fails closed unless the bound id equals the authenticated Iroh endpoint id -->

The new phone token is parked, even when `[serve] require_approval` is off. It
cannot authenticate until you run `thegn pair approve <id>`. The redeem reply
says `approved: false` and lists the capability ids and the worktree count. A
parked token that has expired cannot be approved.

<!-- proof: thegn_svc::control::auth::tests::redeem_device_code_always_parks_for_approval;
thegn_core::db_control::tests::parked_token_needs_approval;
thegn_svc::control::tests::device_pair_reply_reports_unapproved_and_policy_summary;
thegn_core::db_control::tests::approve_pairing_refuses_code_and_expired_rows;
thegn-host tests/pair_approve_process.rs approving_an_expired_parked_token_exits_unsuccessfully -->

A phone code whose stored policy is missing or does not parse is refused before
it is used. A phone token whose stored policy is missing or does not parse is
refused with 401.

<!-- proof: thegn_svc::control::tests::pair_rejects_phone_codes_with_missing_or_malformed_policy_before_consuming;
thegn_svc::control::tests::device_row_with_corrupt_policy_is_401 -->

## Invitation QR

A direct-control invitation can be carried as QR text. The QR payload is
`thegn-invite:` followed by unpadded base64url of the invitation JSON, at most
4 KiB. The JSON carries the format version (2; readers also accept 1), the
host's Iroh endpoint id, its direct socket addresses, optional relay URLs, the
one-time pairing code and a label.

The pairing code is a redeemable secret. Anyone who copies the QR image or its
text can redeem it until it is used or expires. Keep the QR image and its text
private, and do not paste them into chat or logs. Debug output redacts the code.

<!-- proof: format and fields: source, not a test: crates/thegn-proto/src/control_invite.rs Invitation;
thegn_proto::control_invite::tests::qr_text_form_round_trips (QR text round-trips, including padded base64url);
thegn_proto::control_invite::tests::debug_redacts_invitation_code (Debug hides the code while encode still carries it);
thegn_proto::control_invite::tests::generated_invitation_and_qr_text_respect_the_input_limit;
thegn_proto::control_invite::tests::v2_round_trips_relay_urls -->

`thegn pair phone` prints this QR code for a phone code, or writes the same
invitation to an owner-only file with `--out`. `thegn pair direct new` does the
same for a desktop client, and `thegn pair direct redeem` reads its file back.

<!-- proof: phone invitation: thegn-host tests/serve_iroh_relay_process.rs pair_phone_invitation_redeems_over_iroh_to_a_parked_bound_token;
invitation file: source, not a test: crates/thegn-host/src/cmd/pair.rs PreparedInvitation writes Invitation::encode to --out and read_invitation parses JSON or QR text -->

## What a phone can do

The default phone policy grants these seven capabilities:

| Capability          | What it does                       |
| ------------------- | ---------------------------------- |
| `me`                | Shows who the token belongs to     |
| `hello`             | Reads the daemon's version         |
| `overview.get`      | Reads the overview                 |
| `sessions.list`     | Lists sessions                     |
| `sessions.snapshot` | Reads the current screen of a pane |
| `sessions.wait`     | Waits for a pane to change         |
| `sessions.input`    | Types into a pane                  |

<!-- proof: thegn_core::device_policy::tests::phone_default_allows_exactly_seven_capabilities (default list and 4096-byte default cap);
thegn_core::device_policy::tests::every_verb_has_an_explicit_decision (all other verbs refused under the default policy) -->

`hello` returns the protocol version, the daemon's host name and thegn version,
its features and limits, and the token's own scopes. A phone paired before
`hello` joined the list gets it too, if its stored policy allows `me`.

<!-- proof: thegn_core::device_policy::tests::stored_policy_from_before_hello_gains_it;
thegn_svc::control::tests::device_hello_reports_proto_for_current_and_older_policies -->

The stored policy decides what a token may do. `DevicePolicy::allows` consults
the stored capability set, and `check` consults the stored `max_input_bytes`.
The scopes on the token do not widen the policy: a call must pass both the
stored capability check and the token's scope.

<!-- proof: source, not a test: crates/thegn-core/src/device_policy.rs DevicePolicy::allows reads the stored capabilities and check reads the stored max_input_bytes;
scope checked as well: thegn_svc::control::tests::device_token_allowed_verbs_pass (under-scoped allowed verb is 403 and audits no_scope) -->

A phone token with `admin` scope still cannot issue pairings, open a session or
kill one under the default policy.

<!-- proof: thegn_svc::control::tests::device_token_with_admin_scope_still_cannot_issue_pairings;
thegn_svc::control::tests::device_token_open_session_is_403;
thegn_svc::control::tests::device_token_kill_session_is_403 -->

Input is capped at 4096 bytes per call under the default policy; Enter counts
as one byte. The daemon enforces the stored policy's `max_input_bytes`.

<!-- proof: thegn_core::device_policy::tests::input_over_cap_is_refused and input_at_cap_is_allowed (the 4096 default);
thegn_svc::control::tests::device_token_input_over_cap_is_403 (uses a stored 512-byte limit, counts Enter, and reports the stored limit) -->

A phone token is refused over the TCP listener and over the local Unix socket,
even when local admin is off; it works only from the Iroh peer that redeemed it.

<!-- proof: thegn_svc::control::tests::device_token_from_tcp_is_401;
thegn_svc::control::tests::device_token_from_unix_socket_is_401_even_with_local_admin_off;
thegn_svc::control::tests::device_token_from_other_iroh_peer_is_401 -->

Device-policy refusals are written to the audit log with the outcome
`device_policy`. A call refused for insufficient scope is audited as
`no_scope` instead.

<!-- proof: thegn_svc::control::tests::device_refusal_is_audited_with_device_policy_outcome;
thegn_svc::control::tests::device_snapshot_outside_allowlist_is_403 (audits device_policy with the resource);
thegn_svc::control::tests::device_input_outside_allowlist_is_403_and_nothing_is_written (audits device_policy with the resource);
no_scope for insufficient scope: thegn_svc::control::tests::device_token_allowed_verbs_pass -->

## Worktrees and panes

The policy stores a list of worktrees and an agent-pane-only flag. Matching is
an exact path match after ignoring trailing slashes; prefixes do not match. A
session outside the listed worktrees, or with no registered worktree, is
refused when targeted.

<!-- proof: exact match and trailing slash: thegn_core::device_policy::tests::worktree_prefix_does_not_match (accepts /home/u/wt-a/ and /home/u/wt-b, refuses prefixes and nested paths);
refused without a worktree: thegn_core::device_policy::tests::session_without_worktree_uses_the_forbidden_target_refusal;
source, not a test: crates/thegn-svc/src/control/http.rs device_target_gate calls check_target for session-targeted device requests -->

`thegn pair phone --workspace <repo root>` stores a workspace in the policy. It
grants every worktree registered under exactly that repository root, including
worktrees registered after you paired the phone. They count as listed worktrees
in the rest of this page. To keep a phone to fixed paths, use only `--worktree`.

<!-- proof: registered later: thegn_svc::control::tests::device_snapshot_in_workspace_worktree_created_after_pairing_is_ok;
other workspaces refused: thegn_svc::control::tests::device_snapshot_in_other_workspace_is_403;
exact root: thegn_core::device_policy::tests::workspace_match_is_exact_never_prefix;
listing: thegn_svc::control::tests::device_sessions_list_includes_workspace_worktree -->

`sessions.list` and `overview.get` only return entries for listed worktrees.
Sessions without a registered worktree are excluded from `sessions.list`;
overview drops cross-worktree sections.

<!-- proof: thegn_svc::control::tests::device_list_sessions_only_shows_allowed_worktrees (/work and /work/ included, /other and /workshop excluded);
thegn_svc::control::tests::device_list_sessions_drops_sessions_without_worktree;
thegn_svc::control::tests::device_overview_only_shows_allowed_worktrees;
thegn_svc::control::tests::device_overview_drops_cross_worktree_sections -->

Session-targeted calls are fenced to the listed worktrees. `sessions.snapshot`
and `sessions.input` to a session outside the allowlist return 403, and nothing
is written; `sessions.wait` is fenced the same way.

<!-- proof: thegn_svc::control::tests::device_snapshot_outside_allowlist_is_403;
thegn_svc::control::tests::device_input_outside_allowlist_is_403_and_nothing_is_written;
thegn_svc::control::tests::device_unknown_session_and_forbidden_session_look_the_same -->

Input to a pane that is not an agent pane is refused, independently of the
stored agent-pane flag.

<!-- proof: thegn_svc::control::tests::device_input_to_shell_pane_is_403;
thegn_svc::control::tests::device_input_to_shell_pane_is_refused_when_policy_disables_agent_only_input;
source, not a test: crates/thegn-svc/src/control/http.rs device_target_gate refuses SendInput when is_agent_pane is false -->

`sessions.wait` with `output_matches` is refused, so a phone cannot send a
regex to the daemon. A device `sessions.wait` must give `timeout_ms`; the
daemon clamps it to at most 30 seconds (30000 ms) and clamps negatives to zero.

<!-- proof: thegn_svc::control::tests::device_wait_output_matches_is_403;
thegn_core::device_policy::tests::wait_output_matches_is_refused;
thegn_svc::control::tests::device_wait_without_timeout_is_refused;
thegn_svc::control::tests::device_wait_timeout_is_clamped (600000 -> 30000 and 5000 -> 5000);
thegn_svc::control::tests::device_wait_negative_timeout_is_clamped_to_zero -->

## Expiry

The default phone token has a 30-day sliding idle window and a 90-day
creation-based hard expiry. A successful request from the bound endpoint before
the idle expiry slides it to 30 days from that use, but never past 90 days from
creation. An expired phone token is refused and cannot be revived; the phone
must pair again.

The windows come from `[serve] device_token_idle_days` (default 30) and
`[serve] device_token_max_days` (default 90).

<!-- proof: defaults: thegn_core::config_daemon::tests::device_token_days_default_30_and_90;
minted expiry at redemption: thegn_svc::control::auth::tests::device_token_minted_with_idle_expiry;
slide under half window: thegn_svc::control::auth::tests::device_token_slides_when_under_half_window;
hard cap: thegn_svc::control::auth::tests::device_token_never_slides_past_hard_cap;
expired not revived: thegn_svc::control::auth::tests::expired_device_token_is_not_revived;
source, not a test: crates/thegn-svc/src/control/http.rs authenticate slides expiry only after a peer match and checks the hard cap before it;
source, not a test: crates/thegn-core/src/config_daemon.rs ServeConfig::default sets 30 and 90, and device_token_errors validates 1..=365 with idle <= max -->

## If you lose a phone

1. Run `thegn pair list`. Phone rows show `phone` in the device column.
   `--json` also shows the policy and the bound endpoint id.
2. Run `thegn pair revoke <id>` for that row.

<!-- proof: thegn-host cmd::pair::tests::pair_list_json_includes_device_fields_and_parses_policy;
thegn-host cmd::pair::tests::pair_list_device_cell_dashes_when_absent -->

A revoked token is refused with 401 on its next call. Revoking closes ordinary
established event and attach streams with a policy close frame within five
seconds and rejects attach input as soon as revocation is observed; see
THE-3124.
Under the default phone policy a device token cannot open those streams today,
so the closure behavior is tested with an ordinary token.

<!-- proof: thegn_svc::control::tests::missing_revoked_and_expired_tokens_are_401;
thegn_svc::control::tests::revoking_pairing_closes_event_and_attach_streams_and_refuses_input (both streams receive CloseCode::Policy by a 3-second deadline);
thegn_svc::control::tests::attach_refuses_input_after_revoke_before_the_periodic_check (post-revoke attach input never reaches send_input);
five seconds: source, not a test: crates/thegn-host/src/cmd/pair.rs Revoke help says live streams close within five seconds;
ordinary-token test: thegn_core::device_policy::tests::every_verb_has_an_explicit_decision (Events and Attach refused under the default phone policy) -->

## Known limits

- **Under the default phone policy, device tokens open no event or attach
  streams today.** `events` and `sessions.attach` are not among the six
  capabilities, so a phone polls with `sessions.snapshot` and `sessions.wait`.
- **The n0 relay sees endpoint metadata, not content.** A phone uses a relay
  only when its invitation lists one, which needs `thegn serve --iroh-relay` or
  `--relay-url`. On a path through n0's relays, n0 can see endpoint ids, registration and connection timing,
  connection source IPs and byte volume. It forwards encrypted QUIC packets and
  cannot read their content. See `docs/dev/iroh-relay-hosting.md`.

<!-- proof: no streams: thegn_core::device_policy::tests::every_verb_has_an_explicit_decision (Events and Attach refused under the default policy);
thegn_svc::control::tests::a_device_token_cannot_mint_a_ws_ticket_even_when_its_policy_allows_it;
source, not a test: crates/thegn-core/src/device_policy.rs check_worktree_fence refuses Events and Views for devices even if a policy names them;
relay: source-based exception, no test: crates/thegn-host/src/cmd/pair.rs phone_endpoint (the invitation lists only given or served relays) and docs/dev/iroh-relay-hosting.md "What n0 can see" (the relay sees endpoint ids, registration and connection timing, connection source IPs and byte volume, never QUIC content). -->
