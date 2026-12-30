# provider-native-exec

## ADDED Requirements

### Requirement: Sprite-exec TTY sessions outlast long outages

When the stream of a TTY sprite-exec session drops without an exit status, the
bridge SHALL reattach to the announced session with backoff and then every
15 seconds, showing a one-line notice that names the session. It SHALL keep
retrying after any answer that does not establish that the session is gone,
including a refusal such as 401 or 409. It SHALL stop when the provider answers
that the session does not exist (404 or 410), when the local terminal closes, or
when the user presses Ctrl-C after the notice offers it. An announced id that
the provider client can never attach to MUST NOT be retried. Reattached streams
that repeatedly drop at once MUST NOT be retried forever when the session roster
shows that the session has ended.

When it gives up on a session, it SHALL at once print a line that names the
session and ends with `thegn sprite-exec <sprite> --attach <session>`, without
running another remote command first. That command SHALL attach a PTY session
interactively when stdin and stdout are terminals, also when the session roster
is unavailable or does not say whether the session is a PTY.

Input typed during an outage SHALL be sent after the reattach, bounded in bytes.
A paste MUST be kept or dropped whole, and input after a dropped one MUST be
dropped too.

#### Scenario: The network returns after five minutes

- **WHEN** every reattach fails to connect for 5 minutes and the next one succeeds
- **THEN** the pane continues the same remote session

#### Scenario: The provider rejects a reattach for a while

- **WHEN** a reattach is answered with 409 and a later one succeeds
- **THEN** the pane continues the same remote session

#### Scenario: The session is gone

- **WHEN** the provider answers a reattach with 404
- **THEN** the bridge stops at once with exit 75 and a line naming the session
  and the `--attach` command

#### Scenario: The user stops a long outage

- **WHEN** the user presses Ctrl-C after the notice says that it stops the retries
- **THEN** the bridge exits 75 and prints the `--attach` command for the session

#### Scenario: Recovery without roster metadata

- **WHEN** `--attach` names a live PTY session and the roster request fails or
  omits `tty`
- **THEN** the session is attached with PTY framing and no stdin-EOF byte is sent
