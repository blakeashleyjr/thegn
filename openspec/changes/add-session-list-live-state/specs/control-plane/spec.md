# Control Plane

## MODIFIED Requirements

### Requirement: Sessions report an activity state and support conditional waits

The daemon SHALL track a per-session activity state — blocked, working, done,
idle — derived from output, attention signals, and process state, published
edge-triggered on the event feed. A `sessions.wait` capability SHALL block
until the session reaches a named condition (exited, idle, blocked, done, or
output matching a regex) or a caller-supplied timeout elapses, reporting which
fired. An idle wait MUST NOT fire on a just-spawned session that has never been
busy, an output-match wait MUST consider retained scrollback at registration
time, and no state transition may be lost between a waiter's registration and
its first level probe.

#### Scenario: Waiting for a worker to finish

- **WHEN** a caller waits on a session with a done condition and a timeout
- **THEN** the call returns when the session reports done, or returns
  unmatched when the timeout elapses first, and says which happened

#### Scenario: A fresh spawn does not satisfy an idle wait

- **WHEN** a caller waits for idle on a session that has produced no activity
  yet
- **THEN** the wait does not fire until the session has been busy and then
  gone quiet

#### Scenario: A blocked agent is observable

- **WHEN** a session's agent asks for input and the attention signal fires
- **THEN** the session's state reads blocked until user input clears it, and
  waiters on blocked are woken

#### Scenario: Session listings report live agent state

- **WHEN** a client lists sessions
- **THEN** each live agent row carries `agent: true` and `state`, a non-agent
  row omits both, and a finished row carries `final_state` and no `state`

#### Scenario: A named agent launch reports live agent state

- **WHEN** a session launches a configured `[[agents]]` entry by its name,
  whose command basename differs from that name
- **THEN** the live session row carries `agent: true` and `state`, and the
  actor tracks its agent activity and error signatures

#### Scenario: A raw command matching an agent entry name remains a command

- **WHEN** a raw `sessions.open` launches a program whose name matches a
  configured `[[agents]]` entry, but does not match its command basename or
  `[activity] agent_programs`
- **THEN** the live session row omits `agent` and `state`
