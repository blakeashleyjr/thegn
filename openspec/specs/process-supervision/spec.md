# process-supervision Specification

## Purpose

Define bounded ownership for long-lived local subprocess trees and their standard pipes.

## Requirements

### Requirement: Empty stdin input is delivered as EOF synchronously

When `run_with_input` receives an empty payload, the process crate SHALL close
the child's stdin pipe before supervision begins and report complete delivery
of zero bytes. This outcome SHALL not depend on feeder thread scheduling.

#### Scenario: A child reads empty stdin and exits promptly

- **WHEN** `run_with_input` starts a child with an empty payload
- **THEN** the child observes EOF and the result reports zero bytes written,
  complete delivery, and no input error

### Requirement: Repeated group liveness observations have bounded scan reuse

On Linux, the process crate SHALL provide reusable liveness state so repeated
observations of the same process group may reuse a fallback `/proc` scan for
up to 50 ms. Each observation SHALL immediately check whether the process group
still exists. Callers that need a fresh identity check before signalling SHALL
perform that check separately from the cached liveness observation.

#### Scenario: A poll observes a leaderless group within the cache window

- **WHEN** a caller repeatedly checks a group whose leader has exited or become
  a zombie within 50 ms
- **THEN** the caller reuses the fallback scan while the immediate group
  existence check still runs for each observation

#### Scenario: The liveness cache expires

- **WHEN** a caller checks the same leaderless group after the 50 ms cache
  window
- **THEN** the process crate performs a fresh fallback `/proc` scan

### Requirement: Long-lived children have generation-bound tree ownership

The process crate SHALL provide an API that returns requested owned standard
pipes together with an owner bound to the process group created by that spawn.
The containment guarantee covers members of that process group. A descendant
that leaves the group can retain a pipe and is outside the guarantee. Stopping
one owner SHALL affect only that generation. A backend without verified
process-tree containment SHALL return an explicit unsupported error without
spawning the child.

#### Scenario: A caller takes ownership of live pipes

- **WHEN** a child is spawned with stdin, stdout or stderr requested
- **THEN** each requested pipe is returned as an owned handle while the owner
  retains authority over that spawn's process group

#### Scenario: A backend cannot verify containment

- **WHEN** the owner API is called on a backend without verified tree
  containment
- **THEN** it returns an unsupported error and does not start the command

### Requirement: Tree teardown is bounded and reports verification

Stopping a tree owner SHALL use separate bounded graceful-stop, forced-stop
and leader-reap phases. Each caller-supplied phase SHALL be capped at 30 seconds.
A leader that exits before its descendants SHALL NOT release ownership of the
remaining process group. During forced-stop teardown on Unix, while the
original process group remains live and the phase deadline has not expired,
the implementation SHALL re-send the forced signal through the same
spawn-generation identity check used for the initial signal, without extending
the deadline; a zero-length forced-stop settle budget SHALL still send the
initial signal. The result SHALL distinguish a drained group, a terminated
group and a group whose quiescence could not be verified. `Drained` and
`Terminated` SHALL describe only members of the original process group.
Dropping the guard SHALL best-effort kill that group and reap its leader, and
may block; callers that need a bounded outcome SHALL use explicit stop.

#### Scenario: The leader exits while a descendant holds a pipe

- **WHEN** the owner is stopped after its leader exits but a descendant remains
- **THEN** the descendant is signalled through the same spawn generation and
  the result is not reported as drained until group emptiness is verified

#### Scenario: A member joins the group during the forced signal

- **WHEN** a member of the original process group remains live after the first
  forced signal and the forced-stop deadline has not expired
- **THEN** the teardown re-sends the forced signal after re-confirming the
  original group identity and reports `Terminated` if the group drains within
  the budget

#### Scenario: A process outlives the forced-stop deadline

- **WHEN** the process group remains observable after the forced-stop budget
- **THEN** the owner returns an unverified outcome within its bounded teardown
  phases

### Requirement: A natural leader exit takes precedence over supervision deadlines

Supervision SHALL observe the leader's exit before evaluating the execution
timeout or idle-output deadline. When the leader has already exited, the run
SHALL report `End::LeaderExited` with the reaped leader status, including when
the execution or idle deadline has elapsed by the time the exit is observed.
`idle_expired` SHALL remain false in that case.

#### Scenario: Leader exits before an elapsed deadline is observed

- **WHEN** the leader exits naturally before a supervision poll and the
  execution timeout or idle-output deadline has elapsed at that poll
- **THEN** the run reports `End::LeaderExited`, marks `leader_exited_first`,
  reaps the leader's status, and does not set `idle_expired`

### Requirement: Streaming child startup owns both output readers

The process crate SHALL provide a startup operation that returns a contained
child only after both bounded output reader starters succeed. If spawning,
either reader start, or cancellation fails after spawn, startup SHALL stop the
contained process tree and join every reader already started within the
remaining startup deadline. The returned typed error SHALL preserve the
startup error and report any unverified process or reader cleanup.

#### Scenario: The second reader cannot start

- **WHEN** stdout reader startup succeeds but stderr reader startup fails
- **THEN** startup stops the contained process, joins stdout's reader, and
  returns the stderr startup error with its cleanup outcome

#### Scenario: Startup is cancelled while a descendant holds a pipe

- **WHEN** startup is cancelled after a reader starts and a contained
  descendant still holds an output pipe
- **THEN** startup terminates the process group, joins the reader after the
  pipe closes, and does not return a successful child
