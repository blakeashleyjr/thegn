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
the test that asserts it, or "no test" with the source it rests on. The help
parser drops these comments, so they never show in the overlay. -->

## Read this first

- A phone token is limited to six capabilities. The scopes on the token do not
  widen that list.
- A phone token does nothing until you run `thegn pair approve <id>`.
- A phone can redeem its pairing code only over an Iroh connection.
- ⚠ thegn has no command that issues a phone pairing yet. See Known limits
  below.
- If you lose a phone, run `thegn pair revoke <id>`.

<!-- proof: thegn_core::device_policy::tests::phone_default_allows_exactly_six_capabilities;
thegn_svc::control::tests::device_token_with_admin_scope_still_cannot_issue_pairings;
thegn_svc::control::auth::tests::redeem_device_code_always_parks_for_approval;
thegn_core::db_control::tests::parked_token_needs_approval;
thegn_svc::control::auth::tests::redeem_device_code_without_iroh_peer_is_refused_and_not_consumed;
no phone issuance: rg 'device_kind = Some("phone")' finds only tests (crates/thegn-host/src/cmd/pair.rs has no phone verb);
thegn_svc::control::tests::missing_revoked_and_expired_tokens_are_401 -->

## Pairing

A pairing code is single-use. thegn stores only its hash. A code expires after
its `--ttl-mins`.

<!-- proof: thegn_core::db_control::tests::redeem_pairing_code_is_single_use_and_atomic;
thegn_svc::control::auth::tests::redeem_flow_mints_scoped_token_once;
hash only: crates/thegn-svc/src/control/auth.rs hash_secret, docs/help/daemon-and-sessions.md -->

A phone code redeems only over an Iroh connection. Over Unix or plain TCP the
redeem is refused, and the code stays unused. thegn records the Iroh endpoint id
of the connection that redeemed it.

<!-- proof: thegn_svc::control::auth::tests::redeem_device_code_without_iroh_peer_is_refused_and_not_consumed;
thegn_svc::control::auth::tests::redeem_device_code_copies_policy_and_binds_peer -->

The new phone token is parked, even when `[serve] require_approval` is off. It
cannot authenticate until you run `thegn pair approve <id>`. The redeem reply
says `approved: false` and lists the capability ids and the worktree count. A
parked token that has expired cannot be approved.

<!-- proof: thegn_svc::control::auth::tests::redeem_device_code_always_parks_for_approval;
thegn_core::db_control::tests::parked_token_needs_approval;
thegn_svc::control::tests::device_pair_reply_reports_unapproved_and_policy_summary;
thegn-host tests/pair_approve_process.rs approving_an_expired_parked_token_exits_unsuccessfully -->

A phone code whose stored policy is missing or does not parse is refused before
it is used. A phone token whose stored policy is missing or does not parse is
refused with 401.

<!-- proof: thegn_svc::control::tests::pair_rejects_phone_codes_with_missing_or_malformed_policy_before_consuming;
thegn_svc::control::tests::device_row_with_corrupt_policy_is_401 -->

## What a phone can do

A phone token may call these six capabilities and nothing else:

| Capability          | What it does                       |
| ------------------- | ---------------------------------- |
| `me`                | Shows who the token belongs to     |
| `overview.get`      | Reads the overview                 |
| `sessions.list`     | Lists sessions                     |
| `sessions.snapshot` | Reads the current screen of a pane |
| `sessions.wait`     | Waits for a pane to change         |
| `sessions.input`    | Types into a pane                  |

<!-- proof: thegn_core::device_policy::tests::phone_default_allows_exactly_six_capabilities;
thegn_core::device_policy::tests::every_verb_has_an_explicit_decision (every other verb is refused) -->

Every other call is refused, whatever scopes the token holds. A phone
token with `admin` scope still cannot issue pairings, open a session or kill
one. The policy does not grant scope either: a call also needs the token's scope.

<!-- proof: thegn_svc::control::tests::device_token_with_admin_scope_still_cannot_issue_pairings;
thegn_svc::control::tests::device_token_open_session_is_403;
thegn_svc::control::tests::device_token_kill_session_is_403;
thegn_svc::control::tests::device_token_allowed_verbs_pass (under-scoped half) -->

Input is capped at 4096 bytes per call. Enter counts as one byte.

