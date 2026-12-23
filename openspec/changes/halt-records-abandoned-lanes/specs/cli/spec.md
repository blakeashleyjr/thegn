## ADDED Requirements

### Requirement: Lead pause records halted lanes and resume can relaunch them

`thegn lead pause` SHALL move every active roster row of a session it is about
to kill to `abandoned`, with a note marking it resumable, before it kills the
session. It SHALL cancel a running headless Lead turn. With `--keep-sessions`
it SHALL NOT change any roster row. `thegn lead resume` SHALL clear the pause
and leave halted rows abandoned; with `--relaunch` it SHALL also relaunch them
and report each row that was not relaunched, with the reason.

#### Scenario: Halt records halted rows

- **WHEN** `thegn lead pause` kills a running automation lane and the user then
  runs `thegn lead resume`
- **THEN** the lane's row is `abandoned`, holds no slot, and does not block a
  new dispatch of its issue

#### Scenario: Resume relaunches halted lanes

- **WHEN** the user runs `thegn lead resume --relaunch`
- **THEN** each halted stage lane is relaunched by resuming its recorded native
  session, or by a cold start of its stage when it has none
- **AND** a second `--relaunch` does not launch the same lanes again

#### Scenario: A halted lane cannot be relaunched

- **WHEN** a halted row has no stage, its issue has an active row dispatched
  after the halt, or its worker could not be killed
- **THEN** no worker is launched for it

#### Scenario: A relaunch fails

- **WHEN** a halted lane's relaunch fails, or automations are paused again
  before it is published
- **THEN** the row is `abandoned` and still resumable

#### Scenario: Halt cancels the headless turn

- **WHEN** a headless Lead turn is running and `thegn lead pause` runs
- **THEN** the turn is signalled to stop within 2 seconds, whether it runs in
  the daemon or in another thegn process
