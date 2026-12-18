# Qualify the end-to-end Sprites lane

Use this checklist when verifying the Sprites sandbox lifecycle against a
dedicated test account. The automated live scripts spend real money. Run them
only with the account and environment selected for this qualification; do not
use a personal or production account by accident.

## Check existing evidence first

Before starting a paid run, search `docs/audits/provider-live-*` and the issue
handoff for receipts covering the exact commit and cases. A receipt should name
the account alias, date, tested commit, environment alias, case IDs, observed
result, and teardown result. It must not contain tokens, credential references,
or full account identifiers. Reuse a valid receipt instead of repeating a
paid case. If its commit or case coverage differs, record that gap before
planning another run.

The live cases owned by this lane include:

| Case | Evidence to record |
| --- | --- |
| Sprites 5b | Guest memory information is printed for the requested memory policy. |
| Sprites 6b | The base image has `curl`, which the keep-awake check requires. |
| Sprites 7e | The keep-awake task is removed after the hold and stderr has no unavailable warning. |
| Sprites 10b | A cost read does not leave the sprite running; distinguish a settled provider read from a persistently running sprite. |
| Sync journal after UI restart | Upload a sync, restart the UI, then verify close pulls back the remote commit and clears the journal entry. |
| Two-account `sprite-exec` | With distinct test accounts configured, verify the ledger account selects its matching environment and the other account receives no request. |
| Failed provision stderr | Cause a provision step to fail and verify its stderr tail reaches the caller without exposing credentials. |

The script `test/sprites-live.sh` covers the first four cases and the
ledger-backed create, pull, and teardown journey. The restart, two-account,
and failed-provision checks need their corresponding test setup; do not mark
them complete based only on the fake-provider tests.

## Run and retain a receipt

First inspect the plan without spend flags:

```sh
test/sprites-live.sh
```

After confirming the environment points at the dedicated test account, run the
requested case set with `THEGN_CHANNEL=dev`, `--i-accept-spend`, and
`--keep-going` when collecting multiple independent results. The script uses
a fresh state directory and scratch repository, records created sprites before
provisioning, and attempts teardown only for sprites in that run's ledger. If
teardown cannot prove absence, keep the printed state directory and its ledger
for a later reap; do not delete the evidence or manually remove the record.

Record the sanitized output and each case result in the issue handoff or the
existing dated provider-live receipt. Include the final complete inventory
result after teardown. A failed, partial, or unreadable inventory does not
prove that a sprite is gone. Keep the receipt even when a case fails so the
next run can target the gap instead of repeating successful paid steps.

The plan-only and stubbed behavior checks live in
`test/live-plan-gate-test.sh`; they prove the script's local gates and result
handling, not Sprites service behavior.