<!-- proof: thegn_core::device_policy::tests::input_over_cap_is_refused;
thegn_core::device_policy::tests::input_at_cap_is_allowed;
thegn_svc::control::tests::device_token_input_over_cap_is_403 (Enter counted) -->

A phone token cannot use gRPC, even over the local Unix socket.

<!-- proof: thegn_svc::control::tests::grpc_refuses_device_credentials_for_tcp_and_matching_unix_peer -->

Each refusal is written to the audit log with the outcome `device_policy`.

<!-- proof: thegn_svc::control::tests::device_refusal_is_audited_with_device_policy_outcome -->

## Worktrees and panes

The device policy stores a list of worktrees and an agent-pane-only flag. The
default phone policy turns the flag on. The policy rules are:

- ⚠ A session outside the listed worktrees is refused. Paths must match
  exactly; a prefix does not match.
- ⚠ Input to a pane that is not an agent pane is refused.
- ⚠ `sessions.wait` with `output_matches` is refused, so a phone cannot send a
  regex to the daemon.

⚠ The daemon does not check these three rules yet. The tests prove the rules
only. See Known limits below.

<!-- proof (rules only): thegn_core::device_policy::tests::unknown_worktree_is_refused;
thegn_core::device_policy::tests::worktree_prefix_does_not_match;
thegn_core::device_policy::tests::input_to_shell_pane_is_refused_when_agent_only;
thegn_core::device_policy::tests::wait_output_matches_is_refused;
not enforced: device_policy::check_target and allows_worktree have no production caller;
http.rs authed_with calls only device_policy::check -->

## Expiry

⚠ A phone token does not expire on its own. Only the pairing code has a time
limit. Revoke a phone you no longer use.

<!-- no test: crates/thegn-svc/src/control/auth.rs redeem mints the token with
expires_at = None (the mint(..., None, now_ms) call) -->

## If you lose a phone

1. Run `thegn pair list`. Phone rows show `phone` in the device column.
   `--json` also shows the policy and the bound endpoint id.
2. Run `thegn pair revoke <id>` for that row.

<!-- proof: thegn-host cmd::pair::tests::pair_list_json_includes_device_fields_and_parses_policy;
thegn-host cmd::pair::tests::pair_list_device_cell_dashes_when_absent -->

A revoked token is refused with 401 on its next call. Revoking also closes the
token's open event and attach streams and refuses attach input at once.

<!-- proof: thegn_svc::control::tests::missing_revoked_and_expired_tokens_are_401;
thegn_svc::control::tests::revoking_pairing_closes_event_and_attach_streams_and_refuses_input;
thegn_svc::control::tests::attach_refuses_input_after_revoke_before_the_periodic_check
(these use an ordinary token; device tokens pass through the same auth::verify) -->

## Known limits

- **thegn has no command that issues a phone pairing yet.** No `thegn pair`
  verb mints a phone code, and there is no QR code.
- **A phone token does not expire.** Revoke it when you stop using it.
- **The worktree list, the agent-pane-only flag and the `output_matches` rule
  are not enforced.** A phone token can read and type into any session that its
  six capabilities reach.
- **The bound endpoint id is not checked after redeem.** Later requests are not
  matched against it.
- **Device tokens open no streams today.** `events` and `sessions.attach` are
  not among the six capabilities, so a phone cannot follow live output. It can
  poll with `sessions.snapshot` and `sessions.wait`.
- **The relay sees endpoint ids and traffic volume.** An Iroh relay does not
  see content. It does see which endpoints connect and how much they send. See
  "Relay mode" in [[cli]].

<!-- proof: no phone issuance: crates/thegn-host/src/cmd/pair.rs has no phone verb; no test.
no expiry: auth.rs redeem mint(..., None, now_ms); no test.
not enforced: check_target/allows_worktree have no production caller; no test.
bound peer: DeviceCtx.bound_peer is loaded by auth::verify and read nowhere else; no test.
no streams: thegn_core::device_policy::tests::every_verb_has_an_explicit_decision (Events and Attach refused);
thegn_svc::control::tests::grpc_refuses_device_credentials_for_tcp_and_matching_unix_peer.
relay: no test; property of the iroh relay, see the startup warning in docs/help/cli.md "Relay mode". -->
