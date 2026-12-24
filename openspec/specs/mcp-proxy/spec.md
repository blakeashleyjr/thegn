# mcp-proxy Specification

## Purpose

TBD - created by archiving change add-mcp-proxy-hub. Update Purpose after archive.

## Requirements

### Requirement: One aggregated MCP endpoint per agent

thegn SHALL provide `thegn mcp proxy`, a stdio MCP endpoint that aggregates
every exposed `[mcp_servers.<name>]` upstream behind a single server: it MUST
merge upstream tool lists under namespaced names (`<upstream>__<tool>`), route
each `tools/call` to the owning upstream, and answer `initialize` with merged
capabilities — so an agent registers one thegn entry instead of one entry per
upstream. Aggregation, routing, and namespacing MUST be pure `thegn-core`
logic, unit-tested without child processes.

#### Scenario: Two upstreams, one tool table

- **WHEN** two exposed upstreams each advertise a tool named `search` and an
  agent connected to `thegn mcp proxy` requests `tools/list`
- **THEN** the reply contains `a__search` and `b__search`, each carrying its
  upstream's schema, and calling `a__search` dispatches to upstream `a`'s
  `search`

#### Scenario: Unknown tool is an error, not a passthrough

- **WHEN** an agent calls a tool name that no exposed upstream advertises
- **THEN** the proxy answers a JSON-RPC error and sends nothing to any
  upstream

#### Scenario: Invalid and batched JSON-RPC input receives an error

- **WHEN** the proxy receives a non-object JSON value or a batch array
- **THEN** it replies with `-32600` Invalid Request and a null id instead of
  silently dropping the input

### Requirement: Tool exposure is default-deny per upstream

An upstream SHALL contribute nothing to the proxy until its
`[mcp_servers.<name>.proxy]` table declares a `tools` list (glob patterns;
`["*"]` is the explicit everything opt-in). Tools not matched by the list MUST
be neither advertised nor callable through the proxy, and `thegn mcp list`
MUST show each upstream's exposed-vs-hidden tool state so the effective policy
is inspectable.

#### Scenario: Undeclared upstream is invisible

- **WHEN** a `[mcp_servers.<name>]` has no `proxy.tools` list and the proxy
  serves an agent
- **THEN** none of that upstream's tools appear in `tools/list` and calls to
  them fail, even though the upstream remains usable via direct (non-proxy)
  agent configuration

#### Scenario: Filtered tool is unreachable

- **WHEN** an upstream's `proxy.tools = ["read_*"]` and the upstream also
  advertises `delete_page`
- **THEN** `delete_page` is absent from the aggregated list and a direct call
  to `<upstream>__delete_page` is refused by the proxy

Upstream tool names are untrusted input. Both the upstream's raw tool name and
the joined `<upstream>__<tool>` name the proxy re-advertises MUST be inside the
MCP tool-name charset (`[A-Za-z0-9_.-]`, 1–128 bytes); a name failing either
check MUST be neither advertised nor callable, and is counted rather than
echoed. A direct-launch `[mcp_servers.<name>]` label that is a valid settings
key but not a valid tool-name prefix (for example `ops/docs`) therefore exposes
no proxy tools. A tool name MUST NOT claim a namespaced name inside a sibling
upstream's configured namespace: upstream `a` advertising `b__c` never shadows
upstream `a__b`'s tool `c`, whatever the processing order, and the namespace
stays reserved even when the sibling is configured but unavailable (failed
handshake or withheld context).

#### Scenario: A tool name cannot shadow a sibling upstream

- **WHEN** upstream `a` advertises a tool `b__c` and upstream `a__b`
  advertises `c`, both exposed
- **THEN** `a__b__c` routes to upstream `a__b`'s `c`, and `a`'s `b__c` is
  reported as a collision

#### Scenario: An unavailable sibling still owns its namespace

- **WHEN** upstreams `a` and `a__b` are configured and exposed but `a__b`
  fails to spawn or is withheld, and `a` advertises `b__c`
- **THEN** `a__b__c` is absent from `tools/list` and unroutable, and `a`'s
  rejected tool is counted as a collision

#### Scenario: Control characters in a tool name are refused

- **WHEN** an exposed upstream advertises a tool whose name contains a
  control character or exceeds 128 bytes
- **THEN** that tool is absent from `tools/list` and unroutable

#### Scenario: Advertised proxy names stay within the tool-name limits

