# Qualify the end-to-end Sprites lane

Use this checklist when verifying the Sprites sandbox lifecycle against a
dedicated test account. The automated live scripts spend real money. Run them
only with the account and environment selected for this qualification; do not
use a personal or production account by accident.

## Check existing evidence first

Before starting a paid run, search the private audit records and the issue
handoff for receipts covering the exact commit and cases. A receipt should name
the account alias, date, tested commit, environment alias, case IDs, observed
result, and teardown result. It must not contain tokens, credential references,
or full account identifiers. Reuse a valid receipt instead of repeating a
paid case. If its commit or case coverage differs, record that gap before
planning another run.

The live cases owned by this lane include:

| Case                          | Evidence to record                                                                                                                                                                                                                 |
| ----------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Sprites 5b                    | Record the literal `INFO 5b` result and guest `MemTotal`. If it says `/proc/meminfo` could not be read, record the case as inconclusive; a zero exit is not evidence of memory information.                                        |
| Sprites 6b                    | Record the step result showing `curl` is present in the guest image.                                                                                                                                                               |
| Sprites 7e                    | Record 7b's observed `thegn-hold-` task during the hold, 7d's observation that it is absent afterward, and 7e's stderr result. A passing 7e alone checks stderr only; it does not prove task creation or removal.                  |
| Sprites 10b                   | Record the pre-cost state, whether its observation timed out, every post-cost listing state, and all `WARN` output. A timed-out pre-cost state or unreadable post-cost listing returns success but leaves the wake check unproven. |
| Sync journal after UI restart | Upload a sync, restart the UI, then verify close pulls back the remote commit and clears the journal entry.                                                                                                                        |
| Two-account `sprite-exec`     | With distinct test accounts configured, verify the ledger account selects its matching environment and the other account receives no request.                                                                                      |
| Failed provision stderr       | Cause a provision step to fail and verify its stderr tail reaches the caller without exposing credentials.                                                                                                                         |
| Idle exec wake and cost       | With no hold task, record listing state and CPU hours over equal windows with an idle pane, with only the resident bridge, and with neither.                                                                                       |

The script `test/sprites-live.sh` covers the first four cases and the
ledger-backed create, pull, and teardown journey. The restart, two-account,
failed-provision, and idle-exec checks need their corresponding test setup; do
not mark them complete based only on the fake-provider tests.

## Run and retain a receipt

First inspect the plan without spend flags:

```sh
test/sprites-live.sh
```

The script executes a fixed sequence of cases; it does not select individual
cases. To include memory-policy coverage and the end-to-end agent run, pass
both `--min-ram-gb N` and `--with-agent <name>`. Without them, 5/5b/5c/5d and
7g/7h/7i are skipped. `THEGN_BIN` defaults to the installed `thegn`; point it
at the binary built from the exact commit being qualified so the run cannot
silently verify another build. For example:

```sh
XDG_CONFIG_HOME=/secure/path/to/test-config-home \
THEGN_BIN=/path/to/thegn-from-qualified-commit THEGN_CHANNEL=dev \
test/sprites-live.sh --env <test-env> --min-ram-gb <N> \
  --with-agent <configured-agent> --i-accept-spend --keep-going
```

Before authorizing spend, inspect the retained configuration at
`$XDG_CONFIG_HOME/thegn/config.toml` (the default home is `~/.config`). Select
the dedicated test configuration home there: the script captures preflight
using inherited configuration, then unsets `THEGN_CONFIG_DIR` before
provisioning while retaining `XDG_CONFIG_HOME`. Verify that `<test-env>`
resolves to the intended test account in this configuration, and check its
effective credential-forwarding setting (including `model_credentials`) and
agent setup. Validate and check the selected environment with the same binary
and config home that the script will use:

```sh
XDG_CONFIG_HOME=/secure/path/to/test-config-home /path/to/thegn-from-qualified-commit config validate
XDG_CONFIG_HOME=/secure/path/to/test-config-home /path/to/thegn-from-qualified-commit env test <test-env>
```

This prevents an environment with the same name in a personal configuration
from being selected accidentally. Do not rely on a `THEGN_CONFIG_DIR`
override alone.

The script uses a fresh state directory and scratch repository, records
created sprites before provisioning, and attempts teardown only for sprites
in that run's ledger. If teardown cannot prove absence, keep the printed state
directory and its ledger for a later reap; do not delete the evidence or
manually remove the record.

Record sanitized output and every case result in the issue handoff or a dated
provider-live receipt. Include `INFO`, `WARN`, and `SKIP` lines, not just the
final `ALL STEPS PASS` summary; classify skipped, unreadable, timed-out, or
warning-only checks as inconclusive unless the required observation is also
recorded. The teardown helper captures and discards its fleet-list JSON, so
after teardown run `thegn fleet list --env <test-env> --json` with the same
test configuration selected above. Retain that complete JSON (redacted of
account identifiers) and confirm `view.partial` is false and the run's sprite
is absent from `view.rows`. A failed, partial, or unreadable inventory does
not prove that a sprite is gone. Keep the receipt even when a case fails so
the next run can target the gap instead of repeating successful paid steps.

The plan-only and stubbed behavior checks live in
`test/live-plan-gate-test.sh`; they prove the script's local gates and result
handling, not Sprites service behavior.
