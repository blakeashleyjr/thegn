# capability-catalog Specification

## Purpose

thegn is driven from outside through several doors — the control HTTP/WS API, gRPC, `thegn` CLI control verbs, the MCP server and plugin host calls. The capability catalog is the one list those doors project: each host capability has a stable id, the control `Verb` whose scope policy governs it, and the surfaces it is exposed on, with per-surface coverage tests and a shrink-only list of documented gaps so the doors cannot drift apart.

## Requirements

### Requirement: One host capability catalog

`thegn-proto` SHALL define a single `CATALOG` of host capabilities in `crates/thegn-proto/src/capability.rs` (re-exported to the daemon as `thegn_core::capability`), each with a stable dotted id that follows the capability id grammar, the control `Verb` whose scope policy governs it, a one-line summary, the set of surfaces it is exposed on (`Http`, `Grpc`, `Cli`, `Mcp`, `Plugin`), the version it appeared in, and an optional deprecation note. The scope required by a capability MUST be `required_scope(verb)` — the catalog never restates policy.

#### Scenario: Every verb has exactly one catalog row

- **WHEN** the catalog tests iterate `Verb::ALL`
- **THEN** each verb maps to exactly one catalog entry and every entry's id is unique and snake-dotted

#### Scenario: Admin capabilities never reach MCP or plugins

- **WHEN** the catalog tests inspect entries whose required scope is `Admin`
- **THEN** none of them list `Mcp` or `Plugin` among their surfaces

### Requirement: Capability ids follow one grammar

Every catalog id SHALL have the form `<plural-resource>.<verb>`: exactly one
`.`, a snake_case resource from the reviewed plural-resource vocabulary in
`crates/thegn-proto/src/capability.rs` (`sessions`, `worktrees`,
`notifications`, never `session` or `notify`), and a verb from a closed set.
The vocabulary is extended only by a deliberate grammar change after reviewing
that the resource name is plural; a trailing `s` alone does not establish
plurality (`status`, `process`, and `address` are singular).
The closed set is the CRUD verbs `list`, `get`, `create`, `update`, `delete`
plus a named domain-verb allowlist: `attach`, `detach`, `input`, `run`,
`invoke`, `subscribe`, `search`, `cancel`. Synonyms of the CRUD verbs (`rm`,
`remove`, `kill`, `stop`, `clear`, `put`, `set`) MUST NOT be used. Growing the
domain-verb allowlist is a deliberate change to this requirement. A catalog
unit test SHALL reject any id outside the grammar. Ids that predate the
grammar SHALL be listed in a shrink-only allowlist inside that test: a new
violating id fails the catalog test, and an allowlist entry that no longer
names a violating catalog id also fails, so the list only shrinks. Because ids
are never renamed in place, an allowlisted id is retired by adding a
grammatical row and keeping the old id as a deprecated alias until it is
removed.

#### Scenario: A new id outside the grammar fails the catalog test

- **WHEN** a catalog row is added whose id has no `.`, a singular resource, or
  a verb outside the closed set, and it is not in the allowlist
- **THEN** the grammar test fails naming the id and the rule it breaks

#### Scenario: A stale allowlist entry fails the catalog test

- **WHEN** an allowlisted id is removed from the catalog or now satisfies the
  grammar
- **THEN** the grammar test fails asking for the entry to be removed

### Requirement: Each surface covers the catalog or documents the gap

Each external surface SHALL be a projection of the catalog: the control HTTP
router MUST be built from a `ROUTES` table keyed by capability id; gRPC
methods, CLI verbs, MCP tools and plugin host-calls MUST each carry a table
mapping to capability ids. A `SURFACE_GAPS` list SHALL record every
(capability, surface) pair a surface does not implement, with a reason, and it
MUST only shrink — enforced by a committed shrink-only allowlist
(`test/surface-gaps-ratchet.txt`, one line per excused pair) pinned against
`SURFACE_GAPS` by a unit test, so adding an excuse fails the build until the
file grows a line with a written reason. `SURFACE_GAPS` SHALL hold only
temporary debt: a surface a capability is deliberately never exposed on MUST
be expressed by narrowing the row's declared surface set, not by a permanent
excuse. When the gap table reaches empty, the pinning test SHALL assert it
stays empty.

