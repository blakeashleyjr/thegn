# Panes

## ADDED Requirements

### Requirement: Injected input waits for an unfinished draft

The daemon SHALL track the keystrokes the user types into a pane. A pane has
an unfinished draft when keys were typed after its last Enter. An injected
send to a pane with an unfinished draft MUST wait until the pane has been
quiet for the configured quiet period or the configured maximum wait has
passed since the send was first held, whichever comes first. The quiet period
defaults to 3 seconds and the maximum wait defaults to 60 seconds; both MUST
be configurable under `[daemon]` as `input_hold_quiet_secs` and
`input_hold_cap_secs`. An injected send to a pane without a draft MUST be
delivered at once. Keys that arrive as injected input MUST NOT count as the
user's draft. Each held send MUST write one log line saying it was held.

#### Scenario: Send while typing

- **WHEN** the user has typed `fix the` into a pane and no key follows for
  1.5 seconds, and a message is injected
- **THEN** the message is delivered after a further 1.5 seconds, and one log
  line records that the send was held

#### Scenario: Idle pane

- **WHEN** a message is injected into a pane with no unfinished draft
- **THEN** the message is delivered at once and nothing is logged

#### Scenario: Continuous typing

- **WHEN** the user types into a pane every second for two minutes and a
  message is injected at the start
- **THEN** the message is delivered when 60 seconds have passed since it was
  first held, not later

#### Scenario: Submitted draft

- **WHEN** the user has typed text and pressed Enter, and a message is injected
- **THEN** the message is delivered at once
