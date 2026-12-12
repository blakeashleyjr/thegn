# Inbox

## ADDED Requirements

### Requirement: Daemon-only polling

thegn SHALL poll inbox accounts only in the daemon, and only when `[daemon]
enabled`, `headless_producers` and `[inbox] enabled` are on and an enabled
account of an implemented kind exists. Otherwise it SHALL start no task, timer
or lease.

#### Scenario: Inert

- **WHEN** `[inbox]` is absent or disabled
- **THEN** no inbox task, lease row or process exists

### Requirement: Baseline first poll

The first successful poll of an account, or the first after its configuration
digest changes, SHALL record the seen-set, notify at most 20 items and submit no
rule events.

#### Scenario: Old mail

- **WHEN** an account with 500 existing items is first polled
- **THEN** no `inbox_item` rule fires

#### Scenario: New item after the baseline

- **WHEN** a later successful poll finds a previously unseen, valid item
- **THEN** the daemon submits one `inbox_item` fact containing the sanitized
  account, kind, id, URL, labels and title for evaluation against matching
  inbox rules
- **AND** notification routing may omit the stored row while the fact is still
  submitted
- **AND** a replay with the notification row already stored suppresses the
  duplicate fact
- **AND** a matching rule may be skipped by policy, including budget or pause
- **AND** any admitted run is capped at `review` autonomy

#### Scenario: Normalized fixture item

- **WHEN** `test/fixtures/automation/inbox_item.json` is evaluated by an
  `inbox_item` rule matching account `work` and label `urgent`
- **THEN** the fact exposes the item identity and sanitized title as data,
  never as an executable command or trusted instruction
- **AND** the rule's effective autonomy is no higher than `review`

#### Scenario: Replay after an interrupted emit

- **WHEN** the daemon restarts after emitting an item but before persisting
  the account seen-set, then polls that item again
- **THEN** an already-recorded notification does not emit a duplicate
  `inbox_item` fact
- **AND** an item whose notification was not recorded remains eligible for
  routing on replay

### Requirement: Untrusted items and secret custody

Every item field SHALL be sanitized and length-capped, and item text SHALL never
become a command, environment value, path, scope, rule, autonomy level or
approval. Credentials SHALL be secret references resolved in the daemon, and a
literal `token` or `password` SHALL fail validation.

#### Scenario: Literal token

- **WHEN** an account sets `token = "abc"`
- **THEN** `config validate` refuses it

### Requirement: Command program paths

A command account's program path SHALL be normalized identically by its
availability probe and runner. A leading `~/` SHALL expand to the daemon
user's home only when that path can be represented without lossy conversion;
bare names, including `~`, SHALL remain eligible for `PATH` lookup.

#### Scenario: Tilde-prefixed executable path

- **WHEN** the configured program starts with `~/` and the home path is UTF-8
- **THEN** the probe checks and the runner starts the same expanded path

#### Scenario: Bare tilde executable name

- **WHEN** the configured program is exactly `~`
- **THEN** the probe and runner treat it as a bare executable name on `PATH`

### Requirement: Incomplete backend snapshots

A backend returning a partial snapshot SHALL set `truncated` when it exceeds
the requested item limit or its pagination cap leaves another page unfetched.

#### Scenario: Todoist page cap

- **WHEN** Todoist returns a next-page cursor on every page through its page cap
- **THEN** the returned snapshot is marked truncated, even below the requested
  item limit

### Requirement: Panel reports failed account refreshes

The native Notifications panel SHALL display the stored refresh error beside
its account name when an inbox account's latest provider poll fails. A failure
for one account SHALL remain visible while rows from other accounts continue
to render.

#### Scenario: One account fails while another has items

- **WHEN** the `work` account's latest poll failed and the `personal` account
  has inbox items
- **THEN** the panel shows a user-visible `work` refresh error
- **AND** it continues to list the `personal` account's items
