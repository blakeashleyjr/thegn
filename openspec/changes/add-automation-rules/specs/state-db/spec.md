# State DB

## ADDED Requirements

### Requirement: Automation ledger and audit outcomes are transactional

The state DB SHALL persist per-rule enabled override, last-fire/recent-fire
windows, per-action fire windows, and bounded once keys, plus automation run
rows containing event/action summaries and terminal outcome. Admission SHALL
atomically update ledger state and create its run row; outcome completion and
bounded per-rule retention SHALL be durable. Retention SHALL prune regardless
of whether events match a rule, including the overflow (`__queue__`) and
reload-superseded (`__reload__`) audit rows and finished spawn rows once they
age past the 24-hour budget window. Audit summaries MUST be bounded
and MUST NOT persist control credentials.

An unreadable ledger SHALL fail closed for its own rule and SHALL NOT block
admission for other rules. Readable action-fire history in that row still
counts toward the shared action rate limit. Matching corrupt-ledger events
remain visible as failed audit rows and obey the configured per-rule
retention, including when no action is admitted. A started lane-opening run
holds a lane for six hours; after that it is treated as crash-orphaned for
lane accounting while continuing to count as a spawn for the full 24-hour
spawn window.

Lane occupancy SHALL use one shared rule for dispatch rows: the status holds
a worker slot (`queued`, `spawning` or `running`) and neither `exit_code` nor
`exited_at_ms` is recorded. A missing exit stamp means the worker's exit is
unknown, not positive. Lane admission SHALL count distinct issues across every
launcher and include in-flight lane-opening runs and nonterminal autopilot
runs. A manual row still queued without a session SHALL NOT hold a lane, and an
autopilot worker's row SHALL be counted only through its autopilot run. The all-launcher live count SHALL count each occupied dispatch row with
a nonempty session ID, including multiple sessions for one issue; rows without
a session are omitted. In-flight reservations and nonterminal autopilot runs
may therefore increase the admission meter without increasing the live count.
The Lead footer SHALL show the exact all-launcher count alongside the budget
meter when space permits, and Lead status SHALL list only occupied automation
dispatch rows.

#### Scenario: Racing admission executes once

- **WHEN** two processes admit the same once-per-key event concurrently
- **THEN** one transaction plans it and the other records/skips it without
  duplicate action execution

#### Scenario: Retention is bounded

- **WHEN** a rule exceeds its configured retained run count
- **THEN** the oldest rows for that rule are removed while current ledger state
  remains intact

#### Scenario: Retention is bounded during unmatched traffic

- **WHEN** only events that match no rule arrive, including overflow or
  superseded audit writes, or a finished spawn row ages past the 24-hour
  budget window
- **THEN** the retention prune still runs and removes rows past the configured
  per-rule bound

#### Scenario: Non-spawn rows still obey retention

- **WHEN** a rule exceeds its configured retained run count and an older row is
  a skipped or dropped run, or a `pipeline.start` at `propose`
- **THEN** that row is pruned; only spawn rows inside the rolling 24-hour
  window and unfinished runs are exempt

#### Scenario: A corrupt ledger is isolated

- **WHEN** one matching rule has an unreadable ledger and another matching
  rule has a readable ledger
- **THEN** the unreadable rule is audited as failed without blocking the
  readable rule, and valid action-fire history from the unreadable row still
  contributes to the shared action rate limit

#### Scenario: Corrupt-ledger audit retention is bounded

- **WHEN** matching events repeatedly reach a rule with an unreadable ledger
  and no action can be admitted
- **THEN** failed audit rows are pruned to the configured per-rule retention

#### Scenario: Crash-orphaned lane accounting expires before spawn accounting

- **WHEN** a lane-opening run remains started beyond six hours
- **THEN** it no longer occupies a lane slot but continues to count toward the
  rolling 24-hour spawn budget

#### Scenario: Dispatch occupancy is consistent across surfaces

- **WHEN** a dispatch is queued, spawning or running without either exit stamp
- **THEN** it is occupied, whichever launcher started it; a waiting-human,
  PR-open or positively exited row is not occupied

#### Scenario: A tracked agent run holds a lane

- **WHEN** `thegn agent run --track` has reserved or started a session for an
  issue
- **THEN** that issue counts as one lane for automation, the Lead and further
  tracked launches

#### Scenario: Live count includes sessions across launchers

- **WHEN** two occupied dispatch rows for one issue have different nonempty
  session IDs, and other rows have NULL or empty session IDs
- **THEN** the all-launcher count is two, while lane admission still counts the occupied issue once

#### Scenario: Reservations do not distort the live count

- **WHEN** a manual occupied session exists alongside an in-flight lane reservation or nonterminal autopilot run
- **THEN** the footer shows the exact dispatch count independently of the larger lane budget meter
