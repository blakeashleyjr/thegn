# mcp-servers Specification

## Purpose

Declaring, acquiring (grant-checked), and inspecting user-configured MCP
servers; thegn emits them as a standard `mcpServers` settings block that a
user's coding agents can consume.

## Requirements

### Requirement: Users declare MCP servers agents consume

thegn SHALL let users declare MCP servers in config (`[mcp_servers.<name>]`)
with a launch command, arguments, and environment, and MUST emit them as a
standard `mcpServers` settings block (`thegn mcp emit`) that a coding agent's
settings can consume.

#### Scenario: A declared server appears in the settings block

- **WHEN** a `[mcp_servers.<name>]` is configured with a launch command and the
  settings block is built
- **THEN** the block contains an `<name>` entry with its command, args, and env

#### Scenario: Arguments are never promoted to the program

- **WHEN** a `[mcp_servers.<name>]` declares `args` but no `command`
- **THEN** the settings block omits it and the proxy withholds it, rather than
  launching its first argument as the program

### Requirement: MCP server binaries are acquired via the resolver, grant-checked

thegn SHALL acquire a declared server's binary through the shared managed-tool
resolver only when the server's declared grants permit that acquisition, and MUST
otherwise refuse with a clear message naming the missing grant. This applies when
a server specifies an acquisition `source` (npm or cargo; a GitHub-release
source is not declarable for MCP servers). An
optional `source.bin` SHALL select the installed executable; when omitted or
blank, it defaults to the `[mcp_servers.<name>]` key. The effective value MUST
be one filename, and installed-binary currentness checks MUST use that value.

#### Scenario: Grant approval permits acquisition but does not bypass containment

- **WHEN** `thegn mcp install <name>` runs for a server whose grants cover its
  source acquisition and a verified managed copy already exists
- **THEN** the existing binary is reused via the resolver and remains pinned

#### Scenario: Fresh registry install requires the interactive unsafe option

- **WHEN** a fresh npm or Cargo registry-backed acquisition runs in contained
  mode, even when its source grant is present
- **THEN** its offline installer fails because the private npm/Cargo cache is
  unseeded; an interactive `thegn mcp install <name> --unsafe-host-install`
  is required to run that registry install without containment

#### Scenario: Source selects a differently named executable

- **WHEN** `source.bin` is set to an executable name that differs from the
  server key
- **THEN** install checks and reports that executable under the managed tool
  directory, and an already-current copy is reused

#### Scenario: Ungranted acquisition is refused

- **WHEN** a server's source acquisition is not covered by any declared grant
- **THEN** thegn refuses the install and names the missing capability

### Requirement: Source-backed MCP server names follow managed installer policy

Config validation SHALL reject a source-backed `[mcp_servers.<name>]` unless
the name is 1–64 ASCII letters, digits, `.`, `_` or `-`, and starts with an
ASCII letter or digit. The server name is used as the managed tool name and
install directory under `~/.thegn/tools`; the installer SHALL enforce the same
policy before probing install paths. Source-less names are JSON settings keys
and are not subject to this install-name policy.

#### Scenario: An unsafe source-backed name is refused

- **WHEN** config declares a source-backed `[mcp_servers."-worker"]`
- **THEN** config validation reports the install name as invalid

#### Scenario: A direct-launch label remains a settings key

- **WHEN** config declares a source-less `[mcp_servers."ops/docs"]` with a
  launch command
- **THEN** settings include `ops/docs` as the server key without applying the
  install-name policy

### Requirement: MCP stdio validates JSON-RPC requests before notification suppression

The docs MCP stdio server SHALL return `-32600 Invalid Request` for invalid
JSON values, including invalid envelopes without an `id`, and SHALL echo a
string, number or null `id` when valid. It SHALL suppress valid notifications
without an `id`. A valid `ping` request SHALL receive a successful response
with an empty result.

#### Scenario: Invalid request and notification responses

- **WHEN** stdio receives `{}`, a request with `jsonrpc` set to `1.0`, a valid
  `notifications/initialized` notification, and a valid `ping` request
- **THEN** it returns `-32600` for both invalid values, emits no notification
  response, and answers `ping` with `{}`

### Requirement: Declared servers and grants are inspectable

`thegn mcp list` SHALL list declared servers with their launch spec and grants,
`thegn mcp emit` SHALL print the `mcpServers` settings block, and `thegn
doctor` SHALL report declared servers and their grants.

#### Scenario: list and doctor surface declared servers

- **WHEN** MCP servers are declared and `thegn mcp list` (or `doctor`) runs
- **THEN** each server is shown with its command and its declared grants

### Requirement: A declared server can opt into the proxy

`[mcp_servers.<name>]` SHALL accept a `proxy` subtable — `tools` (glob list;
required for any exposure; `["*"]` is the explicit everything opt-in) and
`scope` (`global`|`workspace`|`worktree`, default `global`) — declaring how
the mcp-proxy capability exposes the server. Absence of the subtable (or of
`tools`) MUST leave the server fully out of the proxy while remaining
available for direct `mcp emit` consumption. Every key MUST be documented in
`config/config.toml.example`.

#### Scenario: Declaration without exposure

- **WHEN** a server is declared with no `proxy.tools`
- **THEN** `thegn mcp emit` still includes it, and the proxy excludes it

### Requirement: Server env and args support worktree-context placeholders

