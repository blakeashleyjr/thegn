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
- **AND** a failed notification write leaves the account cursor and seen-set
  unadvanced so the item remains eligible on replay

### Requirement: Untrusted items and secret custody

Every item field SHALL be sanitized and length-capped, and item text SHALL never
become a command, environment value, path, scope, rule, autonomy level or
approval. Credentials SHALL be secret references resolved in the daemon, and a
literal `token` or `password` SHALL fail validation.

#### Scenario: Literal token

- **WHEN** an account sets `token = "abc"`
- **THEN** `config validate` refuses it

### Requirement: Command environment entries are valid

For a `command` account, each environment key SHALL be non-empty and contain
neither `=` nor NUL, and each environment value SHALL contain no NUL. Config
validation SHALL refuse an account that violates any of these rules.

#### Scenario: Invalid command environment entry

- **WHEN** a command account has an empty environment key, a key containing
  `=`, a key containing NUL, or a value containing NUL
- **THEN** `config validate` refuses the account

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

#### Scenario: Todoist repeats a task across pages

- **WHEN** Todoist returns the same task id on multiple pages
- **THEN** the snapshot contains that task once and a duplicate does not count
  toward the item limit

#### Scenario: Repeated Todoist refresh

- **WHEN** the daemon first sees a Todoist task after its account baseline,
  notification routing records its row, and the daemon refreshes it again
- **THEN** one durable inbox row and one new-item event exist for that task

#### Scenario: Todoist rate limit recovers

- **WHEN** Todoist returns HTTP 429 and a later account refresh succeeds
- **THEN** the failed refresh is transient and the successful refresh returns
  its tasks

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

### Requirement: Fetches honour the account's limits

The timed backend I/O for one account fetch, whether by the daemon or by
`thegn inbox test`, SHALL end within the account's `timeout_secs`, however
many requests or pages it takes. Synchronous secret resolution may complete
before the runtime can observe timeout expiry. Every implemented kind SHALL
return up to `max_items` items (1 to 500).
A `command` account whose configured `cwd` is not a directory SHALL fail to
start and its probe SHALL report it unavailable, rather than running in the
daemon's directory. An IMAP account using `LOGIN` SHALL send non-ASCII
credentials as literals; `AUTHENTICATE PLAIN` continues to use its base64
SASL payload. A non-ASCII mailbox name SHALL use modified UTF-7. An IMAP
error SHALL name the command and at most a recognized protocol response-code
word, never unrecognized server text or a server-echoed credential. The
sender display SHALL use only the first mailbox and ignore comments when
identifying its address or display name. A command stream that exceeds the subprocess
output bounds SHALL fail as incomplete. Dropping a command fetch future SHALL
terminate the command's process group, reap the direct child, and publish no
partial page.
A `command` item's optional fields (`title`, `url`, `from`, `labels`, `due`,
`updated_at`, `priority`) SHALL accept `null` as omitted; a non-null value of
the wrong type SHALL fail the run. An item `id` SHALL be a string: a non-string
`id` SHALL fail the run, while a missing or empty string `id` SHALL drop that
item without failing the run.
An IMAP `UID FETCH` SHALL request at most 8192 octets of the `From`, `Subject`
and `Message-ID` headers per message, so one oversized header cannot fail the
poll. A truncated `From` or `Subject` SHALL keep its available prefix; an
incomplete `Message-ID` SHALL be treated as unavailable rather than linked.

#### Scenario: Null optional command item fields

- **WHEN** a `command` backend prints an item whose `title`, `url`, `from` or
  `labels` is `null`
- **THEN** the fetch reads that field as omitted and keeps the item

#### Scenario: Command item ids

- **WHEN** a `command` backend prints an item with a missing or empty string
  `id`
- **THEN** that item is dropped and the run succeeds
- **AND** a non-string `id`, including `null`, fails the run

#### Scenario: Oversized IMAP headers

- **WHEN** a message's `From`, `Subject` or `Message-ID` header exceeds 8192
  octets
- **THEN** the IMAP fetch requests only the first 8192 octets of those headers
  and still returns the item
- **AND** a truncated `From` or `Subject` uses its available prefix

#### Scenario: Truncated IMAP Message-ID

- **WHEN** the 8192-octet header prefix ends inside a `Message-ID` value
  before its closing `>`
- **THEN** the item has no message link
- **AND** a complete `Message-ID` in the fetched prefix still produces the
  Gmail link

#### Scenario: Endless pagination

- **WHEN** a Todoist server keeps returning a next cursor and `thegn inbox
test` runs against it
- **THEN** timed backend I/O fails with a timeout no later than the account's
  `timeout_secs`, including all pagination

#### Scenario: Echoed IMAP response code

- **WHEN** an IMAP server rejects authentication with a credential echoed as
  the bracketed response-code word
- **THEN** the authentication error does not contain the credential and only
  a recognized response-code constant may be rendered

#### Scenario: First mailbox sender display

- **WHEN** an IMAP `From` header contains multiple mailboxes or an angle
  address inside a comment
- **THEN** sender display uses the first mailbox and ignores comment text

#### Scenario: Misspelled cwd

- **WHEN** a `command` account sets `cwd` to a path that does not exist
- **THEN** its fetch fails with `cwd not found` and its probe is unavailable

#### Scenario: Oversized command output

- **WHEN** a command writes a line beyond the subprocess output limit
- **THEN** the fetch fails as incomplete instead of returning a partial page

#### Scenario: Cancelled command fetch

- **WHEN** the daemon cancels a command fetch by dropping its future
- **THEN** the command's process group is terminated, its direct child is
  reaped, and no partial page is published
