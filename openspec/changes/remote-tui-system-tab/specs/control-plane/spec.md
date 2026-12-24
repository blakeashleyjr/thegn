## ADDED Requirements

### Requirement: The service publishes its host's containers as a topic

The view stream SHALL serve a `containers` topic whose body lists the
containers running on the service host (name, image, status, engine, and
whether thegn owns the container), thegn-owned rows first. The service MUST
list containers off its event loop and only while the topic has a subscriber,
re-listing on a timer while it is held. A body that would exceed its row cap
SHALL be cut and flagged `truncated`. The topic is workspace data and is not
user-level.

#### Scenario: A remote TUI shows the service host's containers

- **WHEN** a terminal UI attached to a remote service opens the System tab's
  Sandbox section
- **THEN** it lists the containers the service host's engines report, not the
  containers of the machine the TUI runs on

#### Scenario: No subscriber means no listing

- **WHEN** no client holds the `containers` topic
- **THEN** the service runs no container listing on its behalf

### Requirement: A remote TUI labels System sections that show seat data

Each System-tab section SHALL declare whether a remote terminal UI draws it
from the service's topics or from the machine the TUI runs on. A terminal UI
attached to a remote service MUST label every section of the second kind
`seat`, and MUST NOT run a local action against rows that came from the
service host.

#### Scenario: Share and Forward are labelled while their supervisors are local

- **WHEN** a terminal UI attached to a remote service draws the System tab
- **THEN** the Share and Forward sections carry the `seat` label and the
  Sandbox section does not

#### Scenario: Sandbox keys do not reach the local engine

- **WHEN** a user presses stop, restart or logs on a Sandbox row in a terminal
  UI attached to a remote service
- **THEN** the action is refused with a status that says container actions run
  on this machine, and no local container command runs

#### Scenario: A local TUI is unchanged

- **WHEN** the terminal UI hosts or attaches to its local service
- **THEN** no System section carries the `seat` label and the Sandbox section
  lists this machine's containers as before