Declared server `env` values and `args` SHALL support `{workspace}`,
`{worktree}`, `{repo_root}`, `{worktree_root}` (the connecting worktree's
absolute toplevel), and `{branch}` placeholders, expanded from the
consuming connection's worktree context when the server is proxy-scoped.
Expansion MUST be a pure core function; a placeholder that cannot be resolved
for a given context MUST cause the server to be withheld from that context
(never launched with a literal `{...}` or an empty expansion).

#### Scenario: Unresolvable placeholder withholds, never garbles

- **WHEN** a server's env references `{workspace}` and the connecting context
  has no workspace
- **THEN** the server is not launched for that context and the reason is
  inspectable

### Requirement: Curated presets ship as data

`thegn mcp preset list` SHALL enumerate presets embedded with the binary and
`thegn mcp preset show <name>` SHALL print a vetted `[mcp_servers.<name>]`
block — a launch command whose package spec pins an exact version (or a
`source` acquisition pinned to an exact version), least-privilege `grants`, a
default `proxy` exposure, and a comment noting external requirements (API keys,
container runtime). Pinning the top-level package binds the package name and
version; it does not claim to pin transitive dependency resolution, which
follows the package manifest's own constraints. A preset declaring
`scope = "workspace"` MUST provide enforced per-workspace isolation rather
than relying only on a placeholder-expanded default. `--write` MUST append the
printed block to the user config only after printing it; presets MUST never
modify config otherwise. The curated set SHALL include memory-category presets,
of which at least one MUST be fully local (no API key, no network at runtime),
and presets are references — thegn MUST NOT bundle, vendor, or hard-depend on
any preset's software.

#### Scenario: Preset is print-first

- **WHEN** `thegn mcp preset show <name>` runs without `--write`
- **THEN** the TOML block is printed and no file is modified

#### Scenario: A local-only memory preset exists

- **WHEN** the preset list is enumerated
- **THEN** at least one memory preset declares no API-key requirement and a
  source runnable offline once installed

### Requirement: The Lead tools are served over MCP except approval resolution

`thegn mcp serve` SHALL expose the Lead capabilities as tools, and SHALL NOT
expose `approvals.resolve`. The Lead's server SHALL use a host-minted scoped
pairing token on a dedicated loopback listener that is not local-admin, started
only when `[lead]` is configured.

#### Scenario: No Lead configured

- **WHEN** `[lead]` is absent
- **THEN** no listener, thread or timer for the Lead exists

#### Scenario: Resolve is not a tool

- **WHEN** the Lead lists its MCP tools
- **THEN** no approval-resolving tool appears

### Requirement: State tool results are scoped, redacted, bounded and typed

`thegn mcp serve` SHALL return state tool results in the standard MCP
`content` text envelope containing JSON. When a state tool accepts a
`worktree` argument, a read tool SHALL reject a target outside its startup-
resolved worktree (except `worktrees.list`, which is an inventory). Authorized
state writes SHALL continue through daemon authorization. Session listings and
terminal searches SHALL include only sessions belonging to the resolved
worktree; wait and snapshot calls SHALL verify session membership before
reading output; searches SHALL NOT accept workspace-wide scope. State payloads SHALL
pass through the canonical secret redactor before serialization. A
payload above the fixed 64 KiB encoded MCP result limit SHALL return valid
JSON with `truncated: true` while retaining each tool's documented JSON paths
and field types; session-list rows and encoded terminal payloads SHALL be
trimmed as complete units. State-fetch failures SHALL preserve their stable
control error class in the JSON-RPC error code. Calls for unknown tool names
SHALL return JSON-RPC `-32601`; known tools hidden by policy SHALL return
`-32001`.

#### Scenario: State call cannot cross worktree boundary

- **WHEN** a state tool is called with a different worktree than the server's
  resolved worktree
- **THEN** the call is denied before fetching state

#### Scenario: Session reads stay in the resolved worktree

- **WHEN** the server lists or searches terminal sessions
- **THEN** results include only the resolved worktree and workspace-wide
  session search is denied

#### Scenario: Session output reads stay in the resolved worktree

- **WHEN** the server waits on or snapshots a session outside its resolved
  worktree
- **THEN** the request is denied before reading session output

#### Scenario: Workspace overlay clamps the MCP serve scopes

- **WHEN** the global `[mcp.serve]` ceiling grants `read` and `write`, and the
  startup worktree's trusted `[workspace.<slug>.mcp_serve]` grants only `read`
- **THEN** `thegn mcp serve` exposes only read-scope state tools, with the
  workspace overlay as the reported clamp

#### Scenario: Workspace ceiling follows the verified checkout identity

- **WHEN** a trusted workspace binding names a checkout root and the server
  starts from a linked worktree, a checkout with a separate Git directory, or
  an alias path to that checkout
- **THEN** the binding still clamps the effective scopes, and a refused overlay
  or an unverifiable checkout identity fails closed rather than retaining a
  wider grant

#### Scenario: Absent workspace scope field keeps the default grant

- **WHEN** a workspace block has no `mcp_serve.scopes` field and no other level
  configures a ceiling
- **THEN** the effective grant remains the built-in read-only default rather
  than being disabled by an unbound legacy block

#### Scenario: State output is redacted and bounded

- **WHEN** a state response contains a value under a sensitive key or exceeds
  the MCP response limit
- **THEN** secret values are masked and oversized responses report
  `truncated: true` in valid JSON

#### Scenario: Unknown state tool is typed

- **WHEN** a caller names a tool not advertised by the server
- **THEN** the server returns JSON-RPC error code `-32601`
