---
id: agent-integrations
title: What each coding agent gets
order: 7
parent: workflows
---

# What each coding agent gets

thegn hosts any terminal coding agent, but the agents it knows by name get
more: a launch form for `thegn agent run` and pipelines, skills that teach the
agent thegn's workflow, an MCP connection to thegn's own help and state, and
login sync in remote environments when the provider's credential policy allows
it. This page lists what each agent gets and the one command that finishes the
setup.

## The one command

```sh
thegn mcp wire
```

writes two entries into the MCP settings of each supported agent with an MCP
client that you configured in `[[agents]]` or installed for you. Pi has no MCP
client; `wire` manages its lifecycle extension separately:

- `thegn-serve` runs `thegn mcp serve`: the agent can search thegn's help
  pages, read your configuration with secrets masked, and list sessions,
  worktrees and the merge queue. Its scopes come from `[mcp.serve] scopes`
  (read-only when unset), clamped-only by the active
  `[profiles.<p>.mcp_serve]` and the startup worktree's trusted
  `[workspace.<slug>.mcp_serve]` ceiling, each time the agent starts it. With
  `git` scope it can create worktrees; with `write` scope it can dispatch a
  configured agent to a worktree. An explicit `env` or `exec_env` is accepted only when its
  `[env.<name>]` is listed in `[mcp.serve] allowed_envs`; the default is empty.
  Searching pane output is disabled by default because it can contain private
  text. Enable `[mcp] terminal_search = true` to expose `sessions_search`;
  calls still require `read` scope, and matching lines pass through the log
  redactor and the daemon's result limits. State tools that accept a worktree
  are limited to the worktree where `thegn mcp serve` starts; other targets
  are denied. Session listings and searches show only that worktree's
  sessions. State results also use the standard MCP text response, mask
  secret fields, and flag payloads over the response limit.
- `thegn` runs `thegn mcp proxy`, the hub for the third-party servers you opt
  in under `[mcp_servers.<name>.proxy]`. See [[cli]].

The filesystem MCP preset uses the connecting worktree's Git toplevel as its
root, even if the proxy starts from a nested directory inside that worktree.

Both entries hold a command and its arguments only; no secret is ever written
into an agent's settings. Each is marked as thegn's, running the command again
changes nothing, and `thegn mcp wire --remove` takes exactly those entries out
again. An entry with the same name that you wrote yourself is never changed or
removed, and a settings file thegn cannot parse is left alone. Wire one agent
with `--agent <kind>`. Wiring uses an installed `thegn` found on `PATH`, or the
bare command `thegn` for launch-time lookup; it never stores a worktree
`target/` path. `thegn doctor` reports missing MCP commands and build-tree
paths from thegn config and each pipeline stage's effective Codex settings
(including a relocated `CODEX_HOME`). It checks executable candidates in the
launch `PATH`, follows symlinks when checking build paths, and uses a bounded
version probe only for a thegn binary in the running installation's verified
prefix to flag older binaries.

The same command also writes lifecycle hooks, so the [[sidebar]] and attention
queue hear from the agent itself instead of guessing: Claude gets a `Stop` and
a `Notification` hook in `~/.claude/settings.json`, Codex a `notify` line in
`config.toml`. Each calls `thegn agent hook`, which tells the daemon a turn
finished or the agent needs you, and prints nothing. For pi, thegn installs or
updates its marked extension at `$PI_CODING_AGENT_DIR/extensions/thegn-agent-state.ts`
(or `~/.pi/agent/extensions/thegn-agent-state.ts`); `thegn mcp wire --remove`
removes an intact managed copy. The extension reports run starts, settled
completion, blocking extension prompts, and recognized provider failures. A
user-owned, symlinked, or edited extension is preserved. A hook or `notify` you wrote yourself is
never replaced; Codex runs only one notifier, so thegn skips it and says so.
The welcome tour offers the Claude and Codex wiring with one key (`w`) on its
agents step and writes nothing until you press it. If you finished the tour
before agents were wired, thegn asks once at a later start; either answer is
remembered and the answer is never asked again.
Remote Sprites and Vercel integrations run independently of host login sync.
Pi 1.8.0 and later gets both MCP entries through an in-sandbox resolver; other
agents have stale thegn-managed MCP entries removed from carried settings.

For Codex agent sessions on a confirmed provider VM, the VM is the command
isolation boundary, so thegn selects Codex's unrestricted command sandbox for
that launch while keeping Codex's approval policy. The launch summary reports
when this policy was applied; local, SSH, Kubernetes, fallback, and unconfirmed
provider launches keep the configured Codex sandbox. Claude's launch settings
are unchanged, though Claude user settings may independently enable its bash
sandbox.

Hermes keeps its servers in `~/.hermes/config.yaml` (or `$HERMES_HOME`) under
`mcp_servers:`. thegn edits that file as text, so your comments, key order and
quoting stay byte for byte; each thegn entry has a `# x-thegn-managed` comment
above it. A `mcp_servers` written as an inline `{}` mapping or a list is left
alone, and `wire` tells you why. These paths follow Hermes's documented layout
and have not been checked against every release.

Codex keeps its servers in `~/.codex/config.toml` (or `$CODEX_HOME`), which
thegn edits in place: your comments and tables stay as they were, and thegn's
tables carry a `# x-thegn-managed` comment.

## Per agent

