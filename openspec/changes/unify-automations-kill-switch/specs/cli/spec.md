# CLI

## ADDED Requirements

### Requirement: One automations kill switch with truthful exit codes

`thegn automations pause [--kill-sessions]` and `thegn lead pause
[--keep-sessions]` SHALL run the same automations kill switch, and `thegn
automations resume` and `thegn lead resume` the same release.
`pause` SHALL exit 0 only when the daemon confirmed everything requested, 3 when
the pause flag is set but the halt is incomplete or unconfirmed, and 1 when the
flag is not set.
With `--json`, `pause` SHALL emit one document with `halted`, `flag_set` and
`killed`, adding `failure` and `error` when `halted` is false.

#### Scenario: Daemon unavailable

- **WHEN** `pause` runs with no reachable daemon and the local flag write works
- **THEN** it exits 3 and reports `halted` false and `flag_set` true

#### Scenario: A session cannot be killed

- **WHEN** the daemon sets the flag but a requested session kill fails
- **THEN** it exits 3, reports `failure` `kill_failed` and names the session

#### Scenario: Flag cannot be written

- **WHEN** the halt fails and the local flag write also fails
- **THEN** it exits 1 and reports `flag_set` false
