# SMOKE-TRIAL build gate report

No build or test commands were run, per the lane restriction.

## Gate errors

- `DoneGateRefused` initializer in `daemon/service.rs`: adding the typed `evidence` field left the service error-mapping test initializer incomplete. Added `TrustedGateUnproven`; this test checks only the failed-precondition mapping, and the evidence value preserves the refusal's meaning.
- `collapsible_if` in `cmd/dispatch.rs`: the nested row-token / next-token check triggered Rust 1.97 clippy with warnings denied. Collapsed it into a let-chain without changing row extraction behavior.
- `thegn-sandbox-proto` unused dependency warning: not changed. The manifest and dependency edge are unchanged from `tg/lanes-trial`; this warning is outside this lane's diff.

## Test output

The supplied central output has empty “Failing tests” and “Panic messages” sections. Its smoke log is from the release candidate before the current smoke edits: for example, it expects “default-config integrate lands without a gate command” and stable `host list` refusal, while current `test/smoke.sh` intentionally expects an untrusted-gate hold for the no-config case and stable host inventory availability.

Current smoke changes preserve refusal contracts in code and update only expectations whose contract changed:

- Public CLI refusals (daemon absence, disabled PR queue, invalid share reach/public sharing, stable-channel feature rejection, session preflight, dispatch status/wait/scope) now use typed safe wording. The checks still require non-zero exit and the actionable message. Scope and artifact refusals avoid exposing arbitrary paths or raw internal reasons.
- Successful merge/land/sweep fixtures now configure an executable gate (`true`, host mode) so those checks exercise the intended happy path. The isolated default-config integrate case now expects refusal because no configured gate or matching trusted attestation is available. That expectation is correct under `gate_refusal_reason` in `integrate.rs`.
- Stable-channel doctor and host expectations were updated for the current graduated feature set. These are behavior changes already reflected in `test/smoke.sh` and docs/help in the lane diff.

The release smoke log's generic errors hid the actual failure detail. Reading the current merge/land paths shows the no-gate default integrate refusal is intentional, while the successful fixtures lacked an executable gate; the lane's fixture and expectation changes address those cases and the dependent landed-row/sweep checks. The central run cannot be reproduced here, so whether the VM's host-mode `true` gate is accepted by its exact environment remains unverified.