- **WHEN** upstream `x` advertises a raw tool name that is valid but becomes
  longer than 128 bytes once `x__` is prepended, or a configured label such as
  `ops/docs` is proxied
- **THEN** the overlong or slash-containing tool name is absent from
  `tools/list` and unroutable

### Requirement: Upstreams are supervised, shared, and resource-bounded

When the pane daemon is enabled, upstream server processes SHALL be owned by
the daemon — one instance per (upstream, partition key) shared across all
connected agents, surviving UI detach — and `thegn mcp proxy` SHALL act as a
per-agent shim over the existing control IPC with per-connection JSON-RPC id
rewriting. Upstream argv MUST pass through the shared background wrap
(`thegn.slice` resource ceilings), and daemon unavailability MUST degrade the
shim to running upstreams in-process rather than failing the endpoint. No part
of the proxy runs on the compositor event loop.

#### Scenario: Two agents share one upstream

- **WHEN** two agents' shims connect while the daemon is running and both use
  a global-scoped upstream
- **THEN** exactly one upstream process exists and both agents' calls are
  served by it, with responses correlated back to the caller

#### Scenario: No daemon still serves

- **WHEN** the daemon is disabled or unreachable and an agent launches
  `thegn mcp proxy`
- **THEN** the shim spawns its own upstream processes and serves the same
  aggregated endpoint

### Requirement: Failing upstreams are circuit-broken, not fatal

The proxy SHALL probe upstreams lazily, on calls the breaker admits, and drive a
per-upstream-instance circuit breaker (closed → open on consecutive
failures/timeouts, open → half-open after a cooldown, half-open → closed on a
successful probe). While a breaker is open, calls to that upstream's tools
MUST fail fast with an error naming the upstream, other upstreams MUST be
unaffected, and the advertised tool table MUST NOT churn. Breaker transitions
MUST be a pure, clock-injected state machine in `thegn-core`. When an admitted
call finds the upstream's process has exited, the proxy MUST respawn it and
repeat the handshake (`initialize`, `tools/list`) before forwarding; a failed
respawn counts as a breaker failure, so respawn attempts are paced by the
cooldown. A respawn MUST NOT change the advertised tool table.

An upstream JSON-RPC error's valid 32-bit code, message, and optional `data`
MUST be forwarded without alteration. A code outside the signed 32-bit range
MUST use the proxy's generic upstream error code. When a `tools/call` request
times out, the proxy MUST make a bounded best-effort send attempt for
`notifications/cancelled` with that request id before reporting the transport
failure. The cancellation attempt MUST NOT block the shim beyond the receive
deadline. The proxy MUST NOT cancel `initialize`. If upstream startup succeeds
but reader setup fails, the proxy MUST kill and reap the child before returning.

#### Scenario: One dead upstream leaves the rest serving

- **WHEN** an upstream process wedges past its failure threshold
- **THEN** its breaker opens, its tools return fast errors naming it, and
  tools of other upstreams keep working

#### Scenario: Recovery closes the breaker

- **WHEN** an open breaker's cooldown elapses and the half-open probe succeeds
- **THEN** the breaker closes and calls flow to the upstream again

#### Scenario: A crashed upstream is respawned on the probe

- **WHEN** an upstream process exits and its breaker opens
- **THEN** after the cooldown the next call respawns it, succeeds, and
  `tools/list` is unchanged

### Requirement: Configuration changes hot-reload

`thegn mcp reload` SHALL re-read config and reconcile running upstreams via a
pure diff plan (start added, stop removed, restart changed, refilter
in-place), and the daemon SHALL also reconcile automatically within a bounded
delay of a config-file change without any new compositor work. After a
reconcile that changes the advertised tool set, the proxy MUST emit
`notifications/tools/list_changed` to connected agents.

#### Scenario: Adding an upstream needs no agent restart

- **WHEN** a user adds an exposed upstream to config and triggers reload
- **THEN** the upstream starts, the tool table grows, and connected agents
  receive `notifications/tools/list_changed`

#### Scenario: A changed Lead profile refuses the old profile

- **WHEN** `[lead] mcp_profile` changes on disk while the daemon keeps running
- **THEN** the next `mcp_proxy.profile_env` request refuses the former profile
  for the Lead and authorizes the newly configured profile against the newly
  admitted config

#### Scenario: Membership and server env changes apply to the same profile