| Agent                   | Launch and pipelines | Skills seeded     | `thegn mcp wire`                                   | Remote install |
| ----------------------- | -------------------- | ----------------- | -------------------------------------------------- | -------------- |
| Claude Code             | yes                  | `.claude/skills/` | `~/.claude.json`                                   | yes            |
| Codex                   | yes                  | `.agents/skills/` | `~/.codex/config.toml`                             | yes            |
| pi                      | yes                  | `.pi/skills/`     | managed extension; `~/.pi/agent/mcp.json` (1.8.0+) | yes            |
| Hermes                  | interactive only     | remote only       | `~/.hermes/config.yaml`                            | yes            |
| Gemini CLI, Cursor, Amp | interactive only     | no                | yes                                                | no             |
| Windsurf, VS Code, Zed  | not a terminal agent | no                | yes                                                | no             |
| Aider                   | yes                  | no                | no                                                 | no             |

Every agent, named or not, gets the same activity tracking in the [[sidebar]]
(working, waiting, finished), the automatic build route for a project with
`route = "auto"`, and the model proxy when its `[[agents]]` entry sets
`route_via_proxy`. An agent that prints the terminal notification sequences
(`OSC 9` or `OSC 777`) raises a hand in the sidebar the moment it needs you.
For `OSC 9`, numeric text such as `42` remains notification text; ConEmu's
single-digit compatibility parameters and command IDs `10`–`12` remain control
sequences.

## The skills

When `[skills] enabled = true`, each new worktree gets the shipped skills in
its agents' native folders. The `thegn` skill is the everyday guide: how to
see where the agent is (`thegn info`, `thegn env show`), how builds and tests
reach the project's runner (`thegn job route`), how to land or queue the
branch, how to ask you for attention (`thegn notify push`), how to start a
helper agent (`thegn agent run`), and what the sandbox will refuse. See
[[skills]] for the full list and how to add your own.

## Remote environments

A Sprites or Vercel environment installs Claude Code, Codex, pi and Hermes.
Sprites syncs host login files only when its `model_credentials` policy grants
them; Vercel strips host login-sync steps. Provisioning removes thegn-managed
MCP entries from carried settings for agents other than pi and seeds the
`thegn` skill when `[skills] enabled = true`. Pi 1.8.0 and later receives both
MCP entries in `$PI_CODING_AGENT_DIR/mcp.json` (default
`~/.pi/agent/mcp.json`) through the in-sandbox command resolver, even when
login sync is disabled. The resolver runs `thegn` from `PATH`, else a resident
bridge under `/var/tmp/thegn-bridge`, and only when that directory and the
digest directory are private (no group or world permissions), owned by the
agent's user and not symlinks, and the binary is owned by the agent's user,
regular, executable, not a symlink, and not group- or world-writable. The
resident bridge is managed by the host and does
not give an in-environment agent an authenticated control endpoint. The host remains
the orchestrator; use host-side `thegn agent run`, pipeline dispatch, or the
other host controls to start and track remote work. A user-owned MCP entry is
left untouched. Re-provisioning or restoring a snapshot preserves user-owned
settings and skills. See [[environments]].

## Ordered backends

An agent role can document ordered alternatives under `[[agents.backends]]`.
Each entry describes a harness, optional model and harness-specific environment
overlay; `account` can bind it to a usage key or credential-home path. The
list order is the preference order. Automatic selection prefers the first
backend with known headroom; for the initial launch, if no backend has known
headroom, it may use the first backend whose headroom is unknown. Exhausted
backends are skipped. Pi follows the same policy: unknown Pi headroom can be
used for an initial launch, but it cannot justify an automatic quota retry.

With `thegn agent run --wait`, a recognized nonzero quota exit from Claude,
Codex, or Pi is the automatic failover trigger. Thegn retries at most once, on
the next distinct configured backend with known headroom. A pinned
`--backend <name>` is never switched. A timeout, ordinary nonzero exit, or
unknown headroom does not trigger a retry. If the next backend's CLI is missing
from the SSH host, thegn warns and skips the retry. In a provider sandbox it
warns and retries anyway.

When usage data reports a future reset for the account that hit quota, thegn
records that reset as the backend's cooldown. Later automatic selections skip
that backend until the reset; a new launch can use it again after the reset
time. This is reset-based recovery, not a periodic retry loop. `agent backends`
reports each configured backend's headroom and reset time; use
`thegn agent backends` while diagnosing a chain. Tracked runs record the
backend that ultimately ran in dispatch history, and the pipeline board shows
it on the dispatch row.

For example, a role can list codex, two Pi accounts, and Claude in preference
order. Replace the model identifiers and account homes with ones installed on
your machine:

```toml
[[agents]]
name = "fallback-cast"
command = "codex"
harness = "codex"

[[agents.backends]]
name = "codex-luna"
harness = "codex"
model = "gpt-6-luna"

[[agents.backends]]
name = "pi-a"
harness = "pi"
model = "provider/model-a"
env = { PI_CODING_AGENT_DIR = "~/.pi/a" }
account = "~/.pi/a"

[[agents.backends]]
name = "pi-b"
harness = "pi"
model = "provider/model-b"
env = { PI_CODING_AGENT_DIR = "~/.pi/b" }
account = "~/.pi/b"

[[agents.backends]]
name = "claude"
harness = "claude"
model = "claude-sonnet-5"
```

The backend schema has no `allow_metered` flag. That option belongs to
`[workers]` cloud-worker routing and does not authorize or meter an agent
backend. Likewise, timeout is not a configured failover trigger, and there is
no `after_cooldown` policy switch: cooldowns follow a known account reset.
See [[lead]] for the stage chart's current behavior and limits.
