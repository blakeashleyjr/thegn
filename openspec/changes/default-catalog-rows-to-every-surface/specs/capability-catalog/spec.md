## ADDED Requirements

### Requirement: Catalog rows default to every surface

A catalog row SHALL reach every surface unless it states why not. A row that
claims fewer than all of the declarable surfaces (`Http`, `Grpc`, `Cli`,
`Mcp`) MUST carry a non-empty `restricted_because` reason, and a row that
claims all of them MUST NOT carry one. The `Plugin` surface SHALL NOT be
declared per row: a row is plugin-reachable when it has a generic HTTP route
and is not admin-scoped, not streaming (except the event feed, which is
bridged to plugins as `on_event` notifications), and not named in the
reasoned plugin exclusion list. Each plugin `host.call` SHALL still be checked
against the plugin's granted scopes with `required_scope(verb)`.

#### Scenario: A narrowed row states its reason

- **WHEN** the catalog tests inspect every row
- **THEN** each row claiming fewer than every declarable surface has a
  `restricted_because` reason and no other row has one

#### Scenario: A new row reaches plugins and MCP by default

- **WHEN** a row is built with the default constructor for a non-admin,
  non-streaming verb
- **THEN** its surfaces include `Mcp` and `Plugin`

#### Scenario: Views, actions and the greeting reach plugins and MCP

- **WHEN** a plugin or MCP client with the required scope calls `views.get`,
  `actions.list`, `actions.invoke` or `hello`
- **THEN** the call is dispatched, and a caller without the scope is refused
  naming the scope

#### Scenario: Excluded rows name their reason

- **WHEN** a plugin calls `merge.add`, `daemon.shutdown`, a `pairings.*`
  capability, `auth.ws_ticket`, `info.get` or a `sessions.layout*` capability
- **THEN** the call is refused, and `thegn api coverage --json` lists the
  capability with its plugin exclusion reason under `restricted`

### Requirement: Agent doors authorise native actions and views as the caller

The plugin `host.call` and MCP doors reach the daemon over the local-admin
control socket, so each door SHALL enforce the caller's own authority before
forwarding. `actions.invoke` SHALL require `write` plus the scope of the
capability a Catalog action maps to (`action_requirements`), SHALL be refused
when that capability is excluded from the door (the plugin exclusion list, an
MCP capability the server does not expose, including `sessions.input` without
`--allow-session-input`), and SHALL leave a denial audit record. `views.get`
SHALL be refused for user-level and unknown topics; over MCP it SHALL return
only the serving worktree's session rows and its own `panel:<path>` topic.
`hello` SHALL report the caller's own scopes. A MCP `worktree` or `session`
action target SHALL belong to the serving worktree.

#### Scenario: A write-only caller cannot invoke a Git or Admin action

- **WHEN** a plugin or MCP server holding only `write` invokes `git-fetch` or
  `sandbox-profile`
- **THEN** the call is refused naming the missing scope or the unexposed
  capability, before any daemon call

#### Scenario: An excluded capability stays excluded behind an action

- **WHEN** a plugin holding every scope invokes `sandbox-profile`
- **THEN** the call is refused, because the mapped capability is excluded from
  the plugin door

#### Scenario: Terminal input keeps its opt-in through an action

- **WHEN** an MCP server started with `--scopes write` and without
  `--allow-session-input` invokes `paste-register`
- **THEN** the call is refused before any daemon mutation, and with the flag
  set it is dispatched

#### Scenario: A user-level topic is refused

- **WHEN** a plugin or MCP client with `read` calls `views.get` for `shares`
- **THEN** it is refused and the daemon is not asked

#### Scenario: MCP view reads stay in the serving worktree

- **WHEN** an MCP client serving worktree A reads the `sessions` topic or
  `panel:<path of worktree B>`
- **THEN** the sessions reply holds only worktree A's rows and the panel read
  is refused, while `panel:<path of A>` (plain or percent-encoded) is served

#### Scenario: hello reports the caller's grant

- **WHEN** a read-only plugin or MCP server calls `hello`
- **THEN** its `scopes` list holds only the scopes that grant satisfies

## MODIFIED Requirements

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
be expressed by narrowing the row with a stated `restricted_because` reason
(or, for plugins, by naming it in the reasoned plugin exclusion list), not by
a permanent excuse. When the gap table reaches empty, the pinning test SHALL
assert it stays empty.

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

### Requirement: CI runs and job logs are readable over the control surfaces

The catalog SHALL carry two read-scoped CI rows — `ci.runs` (a worktree's
cached normalized run history with its `fetched_at` staleness) and `ci.logs`
(one cached, redacted job log with its first-failure line and
truncated/redacted indicators) — projected per the catalog's normal
surface-coverage rules: HTTP and CLI implemented (`thegn ci runs --json`,
`thegn ci logs` (with `ci log` as a compatibility alias) claim the CLI cells),
MCP implemented as parameterised state tools (`ci_runs`, `ci_logs`), plugins
reaching them through `host.call` like any routed non-admin row (scope-gated,
no per-row tag), and gRPC excused in `SURFACE_GAPS` until mirrored. Both rows
answer from the state-DB caches via the daemon —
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