- **WHEN** `[mcp_proxy.profiles]` membership or a member's `[mcp_servers]`
  env changes while `[lead] mcp_profile` stays the same
- **THEN** the same profile remains authorized and `mcp_proxy.profile_env`
  returns its updated membership and resolved env

#### Scenario: An undeclared Lead profile names no other profile

- **WHEN** the Lead requests its `[lead] mcp_profile` via
  `mcp_proxy.profile_env` and the profile is not declared in
  `[mcp_proxy.profiles]`
- **THEN** the request is refused without enumerating other declared profiles,
  while an admin caller keeps the full diagnostic

#### Scenario: Failed config admission refuses profile env

- **WHEN** the config reload for `mcp_proxy.profile_env` fails
- **THEN** the request is refused and does not answer from the daemon's boot
  snapshot or a retained display-only generation, and operator admission
  diagnostics (including source paths) are disclosed only to admin callers
  and never to a confined Lead

### Requirement: The proxy holds upstream credentials; agents never see them

Upstream `env` values SHALL support `env:`, `file:`, and `keyring:` secret
references, resolved only at upstream spawn inside the daemon (or standalone
shim) process. The agent-side proxy entry produced by `wire`/`emit` MUST
contain no environment block, and secrets MUST be redacted from `status`,
`list`, doctor, and log output. `keyring:` references SHALL resolve through an
OS-keyring `SecretStore` provider seam (object-safe trait, per-platform
implementations, `reserved` where unimplemented, Probe in `thegn doctor`),
managed by `thegn mcp secret set|rm|list` under a namespaced service id —
`list` naming entries, never values. On a platform whose keyring probe fails,
a `keyring:` reference MUST fail that upstream's spawn with a clear message
rather than hang or fall back to plaintext.
An environment value configured as a literal SHALL be withheld if placeholder
expansion turns it into a recognized `env:`, `file:`, or `keyring:` reference.
The diagnostic SHALL identify the upstream and environment key without
disclosing the expanded value or reference operand. Explicitly configured
secret references may still template their operands.

#### Scenario: Wired agent entry is secret-free

- **WHEN** an upstream declares `env = { API_KEY = "keyring:foo" }` and the
  user wires an agent
- **THEN** the agent's settings gain only the proxy argv — no `API_KEY`, no
  resolved value — and the upstream process receives the resolved value at
  spawn

#### Scenario: Missing keyring entry is a clean refusal

- **WHEN** a `keyring:` reference names an entry the store does not hold
- **THEN** that upstream fails to spawn with a message naming the entry and
  the `mcp secret set` remedy, and other upstreams are unaffected

### Requirement: Agent CLIs are wired by explicit, reversible command

`thegn mcp wire [--agent <kind>] [--remove]` SHALL write the single proxy
entry into supported agent CLIs' MCP settings via per-vendor adapters
(vendor-specific paths and formats confined to their implementation files).
Wiring MUST be explicit (never a side effect of launch), idempotent,
marker-tagged so thegn-managed entries are distinguishable, and MUST refuse to
modify or remove entries it did not mark. `--remove` MUST restore the settings
to their pre-wire state with respect to thegn's entries. The `[[agents]]` list
is the source of truth for which agents are wired by default.

Settings and preset writes MUST stage complete content beside the destination
and atomically replace it, preserving the existing file's permissions and
leaving the original intact if staging or replacement fails. A symlinked
settings path MUST continue to refer to its resolved regular-file target;
dangling symlinks, non-regular destinations, and read-only files MUST be
refused without replacing the destination.

#### Scenario: Wire twice, one entry

- **WHEN** `thegn mcp wire` runs twice for the same agent
- **THEN** the agent's settings contain exactly one thegn-marked proxy entry

#### Scenario: User entries are untouchable

- **WHEN** an agent's settings contain a user-authored MCP entry and
  `thegn mcp wire --remove` runs
- **THEN** only thegn-marked entries are removed

#### Scenario: Failed staged write preserves the original settings

- **WHEN** a wire or preset write cannot read or safely replace its existing
  settings file
- **THEN** the command fails and the original file and symlink remain intact

### Requirement: Wired MCP entries resolve an installed thegn binary