#### Scenario: An unrouted capability fails the build

- **WHEN** a capability lists `Http` among its surfaces but no `ROUTES` entry
  carries its id and no `SURFACE_GAPS` entry excuses it
- **THEN** the HTTP coverage test fails naming the capability

#### Scenario: A stale gap fails the build

- **WHEN** a `SURFACE_GAPS` entry names a (capability, surface) pair that the
  surface now implements
- **THEN** the coverage test fails asking for the entry to be removed

#### Scenario: A route for an unknown capability fails the build

- **WHEN** a `ROUTES` entry names an id not present in the catalog
- **THEN** the coverage test fails

#### Scenario: A new excuse fails until the ratchet file grows

- **WHEN** a `SURFACE_GAPS` entry is added without a matching line in
  `test/surface-gaps-ratchet.txt`
- **THEN** the ratchet test fails naming the unratcheted excuse

#### Scenario: A burned excuse must leave the ratchet file

- **WHEN** a `SURFACE_GAPS` entry is removed but its ratchet line remains
- **THEN** the ratchet test fails asking for the line to be deleted

#### Scenario: An empty gap table is pinned empty

- **WHEN** `SURFACE_GAPS` is empty and a change reintroduces an excuse
- **THEN** the pinning test fails — full coverage is the ratcheted floor, not
  an aspiration

### Requirement: Worktrees are listable over the control API

The control API SHALL expose `GET /v1/worktrees` (capability `worktrees.list`, read scope) returning the worktrees registered with thegn (path, branch, repo root, remote location descriptor), sourced from the state DB off the render loop.

#### Scenario: List worktrees with a read token

- **WHEN** a client with `read` scope calls `GET /v1/worktrees`
- **THEN** it receives the registered worktrees as JSON

#### Scenario: Under-scoped list is refused

- **WHEN** a client whose token lacks `read` scope calls `GET /v1/worktrees`
- **THEN** the request is rejected before any DB read

### Requirement: Embedded app tiles register through a table

The host SHALL construct embedded app tabs from a static `APP_BUILDERS` registry (id, label, enabled-predicate, builder) rather than hard-coded per-app arms, so adding a tile means adding one registry entry.

#### Scenario: Registry ids are valid tab ids

- **WHEN** the registry test runs
- **THEN** every builder id is unique and every id appears in the effective `[apps]` tab order when its enabled-predicate holds

### Requirement: Coverage is reportable per surface

`thegn api coverage` SHALL print, per surface, the counts of implemented,
stub, excused and declared capabilities plus the list of excused pairs with
their reasons, computed from the catalog and the surfaces' own implementation
tables by pure `thegn-proto` catalog logic; `thegn` doctor SHALL print a one-line
summary (cells implemented / declared, gap count). The JSON coverage document
SHALL also report the current counts of the `api-bypass`, `frontend-db`,
`frontend-git`, `cli-direct-connect`, `gui-direct-io` and `gui-route-literal`
dogfooding ratchets. The command is local introspection like `thegn api list`
and requires no daemon.

#### Scenario: The ledger reflects the tables

- **WHEN** `thegn api coverage` runs
- **THEN** each surface's counts equal what the per-surface coverage tests
  compute, and every excused pair is listed with its recorded reason

#### Scenario: Dogfooding ratchets are visible

- **WHEN** `thegn api coverage --json` runs
- **THEN** it includes a count for each dogfooding ratchet

### Requirement: Proxy control operations are catalog rows

The catalog SHALL carry `mcp_proxy.status` (read scope) and
`mcp_proxy.reload` (write scope), each mapped to its own control `Verb` and
projected on the `Cli`, `Http`, and `Grpc` surfaces per the catalog's
coverage contract. The tools of aggregated third-party upstreams MUST NOT be
minted as catalog rows — the catalog governs thegn's own capabilities; the
proxy's default-deny filter governs the third-party surface.