`thegn mcp wire` SHALL write an installed `thegn` executable found on
`PATH`, or the bare command `thegn` for launch-time `PATH` resolution. It MUST
NEVER persist an executable path inside a build tree such as `target/`.
`thegn doctor` SHALL report MCP commands declared in thegn config and in each
pipeline stage's effective Codex settings that are missing, point inside a
build tree (including through a symlink), or name a `thegn` binary older than
the running version. It SHALL resolve bare commands against executable entries
in the launch `PATH` and SHALL NOT execute an arbitrary configured MCP command
to inspect it. A bounded version probe MAY run only for a `thegn` executable in
the same verified install prefix as the running thegn.

#### Scenario: A development invocation wires the installed binary

- **WHEN** `thegn mcp wire` runs from a worktree while an installed `thegn`
  executable is available on `PATH`
- **THEN** its settings contain the installed executable path and no path
  inside the worktree's `target/` directory

#### Scenario: No installed executable is available

- **WHEN** `thegn mcp wire` runs and `PATH` has no thegn executable outside a
  build tree
- **THEN** its settings contain the bare command `thegn` for launch-time
  resolution, never a build-tree path

#### Scenario: Doctor identifies stale MCP executables in pipeline Codex settings

- **WHEN** `thegn doctor` inspects configured MCP commands or a pipeline stage's
  effective Codex settings, including a relocated `CODEX_HOME`
- **THEN** it reports missing commands, build-tree paths, and older `thegn`
  versions with a diagnostic for each affected entry

### Requirement: Upstreams partition by workspace or worktree

`[mcp_servers.<name>.proxy] scope = "global"|"workspace"|"worktree"` (default
`global`) SHALL give an upstream one instance per scope key, with
`{workspace}`, `{worktree}`, `{repo_root}`, `{worktree_root}`, and `{branch}`
placeholders expanded in that instance's env/args from the connecting shim's
worktree context (resolved from its cwd). `{worktree_root}` SHALL be the
absolute path of the connecting worktree's toplevel, independently of the
shim's current subdirectory. The scope key MUST derive
from an absolute identity — the repository's git common dir for `workspace`,
the worktree's absolute toplevel for `worktree` — never from a directory
basename, so same-named repos or worktrees in different locations never share
an instance. A connection whose context cannot satisfy an upstream's scope
MUST have that upstream withheld with an inspectable reason rather than being
served a shared or misattributed instance. Placeholder withholding
diagnostics SHALL identify the upstream, field and error category without
including template or placeholder contents.
When the repository has no commits and symbolic HEAD names an unborn branch,
`{branch}` SHALL resolve to that symbolic branch name.

#### Scenario: Two workspaces, two memory namespaces

- **WHEN** a workspace-scoped upstream templates `{workspace}` into its env
  and agents connect from worktrees of two different workspaces
- **THEN** two upstream instances run, each with its own expanded env, and
  each agent only reaches its workspace's instance

#### Scenario: Same-named repos stay partitioned

- **WHEN** agents connect from two repositories whose directories share a
  basename (for example `/a/acme` and `/b/acme`), or from worktrees named
  `main` in two repositories
- **THEN** their workspace and worktree scope keys differ, so they never
  share an upstream instance

#### Scenario: Context-less connection withholds scoped upstreams

- **WHEN** a shim starts outside any registered worktree
- **THEN** workspace/worktree-scoped upstreams are absent from its tool table
  and `mcp_proxy.status` names the reason, while global upstreams serve
  normally

#### Scenario: Filesystem preset stays at the worktree root

- **WHEN** the filesystem preset is used and its shim starts in a nested
  worktree directory
- **THEN** the upstream receives the worktree's absolute Git toplevel as its
  filesystem root

### Requirement: Proxy state is inspectable via status and doctor

`mcp_proxy.status` SHALL report, per upstream instance: running state,
partition key, breaker state, health-check recency, exposed tool count, hidden
tool count, rejected (invalid-name) tool count, collision tool count, and
withheld-connection reasons. `thegn doctor` SHALL probe each exposed upstream
(spawnability/handshake, exposed/hidden/rejected/collision tool counts against
the filter) and the keyring backend, reporting per the provider-seam Probe
contract. Diagnostics MUST carry rejected and colliding tool counts without
echoing raw invalid tool names.

#### Scenario: Doctor shows the policy and the health

- **WHEN** `thegn doctor` runs with exposed upstreams configured
- **THEN** each upstream is listed with its handshake result,
  exposed/hidden/rejected/collision tool counts, and scope, and the keyring
  backend reports available or reserved