#### Scenario: Status reads, reload writes

- **WHEN** a control client with only `read` scope invokes the two proxy
  capabilities
- **THEN** `mcp_proxy.status` succeeds and `mcp_proxy.reload` is refused
  before any config re-read

#### Scenario: Upstream tools never enter the catalog

- **WHEN** the catalog tests run with proxy upstreams configured
- **THEN** no catalog row corresponds to an aggregated upstream tool

### Requirement: Stub capabilities remain truthful

A catalog row whose implementation unconditionally answers `Unimplemented`
SHALL carry a `stub` marker and appear distinctly in introspection while it is a
short-lived compatibility bridge. Removing the last `Unimplemented` answer for
a row MUST remove its marker. A capability with no provider or success path
MUST NOT remain indefinitely as a stub: it SHALL be removed until a complete
implementation exists. Because no browser-automation provider or success path
exists, the `browser.drive` catalog row, verb, and transport projections MUST
be absent. Reintroducing the id requires at least one complete provider-backed
implementation and the usual surface coverage.

#### Scenario: browser.drive is not advertised

- **WHEN** clients enumerate capabilities or generated public schemas
- **THEN** `browser.drive` is absent rather than discoverable as an operation
  that always returns `Unimplemented`

#### Scenario: Working preview remains visible

- **WHEN** clients inspect the preview surface after the removal
- **THEN** implemented preview discovery/open/fetch capabilities retain their
  existing catalog and behavior

### Requirement: CI runs and job logs are readable over the control surfaces

The catalog SHALL carry two read-scoped CI rows — `ci.runs` (a worktree's
cached normalized run history with its `fetched_at` staleness) and `ci.logs`
(one cached, redacted job log with its first-failure line and
truncated/redacted indicators) — projected per the catalog's normal
surface-coverage rules: HTTP and CLI implemented (`thegn ci runs --json`,
`thegn ci logs` (with `ci log` as a compatibility alias) claim the CLI cells), MCP implemented as
parameterised state
tools (`ci_runs`, `ci_logs`), and gRPC/plugin excused in `SURFACE_GAPS` until
mirrored. Both rows answer from the state-DB caches via the daemon —
unparseable cache rows are skipped, and a `ci.logs` cache miss falls back
to a provider fetch on the daemon's blocking provider lane. Their scope is
`required_scope(verb)` like every row; no second
policy table. `ci.logs` arguments SHALL default so that a call naming only a
worktree resolves to the latest failed run's first failing job.

#### Scenario: An MCP agent reads the latest failure with one call

- **WHEN** an MCP client with the read scope calls `ci_logs` with only a
  worktree argument
- **THEN** it receives the latest failed run's first failing job's redacted
  cached log with its first-failure line, or a provider fetch result on a
  cache miss

#### Scenario: Scope gating matches the catalog

- **WHEN** a client whose token or `--scopes` grant lacks the read scope
  calls `ci_runs` or `ci_logs` on any surface
- **THEN** the call is refused naming the missing scope, per the same
  `required_scope` table every door checks

#### Scenario: A cache miss fetches the log off the daemon event loop

- **WHEN** `ci.logs` is requested for a job that is not in the cache
- **THEN** the daemon fetches the log on its blocking provider lane, keeping
  provider I/O off the event loop

### Requirement: The Lead capabilities are cataloged with fixed scopes

The catalog SHALL contain `overview.get`, `notifications.list`,
`notifications.ack`, `automations.put`, `automations.rm`, `automations.enable`,
`automations.runs`, `approvals.list`, `approvals.request`, `approvals.resolve`
and `merge.drain`. Reads SHALL require Read scope, writes Write scope,
`approvals.resolve` Admin scope and `merge.drain` MergeAdd scope. All HTTP routes
SHALL be `POST` with a JSON body.

With a `workspace` filter, `overview.get` SHALL scope every worktree-bound
section to that workspace's worktrees: notification totals SHALL count only
their unread notifications, and queue rows bound to no worktree SHALL be
omitted. Without a filter, global totals and every queue row SHALL pass.

#### Scenario: A workspace-filtered overview hides other workspaces' counts

- **WHEN** `overview.get` is called with `workspace` set
- **THEN** `notifications` counts only that workspace's worktrees' unread
  notifications and `pr_queue` holds no row without a worktree

`notifications.list` SHALL compute `unread_total` independently of the request's
filters and row limit, from the same database snapshot as its returned rows.
`overview.get` SHALL evaluate pending approvals with the configured
`pipeline.supervisor.approval_ttl_secs`. When validating a lane approval request,
an unreadable dispatch checkout SHALL not prevent an exact full-commit match at
another readable lane for the same issue and stage.

#### Scenario: Notification filters do not change the unread total

- **WHEN** `notifications.list` requests one kind with a limit of one while
  other unread notifications exist
- **THEN** `unread_total` counts every unread notification, regardless of kind,
  worktree, date and row limit

#### Scenario: Overview uses the configured approval age bound

- **WHEN** `overview.get` finds an unread request with a matching approval and
  `pipeline.supervisor.approval_ttl_secs` is zero
- **THEN** it omits that request as live under the configured no-age-bound TTL

#### Scenario: A missing dispatch checkout does not block a matching lane

- **WHEN** a lane approval request matches a readable checkout's exact full
  `HEAD`, and another matching dispatch refers to a missing checkout
- **THEN** the request succeeds

#### Scenario: Resolving an approval needs Admin

- **WHEN** a Write-scoped caller invokes `approvals.resolve`
- **THEN** the call is refused for insufficient scope

### Requirement: Outward approvals show sanitized previews and bounded issue ids

An outward approval (`issues.comment` or `issues.update`) SHALL show the owner a
trusted description of the form `<cap> on <target>: <excerpt>`, built from the
call itself rather than the requester's reason. In both the description and the
`outward:<target>` issue id, terminal-sensitive controls and selected format
characters (bidi overrides and isolates, zero-width marks, line and paragraph
separators) SHALL be replaced with spaces, and the issue id SHALL be bounded to
fit the approval id length limit. The shared sanitizer deliberately preserves
joiners and ordinary RTL letters, so it does not replace every Unicode format
character or guarantee that all text displays in stored order. The approval
digest SHALL still bind the original, unsanitized target and body, so any
change to either is a different approval.

#### Scenario: A hostile target or comment is sanitized in the approval preview

- **WHEN** the Lead requests an outward approval whose target or comment carries
  a control character, bidi override, zero-width mark, or line separator
- **THEN** the owner-facing preview and `outward:` issue id replace those
  characters with spaces, the preview and id stay bounded, and the digest still
  changes if the original target or body changes

### Requirement: notifications.ack preserves approval requests

`notifications.ack` SHALL NOT mark an approval-request row (an
`agent_attention` row with a well-formed `approval:` source ref) read, whether
it names the row's `id`, its `worktree` or `all`. This requirement applies to
`notifications.ack`; the human inbox clear has its own attention handling.

#### Scenario: The Lead acks a pending request

- **WHEN** a Write-scoped caller invokes `notifications.ack` with `{all: true}`
  while an approval request is pending
- **THEN** the request stays unread and listed by `approvals.list`

### Requirement: Approval keys canonicalize commit SHA case

Every approval key (the request's source ref, the recorded grant and the push
nonce) SHALL be built from the lower-case commit sha, so a request and its
decision match whatever hex case either used.

#### Scenario: A request and its decision differ in SHA case

- **WHEN** a request names an upper-case commit sha and `approvals.resolve`
  names the same sha in lower case
- **THEN** the request row is retired and its push nonce is voided

### Requirement: Lead-authored rules are limited to two actions

A rule with `origin = lead` SHALL be refused at put time and at evaluation unless
its action is `notify.push` or `sessions.open`. Config rules MUST NOT be
removable or togglable; those calls SHALL answer Conflict.

#### Scenario: A Lead rule asks for merge.add

- **WHEN** `automations.put` carries an action of `merge.add`
- **THEN** the put is refused and nothing is stored
