---
id: cli
title: The thegn CLI
order: 16
actions: [integrate, merge-drain]
---

# The thegn CLI

The TUI is the product; the CLI is the launcher, the remote control, and
the automation surface. Everything here works from any shell — including
a pane inside thegn itself.

From a dev shell, run `thegn --instance stable <command>` to use the stable
binary and paths. The selector can appear with global options before the
command. `thegn instance env stable
--unset` prints shell commands to clear inherited instance and secret
overrides.

A pre-push hook can run its check with the stable environment:

```sh
#!/bin/sh
set -eu
thegn instance exec stable -- just quick thegn-host
```

After the hook has passed, push from the shell with
`thegn instance exec stable -- git push`. Keep the push outside the hook so
the hook does not invoke itself recursively. See [[two-instances]].

`thegn` with no arguments launches the compositor. The short alias `tg`
works everywhere.

## Launching the local client

`thegn` and `tg` start the full-screen TUI in the current terminal. There is no
separate native windowed interface: the desktop launchers open a terminal
running the same TUI. With the source installer, Linux and BSD get a desktop
entry (`tg --standalone`, which opens Alacritty); macOS gets a generated
`~/Applications/thegn.app`, which opens an available terminal emulator or
Terminal.app. Windows has no native launcher or published binary; use the
Linux build in WSL2 (see [[wsl2]]).

For browser-assisted pairing, run `thegn serve` on the host, then run
`thegn pair new --scope read,write` to mint a single-use pairing URL. Open that
URL in a browser to redeem a client credential. The page pairs a thin client;
it does not provide a browser version of the TUI. See
[[daemon-and-sessions#serving-thin-clients]] for scopes, approval, and
remote-transport setup.

## The grammar

Noun-verb namespaces mirror the domain model (repo → worktree, with
programs grouping repos):

| Group         | Commands                                                                                                                                                                                                                                                                                                                                                                                 |
| ------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Project       | `wt list\|new\|rm\|folder\|reopen\|prune\|diff\|disk\|clean` · `repo list\|recent\|trust\|provenance\|forget` · `program list\|create\|rename\|rm\|assign` · `open` · `info` · `map` · `land` · `integrate` · `merge` · `release` · `search`                                                                                                                                             |
| Privacy       | `scrub [--check\|--apply] [--paths PATH ...] [--include-dirty] [--json]` — check or rewrite private strings in a worktree                                                                                                                                                                                                                                                                |
| Forge         | `pr` · `issue` · `dispatch` · `supervise` · `kaneo` · `ci` · `autopilot status`                                                                                                                                                                                                                                                                                                          |
| Environments  | `env list\|show\|status\|set\|clear\|up\|down\|forward\|provision\|deprovision\|snapshot\|snapshots\|restore\|image-bake\|create\|rm\|test\|pull\|reap\|adopt\|disown\|sync-retry\|pool-fill` · `zone` · `host` · `builder status\|list\|admit` · `placement` · `fleet` · `job` · `sandbox` · `debug` · `browser setup` — Install the pinned native agent-browser CLI · `mcp` · `plugin` |
| Session       | `session move\|list\|search\|open\|fork\|close\|send\|snapshot\|attach\|wait\|split\|record\|leases` · `notify` · `automations` · `lead` · `inbox` · `logs` · `share` · `forward` · `sandbox-argv` · `events`                                                                                                                                                                            |
| Control plane | `serve` · `session` · `attach` · `pair` · `api list\|coverage\|schema\|call` · `proxy` · `agent list\|backends\|sessions\|run\|result`                                                                                                                                                                                                                                                   |
| Meta          | `instance env\|exec` · `voice setup\|status\|model list\|model pull\|model rm` · `config` · `secret` · `keys` · `theme` · `skills` · `doctor` · `usage` · `db` · `setup` · `completions`                                                                                                                                                                                                 |

### Subcommand reference

`thegn <group> --help` lists every verb. These are the ones the sections
below do not cover in detail:

| Command                                                                                                                                                                                                                                                                                    | What it does                                                                                                                      |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------- |
| `pr status` · `pr diff [--json]` · `pr open`                                                                                                                                                                                                                                               | Show the PR, its checks and reviews; print its diff; open it in a browser                                                         |
| `pr create` · `pr ready [--undo]` · `pr auto-merge [--disable]`                                                                                                                                                                                                                            | Create the PR; mark it ready or back to draft; toggle auto-merge                                                                  |
| `pr approve` · `pr review` · `pr reviews` · `pr comment` · `pr rerun-checks`                                                                                                                                                                                                               | Review, comment on, and re-run failed checks for the PR                                                                           |
| `ci detect`                                                                                                                                                                                                                                                                                | Show which CI systems the worktree uses and the active provider                                                                   |
| `kaneo login` · `logout` · `status`                                                                                                                                                                                                                                                        | Sign in to a Kaneo instance, forget the token, show what is resolved                                                              |
| `kaneo projects` · `board` · `create` · `comment` · `label` · `move`                                                                                                                                                                                                                       | Work with Kaneo projects and tasks                                                                                                |
| `env test <name>` · `env snapshots`                                                                                                                                                                                                                                                        | Check a provider env's token; list its checkpoints                                                                                |
| `env status [--watch [--interval SECS]] [--json]`                                                                                                                                                                                                                                          | Report live sandbox health; optionally refresh and print restart/OOM/disk events                                                  |
| `env forward <local:remote>` · `env image-bake`                                                                                                                                                                                                                                            | Forward a port from a k8s env; bake a reusable VPS base image                                                                     |
| `env list` · `show` · `set` · `clear` · `up` · `down`                                                                                                                                                                                                                                      | List and resolve environments; inspect health; select or clear an env; bring it up or down                                        |
| `env provision` · `deprovision <id> [--env NAME]` · `deprovision --all [--env NAME] [--yes]` · `snapshot` · `restore`                                                                                                                                                                      | Create or destroy managed sandboxes; create and restore checkpoints                                                               |
| `env create <name> --provider <kind>` · `rm <name>` · `pull` · `reap` · `adopt` · `disown <sprite>` · `sync-retry` · `pool-fill`                                                                                                                                                           | Configure envs, fetch sandbox commits, reconcile inventory, transfer a sprite to another controller, and retry/fill provider work |
| `env clear [--workspace [--yes]]` · `env forward <port\|local:remote>` · `env up [--shell-ready\|--wait]` · `env down [--stop] [--force]`                                                                                                                                                  | Clear a selection, forward a port, start an env, or stop/destroy it                                                               |
| `host status` · `probe` · `provision` · `drain` · `rm-cache`                                                                                                                                                                                                                               | Inspect, re-probe, provision, drain or forget a `[host.<name>]` machine                                                           |
| `builder status [ENV] [--json]` · `list [--json]` · `admit <ENV> [--json]`                                                                                                                                                                                                                 | Probe SSH builder status or return an `admit`, `queue` or `refuse` decision                                                       |
| `placement explain` · `events` · `budget`                                                                                                                                                                                                                                                  | Why the last spawn landed where it did; recent decisions; spend scopes and caps                                                   |
| `zone list` · `rename` · `rm [--force]`                                                                                                                                                                                                                                                    | Manage zones                                                                                                                      |
| `proxy start` · `status` · `stop`                                                                                                                                                                                                                                                          | Control the model proxy daemon                                                                                                    |
| `mcp list` · `status` · `reload` · `emit` · `preset`                                                                                                                                                                                                                                       | Inspect declared MCP servers and the proxy hub; reload upstreams; print settings; curated presets                                 |
| `notify push` · `read` · `read-all` · `dismiss` · `dismiss-all`                                                                                                                                                                                                                            | Manage tray notifications                                                                                                         |
| `logs count`                                                                                                                                                                                                                                                                               | Count log lines, optionally filtered                                                                                              |
| `secret audit` · `secret rm`                                                                                                                                                                                                                                                               | List configured secret refs with their last outcome (never values); remove a stored secret                                        |
| `creds list` · `creds show <name>` · `creds audit [--since 1d]`                                                                                                                                                                                                                            | Inventory configured credential refs and inspect value-free audit history                                                         |
| `session leases` · `session split` · `session search <query>`                                                                                                                                                                                                                              | Show relay leases, open a sibling pane, or search daemon terminal history                                                         |
| `session move` · `list [--live]` · `open` · `fork` · `close` · `send --session SESSION [--enter]` · `snapshot (SESSION\|--session SESSION)` · `attach (SESSION\|--session SESSION)` · `wait (SESSION\|--session SESSION) [--json]` · `split <session> ...` · `record <session> [--status]` | Move session state; inspect, launch, control, record, or wait on daemon sessions                                                  |
| `agent sessions`                                                                                                                                                                                                                                                                           | List discovered coding-agent sessions                                                                                             |
| `agent list` · `backends` · `sessions` · `run` · `result`                                                                                                                                                                                                                                  | Inspect configured agents, spawn a headless run, or inspect its result                                                            |
| `merge conflicts`                                                                                                                                                                                                                                                                          | Classify queue conflicts and print a reconcile draft                                                                              |
| `supervise validations`                                                                                                                                                                                                                                                                    | Show the validation runs recorded for a lane                                                                                      |
| `config schema`                                                                                                                                                                                                                                                                            | Print the JSON schema for editor autocomplete                                                                                     |
| `api list [--json]` · `coverage [--json]` · `schema` · `call <cap> [--params JSON]`                                                                                                                                                                                                        | List capabilities, print coverage/schema, or call a nonstreaming HTTP capability with JSON-object params                          |
| `autopilot status [--repo PATH] [--json]` · `usage [--json] [--tokens]`                                                                                                                                                                                                                    | Inspect autopilot runs and local AI usage                                                                                         |
| `wt folder <worktree> (<name>\|--clear)` · `wt reopen <path>` · `wt claim [<path>...]` · `wt new --program <name> [--repos <names>]` · `wt clean [--worktree <path>] [--all] [--force]`                                                                                                    | File/reopen worktrees, create across a program, or clean build output                                                             |

Global flags everywhere: `--config`, `--log-level`, `--set key=value`
(repeatable), and `--profile <name>`.

`builder status [ENV] --json` and `builder list --json` return one schema 1
object: `{"schema":1,"builders":[...]}`. Each builder row has `env`, `host`,
`state`, `heartbeat_age_ms`, `headroom`, `jobs`, and `reason`. A successful
one-shot probe reports `state: "up"` and `heartbeat_age_ms: 0`; a failed probe
reports `state: "unknown"` with null sample fields and a reason. `builder admit
<ENV> --json` returns one schema 1 object with `env`, `host`, `decision`,
`reason`, `headroom`, and `jobs`. `decision` is `refuse` for a failed probe or
resource-floor violation, `queue` when a job is already running or queued, and
`admit` when the builder is idle and meets its configured floors. Failed probes
and policy refusals are returned as decisions so an agent can act on the reason.
`headroom` is either null or contains `cpus`, `mem_total_kb`,
`mem_available_kb`, `load1_milli`, `load1_available`, `disk_free_bytes`,
`disk_free_available`, and `containers_running`. `jobs` is either null or contains `running` and `queued`.
In a sandbox that hides private-key files, pass through an authorized
`SSH_AUTH_SOCK` socket with the configured builder identity loaded in the agent.
The socket must be reachable by the CLI process; without an authorized agent or
another usable authenticated SSH connection, the probe fails and status reports
`unknown` or admission returns `refuse`.

The profile switcher starts a new process with the target profile's own state,
identity, and credentials. The terminal's current directory is inherited, so an
empty target may seed that shared checkout during startup and startup healing
may modify it before panes launch. Repo-authored sandbox requests use the
target profile's approvals when panes launch; an unapproved request stays
clamped, while the checkout itself remains available.

`thegn kaneo login` runs the OAuth device flow and waits at most one hour for
browser approval, even when the server reports a longer expiry. A missing or
zero expiry defaults to 15 minutes.

`thegn db vacuum` is now an escape hatch: the database maintains itself (see
[[configuration]]). It takes the same maintenance lock as the UI, waiting at
most 30 seconds, and refuses with `LowDisk` when the disk lacks room for the
rewrite.

`env deprovision <id> [--env NAME]` destroys one managed sandbox;
`env deprovision --all [--env NAME] [--yes]` destroys eligible sandboxes in
the selected env. `--all` requires confirmation, and noninteractive use must
pass `--yes`. `env down --stop` parks supported machines so a later `env up`
resumes them. `env down --force` permits destruction after a failed pull-back
and can lose commits that were not pulled back. It also deletes a sprite whose
creation marker cannot be read, but never one another thegn instance has taken
over. `env up --shell-ready` and
`env up --wait` are mutually exclusive ways to choose when the command returns.

Before reclaiming pages, `thegn db vacuum` removes semantic-index rows for
deleted files and cache keys left by removed worktrees, and reports both
counts. `--json` emits one report (including `pruned_semantic_rows` and
`pruned_cache_keys`); `--dry-run` removes nothing.
The dry run reads the live database, including changes still in its
write-ahead log, without writing it; it refuses a non-empty log without its
`-shm` index.

`thegn db tidy` previews cleanup by default. It lists worktree rows with an
empty repository path when the local worktree folder is definitely absent and
no active dispatch still refers to it. Rows with remote locations or failed
folder lookups are preserved. It also lists `live-backup-*` directories and pre-migration database
copies older than seven days. It reports backup sizes and keeps the newest
backup of each kind. Add `--apply` to remove the listed rows and copies; `--json`
prints the same plan or result as one document. The command takes the state
database maintenance lock before applying changes and never removes the live
database or its WAL/SHM files. A copy that cannot be rechecked or removed is
reported with its error while the rest are still cleaned up, and the command
then exits non-zero. After a crash leaves a write-ahead log without its `-shm`
index, the preview reads the main database file alone.

Remote offload verbs (`host`, `placement`, `serve --iroh-direct`, `pair direct`)
are stable along with `serve`, `attach`, `pair`, `session` and `events`.
Relay mode (`serve --iroh-relay`) is dev-channel only until M-POL-15; see
[[release-channels]].

`thegn api` is the capability catalog as a client: `api list` prints every
capability (scope, surfaces), `api schema` the control wire contract, and
`api call <cap> [--params '{…}'] [--idempotency-key KEY] [--json]` calls a nonstreaming HTTP capability
over the control socket. `--params` takes a JSON object. Streaming routes such as
`sessions.attach` cannot be called this way; use their streaming client. By
default, the command prints the capability value unchanged. Add `--json` to
wrap it in `result` and identify the daemon in `instance`, with its release
`channel` and opaque `state_scope` when reported. Local calls refuse a daemon
whose reported channel differs from this CLI.
Add `--idempotency-key KEY` to a call that must not run twice, such as
`worktrees.create`. If the outcome is unknown (a timeout, a lost connection or an
interrupted command), repeat the exact command with the same key: the daemon
returns the first reply instead of running it again. Use a new key for each new
operation; thegn never makes one for you. A key is 22 to 32 characters from
`A-Z`, `a-z`, `0-9`, `_` and `-` (`openssl rand -hex 16` prints one), or 16 to 64
for `sessions.input`. The daemon remembers a key for 24 hours, or 10 minutes for
`sessions.input`, whose keys also do not survive a daemon restart.
`in_progress` means the first call is still running: wait, then repeat it with
the same key. `outcome_unknown` means the daemon cannot tell whether it ran, and
`already_applied` means it ran but its reply was not kept: inspect the state
first. Capabilities that do not take a key refuse the flag before connecting. An
older daemon ignores the key: check that `thegn api call hello` lists
`idempotency.v1` in `features`.
For `issues.comment` and `issues.update`, include `account` and, when needed,
`repo` in `--params` to select the configured tracker account and repo overlay;
the client sends both in the route's query string on the POST request.
For example, `folders.assign` assigns or clears a worktree's repo-local sidebar
folder (`folder` name, or `clear: true`) through `api call` (Git scope), HTTP,
MCP (`folders_assign`, needs `--scopes git`), or plugin `host.call`.
`thegn mcp serve` also exposes two additive write tools: `merge_add`
enqueues a worktree's branch on the merge queue (`worktree` optional,
defaulting to the server's resolved worktree; needs `--scopes git`), and `notify_push` pushes a tray notification
(`title`, plus optional `body`, `urgency` and `source`; needs `--scopes
write`). Clearing the merge queue stays off MCP.
If a sandbox cannot reach the daemon notification endpoint, MCP returns a
JSON-RPC unavailable error that names the sandbox restriction and directs the
caller to retry through the allowed host path or start `thegn daemon`.
Three reversible write tools need `--scopes write`, the same scope HTTP and
plugin `host.call` require, with no extra flag: `sessions_resize` resizes a
live session's PTY (`session`, `rows`, `cols`; sizes over 1000x1000 are refused, as on every other surface), and `worktrees_open` focuses a
workspace in the running instance (`repo`, optional `branch`), like `thegn
open`. It never creates a worktree on disk. `sessions_split` (also `write`,
no extra flag) creates a sibling pane next to a session (`session`, optional
`dir` of `right` or `down`, `argv`, `cwd`, `env`, `rows`, `cols`); it sends
no input to the target. `sessions_snapshot` returns a session's current
screen and needs only `--scopes read`.
The dispatch roster's writes are MCP tools too, under the same `--scopes
write` as `POST /v1/dispatches` and its status route, with no extra flag:
`dispatches_put` appends a row (`issue_id`, `worktree_path`, `agent_name`,
optional `stage`, `parent_id`, `session_id`, `artifact_path`, `lead`), and
`dispatches_set_status` sets row `id` to `status` (optional `lead` proof).
The daemon checks the status name. `agent_dispatch` (`agent`, absolute
`worktree`, `issue_id`, `prompt`, optional `stage`) launches a configured agent
and records a tracked row; it is not offered to the Lead's scoped token, and
its audit record carries the prompt's length and a hash, never its text.
`agents_run` does the same for a local caller; over the Lead's scoped token the
daemon starts the lane instead (see [[lead]]). `thegn api call agents.run` is
that Lead route, so it refuses any other caller: use `thegn agent run`.
Tracker writes are MCP tools under the same `--scopes write`: `issues_update`
patches issue `id` (at least one of `status`, `assignee` as `me` or `none`,
`priority` 0-4, `title`) and `issues_comment` appends `body` (non-empty, up to
64 KiB); both take optional `repo` and `account`. The audit log records a
comment's length and a hash, never its text.
A worktree's sandbox profile pin is readable with `worktrees.sandbox_profile`
(`api call`, HTTP, or MCP `worktrees_sandbox_profile`); changing it with
`worktrees.sandbox_profile_set` (`profile`, or `clear: true`) needs admin scope
and is available over HTTP and `api call` only. `thegn api call` and `thegn
sandbox profile` refuse it when `THEGN_SANDBOX` is set; over HTTP the set needs
an admin token, which sandboxed panes cannot reach by default. Worktree paths
are matched exactly as registered (no canonicalization).
`thegn plugin list|check` inspects the configured [[plugins]]; `thegn plugin
preview` renders an app-tab fixture or recorded trace with no plugin process
(see [[plugins]]).

The `issues.list` capability (`thegn api call issues.list` or HTTP `GET
/v1/issues`) returns `issues`, an optional `cursor`, `complete` and
`incomplete`. Cursor continuation is currently rejected by the daemon. A partial or failed
account is listed with its account, provider, kind and reason; validated rows
from a partial account are kept. `complete` is true only when all accounts
answer fully, and the call fails only if every configured account fails.
A GitHub listing or search that exceeds the 100-issue cap with no `limit` is
reported as a partial account. A full Kaneo project page is also partial unless
the requested limit was met; rows already seen are kept and `complete` is false.
Linear and Jira listings and searches show an issue repeated on a later page
once; repeats do not count toward the requested limit. A Linear or Jira
list or search that crosses an aggregate response-size cap after rows have been
read is also reported as a partial account and keeps those rows (reason
`Linear listing response byte cap reached`,
`Linear search response byte cap reached`,
`Jira listing response byte cap reached` or
`Jira search response byte cap reached`); if the cap is crossed before any
rows have been read, the operation returns an error.
Linear accepts `team` within the configured team pin, `state` (an alias for
`status`, such as `backlog,todo`), and `label` (comma-separated label names),
alongside `limit`, `project` and `query`. The list follows provider pages up
to the requested limit; a provider safety cap is reported in `incomplete`.
When several labels are supplied, an issue matching any one of them is
included. A configured team pin is a ceiling: a request cannot select a
different team, and a search on that account returns only the pinned team's
issues. A team key is matched without regard to letter case, so
`the` selects team `THE`. Cursor continuation is currently rejected by the
daemon; the response reports provider and aggregate truncation through `incomplete`.
For example, `thegn api call issues.list --params
'{"team":"THE","state":"backlog,todo","label":"Dogfood","limit":2000}'`
lists matching issues from the THE team.
The `issues.get`, `issues.update` and `issues.comment` control API operations
also accept `account` (HTTP `?account=<name>`) and `repo` (HTTP
`?repo=<path>`) to route an issue to the named
`[[issues.issue_accounts]]` entry. With `account`, the id must be
`<provider>:<key>`; without it, existing prefix routing applies. An unknown or
invalid account is rejected before any tracker call.

`thegn wt new --from-issue <provider>:<key> --account <name>` fetches through
that account and stores the selected account with the worktree's issue link.
For a recognized Linear key, the command infers an account only when exactly
one eligible account contains its team prefix and all eligible lookups succeed.
`session open --track <id> --account <name>` and `agent run --track <id>
--account <name>` include the account in the roster identity; without the flag,
tracking keeps its legacy id-only identity.

`thegn issue handoff THE-123` creates and prints the current worktree's
writable per-issue handoff directory. It matches the path from
`just agent-context THE-123` and does not open the state database.
If a sandbox does not provide the writable handoff mount, rerun the command
through the allowed host path or restore that mount. If a read-only command
finds a non-empty WAL without its index, the sandbox cannot recover it; retry
through the allowed host or daemon path. MCP reports an unreachable daemon as
a JSON-RPC unavailable error and recommends the same host or daemon recovery.

The CLI reaches the same exact-account routing with `thegn issue tracker
get|update|comment <id> --account <name>` for tracker issues (the id is the
`<provider>:<key>` that `issue list --status --json` prints; `--account` is
required). `update` takes `--status`, `--title`, `--priority` and
`--assign-me`/`--unassign-me`; `comment` takes the body and works for Linear and
Kaneo issues. Plugin issue providers
are served only by the running UI. The forge verbs `issue view` and
`issue comment <number>` are unchanged.

Jira updates verify title and status against a refreshed issue. If no
transition matches, a status already in the requested category succeeds; a
different category is reported as unapplied. A transition POST rejected
definitively (HTTP 400, 404, 409, 422, or an authentication or permission
denial such as HTTP 403) is reported immediately without a refresh; when a
preceding title update succeeded, title is reported as applied and status as
unapplied with the rejection as the source. Refresh failures retain their
error classification, and partial updates identify applied and unverified
fields. Creating a Jira issue without a priority leaves the project default in
place. Jira ADF inline text runs are returned without inserted spaces, and
hard breaks become newlines. Mentions, statuses, emoji and dates use their ADF
attributes when rendered as plain text. Jira issue and comment timestamps accept
both RFC 3339 and Jira's compact `+HHMM` offset form. Jira Cloud uses REST API
v3 and token-based JQL pagination; Jira Server/Data Center can be selected with
`[issues.jira] api_version = "2"`, which uses REST API v2 and plain-text
descriptions. `[issues.jira] issue_type` (default `"Task"`) selects the issue
type sent by create operations; both options can be set per named Jira account.
For a Data Center personal access token, set `api_version = "2"`, leave
`email` blank, and put the PAT in `api_token` (or the named account's `token`);
this sends it as a Bearer credential. Set `email` to the account username to
keep using Server/Data Center Basic authentication. Cloud continues to use
email plus API token with Basic authentication.

Create a Linear tracker issue with `thegn issue tracker create --title TITLE
--body-file PATH [--account NAME] [--parent linear:KEY] [--label NAME ...]
[--priority PRIORITY] [--project ID]`. `--children-file PATH` accepts a JSON
array of issue drafts and can be paired with `--parent linear:KEY`, or with
`--title` to create a parent first. A child that names no priority takes
`--priority`. `--body-file` is the body of the `--title`
issue and is refused without it. Batches are limited to 50 children. A dry
run prints the selected account and prepared payloads without writing; `--json`
emits machine-readable output. `thegn issue tracker close linear:KEY
--account NAME [--comment TEXT-or-@FILE]` marks the issue Done, then posts the
optional comment. A comment error reports that the issue was already closed.
Agent callers need the `issues.create` tracker-write grant; it is denied by
default unless the sandbox tracker policy grants it.

The multi-repo group commands use the canonical `thegn program` namespace.
`thegn project` remains a deprecated, behavior-identical alias for three
stable releases and warns with the replacement. Likewise, `wt new --program`
is canonical while `wt new --project` remains accepted as a deprecated alias;
the warning is kept off JSON stdout.

### Secrets

`thegn secret set|rm|list|migrate|seal|audit|ssh rotate` manage the credential
broker without printing secret values. `rm` reports the keyring and file
outcomes and exits nonzero if keyring removal fails, its outcome is unknown, or
file removal fails; retry once the keyring responds when its outcome is unknown.
A `set` trims surrounding whitespace and refuses a blank token; managed file
writes are limited to 64 KiB so the returned reference can be resolved. A
timed-out keyring write never falls back to the file store. `audit` shows
managed SSH fingerprints in OpenSSH `SHA256:` form and labels older stored
forms "legacy, unverified" (`fingerprint_verified` in `--json`).
Only one `thegn secret ssh rotate` runs per key at a time; a second is refused
before changes, and a custody record changed mid-rotation stops further remote
changes. Recovery is per key scope: a scope with an interrupted rotation is
only settled (rolled back or finished forward), while other selected scopes
rotate normally. A retry processes the full original selection again. Keep the
same `--account` filter when one was supplied; an unfiltered retry after a mixed
run rotates the scopes that already succeeded again. A key whose custody record
matches more than one configured account of its provider (typical of
`managed_key_scope = "shared"` with several accounts) is refused before any
change, because thegn cannot tell which account's credentials own it.
The custody ledger refuses symlinked rows, rows with more than one hard link,
rows larger than 64 KiB, inventories with more than 1024 rows, and custody
directories that are not owner-only; the refusal names the problem.
Provisioning an instance is refused while its managed SSH
key rotation is unfinished. The message points to `thegn secret ssh rotate`;
nothing is changed.
Keyring operations run on one worker. While an earlier keyring call is stuck
past its timeout, further keyring operations fail at once without starting,
and nothing is written to a file instead. `thegn mcp secret set <name>` reads
the value from bounded stdin input; it is never accepted as an argv argument.
`set` and `rm` hold the MCP index lock while changing the keyring and index, and
a corrupt index is refused before the keyring is touched. The keyring mutation
lock is scoped to the configured secrets directory; separate
`THEGN_CONFIG_DIR` values can still race, and a timed-out or failed index write
can leave the index out of sync with a late keyring completion.

The index records a generation and checks it again before publishing. If it
changed concurrently, `set` or `rm` is refused with
`MCP secret index changed concurrently` rather than overwriting the update.
An operation that does not change the names leaves the generation alone; an
older index without a generation is read as generation 0.

The managed file store (the keyring fallback) refuses to read token files
accessible to other users or with extra hard links. Its message names the file
and tells you to run `chmod 600` on it, or remove the extra link and store the
secret again.

Set `[secrets].key_source` to `env:THEGN_SEAL_KEY`, `file:PATH` or
`keychain:ACCOUNT` to encrypt managed file entries with authenticated
encryption. The environment variable is removed from the host process during
startup; the key file must be owner-only. On macOS, `keychain:ACCOUNT` reads the
`thegn-seal` item for that account from the login Keychain through
`/usr/bin/security`. If it cannot be read, the key source is unavailable and
the message says whether the item is missing or the Keychain is locked or
refused access. `thegn secret seal` adopts managed file entries that predate
identity sidecars when the filename proves the account, then encrypts existing
managed file entries. Adoption does not require a key source; configure one to
encrypt the entries. Keep the key source available to resolve sealed entries
after restart.

Three more sources suit servers. `systemd-creds:NAME` reads the service
credential `NAME` that systemd decrypts into `$CREDENTIALS_DIRECTORY`
(`LoadCredentialEncrypted=`). `aws-secretsmanager:SECRET_ID` reads a Secrets
Manager secret by name or ARN. `aws-kms:PATH` decrypts the KMS ciphertext in
`PATH` (raw, or the base64 text `aws kms encrypt --output text` prints). The
AWS sources use the standard credentials (environment, ECS or EKS task role,
or the EC2 instance role over IMDSv2) and `AWS_REGION`, falling back to the
instance's region. They are read once at startup.

Remote calendar account tokens appear in `thegn secret list` and `audit` as
`calendar.accounts[<name>].token`. `thegn secret migrate` moves a literal token
to a 0600 file reference and rewrites only that account's token; an account
defined in another config layer is skipped with a message to move it by hand.
Issue-account tokens (`issues.issue_accounts[<name>].token`) follow the same
rule.

### Tailing view topics

`thegn views tail` is the reference client for the daemon's view stream: named,
revisioned topics (`sessions`, `worktrees`, `status`, `panel:<worktree path>`)
pushed on change. Like `events tail` it waits on the stream and never polls:

```sh
thegn views tail
thegn views tail --topic sessions --topic panel:/home/me/code/repo --json
```

With no `--topic` it follows `sessions`, `worktrees` and `status`. Each snapshot
and delta prints with its revision; `--json` emits one frame per line with the
body included.

### Tailing the event feed

`thegn events tail` is a read-only thin client for the daemon's live control
feed. It waits on the stream; it does not poll, open a session, or enable
`--allow-session-input`:

```sh
thegn events tail
thegn events tail --kinds activity,exit --session "$SESSION"
thegn events tail --signal-lag --json | jq -c 'select(.kind == "activity")'
```

`--kinds` accepts the control API's comma-separated observer-filter kinds:
`activity`, `lease`, `pairing`, `sessions`, and `exit`.
`snapshot` and `delta` are attach-only and are rejected here. `--session`
narrows session-keyed frames. `--signal-lag` opts into an explicit `lagged`
frame when the bounded feed has dropped events. JSON mode emits one canonical
frame per line, with the non-filterable daemon `hello` frame first on every
transport.

`thegn events layout <session>` opens the session-scoped semantic layout
WebSocket and prints the initial model followed by revision-ordered structural
deltas. `FocusChanged` is client-local and is not broadcast to other
subscribers. The transport is present before daemon model projection and layout
mutation land, so an authorized call can currently return `unimplemented`.

The feed has no replay. Bootstrap by listing the resources you need, subscribe,
then re-list after `sessions`, opted-in `lagged`, or reconnect signals. Listing
and subscribing are not atomic, so clients must idempotently reconcile by
stable session/worktree ids. Pane attach is separate: it supplies the current
emulator `snapshot` followed by live `delta` frames; the observer feed does not
promise a synthetic state snapshot.

The local Unix socket uses the current same-user policy. A TCP `serve` endpoint
uses its existing bearer token and read scope; filters only narrow an already
authorized subscription. A missing daemon returns the usual recoverable
no-daemon error. There is no new config key.

### Direct Iroh pairing

`thegn serve --iroh-direct --no-pair-url` opts into a separate Iroh control
listener and prints only its stable peer ID and concrete direct IP addresses.
Set `[serve.iroh] listen = "direct"` to select the same mode without the flag.
Direct mode requires a reachable IP path and does not use relays, address
lookup, Tailscale, or the sandbox `ExecReq` protocol. Run
`thegn pair direct new --endpoint-id <id> [--address <ip:port>]... [--relay-url <https-url>]... --out invite.json`
to mint a scoped one-time code and write an owner-only invitation file using
the printed direct address or relay URL. A missing `--out` parent directory is
created with mode 0700. Transfer the file securely. Add `--qr`
to print the invitation as a terminal QR code to scan
(`thegn pair direct new --endpoint-id <id> --address <ip:port> --qr`); `--out`
is then optional. The redeemed token from this direct flow is an ordinary
control token, not a
restricted phone token, even when a phone scans it: it has no worktree fence,
endpoint binding or idle expiry and lasts until revoked. The QR holds the
one-time code: do not screenshot or share it. A QR wider than the terminal is
refused and nothing is stored.
To pair the phone app, use `thegn pair phone --worktree <path>` instead: it
issues a device-scoped invitation, takes the peer ID and paths from the running
`serve`, and prints the QR unless `--out <file>` is given (see
[[mobile-access]]).
On the receiving peer,
`thegn pair direct redeem <name> --invitation-file <path>` saves the token via
the OS keyring or protected secret-file fallback without printing it. The
client rejects malformed, wrong-kind, or mismatched pairing tokens and scopes
outside the protocol vocabulary, and redacts credential-shaped tokens echoed in
peer metadata from both human and JSON output. The
saved profile can reconnect with `thegn pair direct me <name>`; server-side
`thegn pair revoke <pairing-id>` continues to revoke the token.
On the same LAN, use an address reachable by the receiving machine. Across
different networks, the advertised UDP address must be directly reachable,
for example through compatible NAT or firewall rules and any required port
forwarding. If both peers are behind incompatible NAT or firewalls, direct
pairing fails with a connection diagnostic; this mode does not use a relay or
hosted service to bridge the networks.
The `me` command reports its selected direct or relay path, and `--json` adds
that path as a `kind` and `addr` object. If Iroh has no selected path when the
reply completes, text reports `path: unknown` and JSON reports `"path": null`.

Each saved profile has its own Iroh client key, created the first time the
profile is used and kept in the OS keyring or protected secret-file fallback as
`iroh-client-<name>`. The daemon therefore sees the same client peer ID every
time the profile connects. Deleting that secret gives the profile a new peer
ID on its next use.

**Relay mode.** `thegn serve --iroh-relay --no-pair-url` starts the same
control listener with the `[serve.iroh]` relay policy: `custom` uses
`relay_urls`, `n0` uses n0's public relays (startup warns that they see
connection metadata, not content), and `off` refuses to start and names
`serve.iroh.relay`. Startup prints the peer ID, any direct addresses and the
relay URL. If no relay answers within 5 seconds, `serve` warns and keeps
running: local admin, TCP and direct peers still work, `/ready` returns 503
naming the host and port of each custom relay, and the relay details are printed once it connects. An invalid relay URL still
fails startup. This mode cannot be combined with `--iroh-direct` and is available
on the dev channel only. Supply at least one `--address` or `--relay-url`.
Set `[serve.iroh] listen = "relay"` to select the same mode without the flag.
The repeatable `--relay-url` option puts relay URLs in the invitation; redeem
may use only those relays, plus any direct IP addresses supplied in the
invitation. In relay mode, startup prints a `pair direct new` command that
includes each relay URL. An invitation with `--relay-url` and no `--address`
is relay-only: redeem and `me` reach the peer through its relays alone.
Redeem saves the relay policy in the profile, either direct-only or exactly
the invitation's relay URLs, and reports which. `me` dials under that saved
policy, so it never uses a relay the invitation did not list. Relay URLs must
be HTTPS without credentials, a query or a fragment. `pair direct new`,
redeem and `me` all refuse any other URL, and their errors name only the
URL's position. Profiles saved by older releases still load. Invitations are
versioned JSON (v2), and older files without `v` still redeem.

## Which worktree am I acting on?

Every verb that acts **on** a worktree takes `--worktree <path>`. Omit it
and the target resolves in order:

1. `$THEGN_WORKTREE` — injected into every thegn pane;
2. the git toplevel of the current directory;
3. the current directory itself.

> Step 1 **overrides your current directory** inside a thegn pane. A
> script that `cd`s into a different repo and runs a worktree verb with no
> flag still targets the _pane's_ worktree. Pass `--worktree .` to mean
> "here, regardless of the pane".

Verbs whose argument _is_ the object keep positionals instead:
`wt rm <target>`, `wt new [name]`, `merge add [worktrees…]`,
`open <repo>`.

For `thegn pr` actions other than `thegn pr queue`, an explicit `--worktree`
must be a registered remote worktree or a directory inside a local git
worktree. A local path targets that worktree's root; anything else is refused
before the forge is contacted. Omitting `--worktree` uses the default
resolution above.

## A headless worktree, start to finish

```sh
wt=$(thegn wt new fix-parser --repo ~/code/app)   # prints the path only
cd "$wt"
thegn wt rm fix-parser --yes                      # teardown + git + DB
```

`wt new` reuses the TUI wizard's pipeline — branch-name templates, base
resolution, the git-mutation lock, DB registration — but never provisions
a sandbox; the compositor prepares that lazily on first open. It runs
`pre_create` before git and waits for post-create hooks before printing the
new path. `wt rm` runs `pre_destroy` before teardown, then `git worktree
remove`, `post_destroy`, and DB cleanup. `--yes` skips only the confirmation
prompt. A failed Git or provider file pull still keeps the sandbox and row; use
`--discard-sandbox` to explicitly accept losing unpulled commits or uncommitted
changes. Without `--yes`, that option prompts with the sandbox name and what
will be lost. Local uncommitted and untracked files are kept; Git refuses
removal unless `--discard-changes` is passed. Deprecated `--force` aliases
`--yes --discard-sandbox --discard-changes` and warns on stderr. The combined
flags retain the legacy hook-veto override and offline remote branch resolution.
Repo hooks are still warn-only.
`<target>` is a path or a branch; a short name such as `fix-parser` also matches the
branch `<branch_prefix>fix-parser` (for example `tg/fix-parser`) when no branch is literally
that name, and several matches are refused as ambiguous. In ordinary mode, a local
match, exact or short, is resolved without reading remote worktrees, so it wins over
a remote worktree whose branch is literally that name; pass the remote worktree's
path to remove it instead. With `--force` or `--yes --discard-sandbox`, an offline
remote row recorded with the exact branch name keeps the legacy exact-match precedence.
`thegn wt rm <target> --delete-branch` also force-deletes the worktree's branch
with `git branch -D`, without checking whether it is merged. It refuses with
the reason if that branch differs from the one recorded at creation, is the
default branch or is checked out in the main worktree, or Git cannot verify
those facts or read the live branch; a detached HEAD also refuses.

`thegn wt new <name> --exact-branch` uses `<name>` verbatim as the branch (no
configured prefix or numbering); it conflicts with `--from-issue` and
`--program`. `thegn wt prune [--merged [--cherry] [--contained]] [--merged-into <branch,...>] [--ignore-thegn-metadata] [--missing] [--target <branch>] [--apply] [--delete-branch] [--wip --stale-days N] [--json]`
inventories lane branches as `ancestor`, `patch-equivalent`, `empty`, `unique`,
or `unknown`; `--contained` reports branches whose trees are already included
in a containing ref. By default, `--apply` removes only ancestors and leaves
branches in place. `--cherry` also
allows patch-equivalent and empty branches; `--contained` independently allows
branches whose merged tree matches a containing ref. These modes may be combined.
Classification is bounded to 256
branch-only commits; a branch with no merge base or more commits is `unknown`.
Without `--apply` it is a dry run. `--missing` (alias `--orphaned`) removes
missing local rows, while provider and remote rows are kept. If a Git worktree
registration survives, `--missing` leaves it and its branch in place. Branches
are kept unless `--delete-branch` is passed. `--wip --stale-days N` commits old dirty
worktrees to their own branch as `wip: preserved before prune` before removal;
that WIP branch is kept even with `--delete-branch` so the commit stays reachable.
`--json` writes NDJSON: one line per worktree as it is decided, then a summary
line. SIGINT or SIGTERM stops the run between lines (exit status 130): every
line written is whole and no summary follows. See [[workspaces-and-worktrees]].

`thegn wt disk --lanes [--worktree PATH] [--json]` explains the build lane
directories under one checkout's `target/lanes/`: apparent bytes, the
regenerable build output, the lane's own git owner and branch, Cargo-lock and
mtime activity, and whether that output is safe to reclaim — with the reason
printed beside each row. On its own it changes nothing and scans no other
worktree.

`thegn wt disk --lanes --apply` reclaims the build output of the lanes marked
`eligible`, re-checking each lane's identity, owner, activity and lock
immediately before removal. A lane that started building or changed hands in the
meantime is kept and its reason printed; `--json` reports it `held` when a
build may own it, otherwise `unknown`. Only build output is removed: a
checkout lane keeps its `.git`, `Cargo.toml` and sources.

A bare Cargo target lane (no `Cargo.toml`, no `.git`) is removed whole only when
it carries an owner marker, `.thegn-lane-owner`: a regular JSON file with
`creator_path`, `worktree_id`, `created_at` and `last_used_at` (Unix seconds),
read without following symlinks and bounded in size. The `worktree_id` must
equal the absolute `creator_path` and match a row in the worktree store. The
host writes this marker atomically when it prepares a per-worktree target under
`[disk].shared_target_dir`, refuses a marker over the size limit, and keeps any
existing marker when it refuses. The lane is reclaimable only when that
registered creator path no longer exists and its parent directory exists, the
marker shows no use inside the recent-activity window, the lane holds no `.git`,
`Cargo.toml`, `src/` or `.rs` file, and its Cargo locks are free. A lane
without a marker, or with a marker that is a symlink, not a regular file,
oversized, unregistered or mismatched, is reported `unknown` and kept. A failed
removal exits non-zero, and measuring rebuild cost is a manual step. Review the
dry run first. Cleanup only happens when you pass `--apply`.

`thegn wt new --batch FILE` creates one lane for each non-comment, non-blank
line in the file. Each line is `<name>` or `<name> <base>`; a per-line base
overrides the shared `--base`. The complete file is validated before the first
checkout. The batch form accepts `--repo`, `--env`, `--isolation`,
`--exact-branch`, `--folder` and `--json`.

`wt new` reports an empty base as having no commits yet and reports Git read
failures as failures to verify the base.

Close keeps a worktree's files and records that you closed it, so automatic
discovery will not bring it back. Run `thegn wt reopen <path>` to clear that
record and register it again without starting a pane. Worktrees closed before
this release have no close record.

`thegn wt claim` records this instance as the owner of every local worktree in
its database that has no owner yet; with paths, it takes those worktrees over
from another instance. Prune, removal and discovery leave another instance's
worktrees and branches alone. See [[two-instances]].

If thegn cannot record a close, a notice says “Close not recorded for N
worktree(s); they stay registered and reappear on the next refresh: …”.

To put an agent in it without a pane on screen:

```sh
thegn session open --agent coder --worktree "$wt" \
  --prompt "Implement the parser fix; commit on this branch" --bind --json
thegn session open --agent coder --stage code --worktree "$wt" --prompt "…"
```

`--agent` is an `[[agents]]` name or a bare harness id
(`claude`, `codex`, `pi`); a prompt makes the launch headless. `--stage`
layers a `[[pipeline.stages]]` entry's `model` / `env` / `permissions`
over the agent — see [[configuration]]. The daemon composes the same
sandbox, credentials, model flag and env overlay an interactive pane gets.
`--permissions Read,Bash` narrows the configured grants for this launch;
`--widen-permissions` permits a wider set and is only valid on plain opens.
`--resume <id>` continues exactly that harness-native conversation (a park note
names one after a daemon restart), and `--backend <name>` pins one of the
agent's configured backends; neither combines with a stage dispatch, and
`--backend` is refused with `--stage`.
`--parent`, `--parent-artifact` and `--chunk` belong to a stage dispatch
(`--stage --issue`); without `--issue` they are refused rather than ignored.
`session search --scope worktree` searches the worktree you are in, even from
one of its subdirectories.

`session open --track <issue>` is the ad-hoc worker form: it requires
`--worktree`, reserves a dispatch roster row and refuses a duplicate issue
before the session opens, then publishes the session identity onto that row.
If publication fails, only the new session is torn down and a concurrent
verdict or competing binding is preserved; the refusal names the row, the
validated session id and the teardown outcome. The row is visible to
`dispatch list`, `dispatch wait` and `dispatch verify`. For a lane without an issue, use
`session open --brief-file F [--vars key=value]`; repeatable
`--vars` bindings render `{key}` placeholders in the file. These options cannot
be combined with `--prompt`, `--issue` or `--resume-work`, and `--vars` requires
`--brief-file`.
If a staged open cannot complete, the CLI names its dispatch row and directs
you to inspect the row status and daemon configuration; detailed daemon errors
remain redacted.

For `session snapshot`, `session attach`, and `session wait`, provide exactly
one target: positional `SESSION` or `--session SESSION`. `snapshot` emits the current raw
ANSI screen, or plain rows with `--text` and JSON geometry/base64 output with
`--json`; `attach` streams live output and Ctrl-C only detaches. `wait` accepts
`--until exited|idle|blocked|done|match:<regex>|screen:<regex>|stable:<ms>` and
optional `--timeout <ms>`; `--json` emits machine-readable output and timeouts
exit 2. `session list --live` omits exited sessions. `session send --session
SESSION [--enter] <text>` types text to the selected session; use `--key KEY`
instead of text to send a key. `session split --session SESSION [--dir
right|down] [PROGRAM ...]` opens a sibling pane in the target worktree,
including its remote placement. A bare
`session record <session>` starts recording; `--status` queries status and `--stop` finalizes
the recording. Native harness sessions can be forked with
`session fork <session> --harness <harness>`.

`wt new --from-issue` and batched project creation use the same lifecycle
seam. The pipeline board itself is structure-only: an external supervisor
that creates a worktree should use `wt new` or the existing
`worktrees.create` control operation, both of which run the shared hooks.

`thegn wt new --from-issue linear:TEAM-123 [--account NAME]` creates a lane
from a tracker issue. `--account` selects one configured account when the id
is ambiguous; when a Linear team prefix appears in only one account's search
results, that account is selected automatically.

To move a persisted session presentation between profiles, use the
admin-only, two-store operation:

```sh
thegn --profile <source> session move <worktree> --to-profile <target>
```

`--profile` (or `THEGN_PROFILE`) selects the source; `<target>` must already
exist. The exact stored worktree path is selected. The move carries its
worktree registration, all matching current groups and tabs, sidebar
collapse/pin state, and dispatch ledger (including notes). Active dispatch
rows (queued, spawning, running, waiting for a human, or PR open) arrive as
`abandoned` with a `migrated while <status>: not resumed` note; every row's
artifact and chunk paths are dropped, so work is neither resumed nor
re-dispatched under the target profile. By default, pane relaunch commands,
scrollback, dispatch reports, free-form notes, and note rows are not moved;
parked rows keep only the migration prefix. `--include-history` carries them
unchanged into the target as plain text that may contain anything a tool
printed. These values are never printed by the audit. Named global layouts,
global caches, transports, git files/objects, branches, and worktree disk
locations are not moved. Thegn never reads or copies credentials, tokens,
identities, accounts, pairings, or profile configuration; content history
crosses only with `--include-history`.
Pane working directories outside the moved worktree are dropped in both modes;
those panes start in the worktree root.

The target transaction commits first and is read back using a sanitized
fingerprint. Only after confirmation are the selected source rows deleted;
dispatch IDs are remapped and source daemon/pane IDs are cleared. A retry
adopts an identical target import and completes pending source cleanup. A
target-confirmed but source-pending result is retryable (exit 2). The command
is cold-safe. Live source daemon sessions refuse the operation unless
`--kill` is explicit; `--kill` terminates and re-lists them before import.
`--dry-run` prints the complete redacted plan and never kills or writes, and
`--json` emits the audit object for scripts. A target daemon notification is
best effort and a warning cannot undo a confirmed move.

## Landing work

- `thegn merge add` queues the current worktree's branch.
- `thegn integrate` folds the queued branches once, printing the plan and
  confirming first (`--dry-run` to preview, `--yes` for scripts). It folds
  only what you queued unless you pass `--all`.
- `thegn land` is the blessed one-shot: fold, gate, advance `main`.
- `thegn pr merge` reads the worktree's PR, then confirms `#N` at its head;
  pass `--yes` (`-y`) without a TTY. It merges only that reviewed head, prints
  “PR merged” only when the forge confirms the merge, and exits non-zero if
  the head moves, the forge refuses, or the result is unknown.

- `thegn dispatch commit <row> --msg-file F [--trailer "Key: value"]... [--json]`
  commits a finished worker's worktree (see [[pipeline-board]]).
- `thegn release prepare --bump <alpha|beta|rc|patch> [--from REF] [--branch B]
[--date YYYY-MM-DD] [--lock-from PATH] [--dry-run] [--json]` bumps the version
  files without committing (see [[release-channels]]).

None of these check the target out, which is what makes them safe against
a running instance. See [[merge-queue]] for the whole flow.

## Scripting

Most list-shaped reads accept `--json` and emit exactly one compact JSON
document on stdout with no ANSI: `wt list`, `repo list`, `repo recent`,
`repo provenance`,
`env list`, `host list`, `host discover`, `ci runs`, `share list`,
`forward list`, `merge list`, `session list`, `pair list`, `map`, and
`wt new --json`, and `autopilot status`. Treat those shapes as a stable API.
`autopilot status --json` returns `{enabled, repo, capability_hold, runs}`;
`capability_hold` is null or contains a typed code and reason, including when
the run list is empty. `runs` contains only bounded issue identity, lifecycle,
worktree/branch, PR, timestamps, and reason fields. It never starts, stops,
retries, or exposes issue bodies, commands, secrets, or CI logs. With autopilot
disabled it reports the disabled state and an empty/bounded journal view.
(`notify list --json`
is NDJSON and `doctor --json` is a single object — both historical.
`wt prune --json` is NDJSON so that an interrupted run keeps its results.)

`thegn ci logs <run-id> <job-id> --worktree <path>` prints a redacted,
bounded window of the cached job log (newest lines, or a window around the
first failure). It reads the cache first and uses the daemon's blocking provider
lane for a miss; `ci log` remains a compatibility alias.
With `--json`, stdout is one valid JSON value with explicit `fetched_at`,
`truncated`, `redacted`, and `redaction_changed` metadata. The latter is true
when redaction changed the text, false when no change was found in the text,
and null for logs cached before schema v103; it does not prove every secret
shape was recognized.
The control API and daemon `ci.logs` reply also carry `redaction_changed` at
the top level, beside `redacted`, with the same true, false and null meanings.
`ci logs` reuses a cached log only when it has a recorded head commit; a log
with an unknown head is printed but not cached. The CI panel's failed-job log
windows and background log ingestion apply a stricter check: they reuse a
cached window only for the run's current head and only if the job has not
finished again since the log was fetched. For providers with run attempts, such
as GitHub, these paths reuse a cached log only for the same attempt, so a rerun
of the same run id fetches the new attempt's log. A pre-v103 cached log has no
attempt and is not reused when the provider reports one.
When the current provider context is known, `ci logs` and the control API's
`ci.logs` fetch again instead of reusing a cached log from another context.
If the current context is unknown, cached logs are not treated as current and
the CLI/API fetches from the provider. The PR queue quotes a cached log only
when its recorded context matches the current one.
If run detail is unavailable or the job is not listed, `ci logs` still prints
the log without a job name or head, warns, and does not cache it. With `--json`,
the warnings are in a `warnings` array (empty for a cached log); the control
API's `ci.logs` reply carries the same field.
The daemon/API `ci.logs` `tail_lines` argument can narrow `[ci] log_tail_lines`,
but a larger value is clamped to that setting. A value of `0` is refused. The
`[ci] log_tail_lines` setting must be between 1 and 100000; configuration
validation reports `ci.log_tail_lines: must be greater than zero` or
`ci.log_tail_lines: must not exceed 100000`. Invalid UTF-8 lines are dropped
from the retained tail and mark it truncated; CRLF endings are preserved, and
an over-long line is discarded.

Daemon/API `ci.logs` requests for the same worktree, run and job share one
fetch when `[ci] log_cache_runs` is greater than zero: concurrent callers wait
for the first request, then use its cached log instead of starting another
provider call. With caching off, a waiting caller fetches after the first
request finishes. A wait that reaches 120 seconds is refused as unavailable
(HTTP 503) with a message asking you to retry shortly.
Different jobs do not wait on one another. The daemon also runs at most two
provider log fetches at once; a cache-missing request waits up to 30 seconds
for a slot and is then refused as busy (`unavailable`).

When GitLab job pages have been collected and the list then reaches its page,
row, byte or time budget (one minute for the whole run detail, or less when
the operation has a shorter deadline), `thegn ci view` and `ci logs` warn that
the list is incomplete and show the jobs fetched. A later page repeating an
earlier job ID marks the detail incomplete and is the observable signal that
the list shifted while it was paged.
An incomplete job list does not block an on-demand `ci logs` fetch for a job
that was found, and that log can be cached. Background ingestion does not
ingest job logs from incomplete details, and CI autofix does not start from
them. `thegn ci trigger -i KEY=VALUE` inputs are
validated before any provider request; malformed or duplicate keys, control
characters, and oversized keys or values are refused.
GitLab pipeline creation is currently unavailable because the trigger contract
does not carry the required explicit ref and structured inputs.
GitHub workflow discovery does not mark active workflows as dispatchable because
`gh workflow list` does not report whether they declare `workflow_dispatch`.

On Unix, Ctrl-C or SIGTERM during `thegn ci rerun`, `ci trigger` or `ci cancel`
stops the provider command and exits non-zero; the action may or may not have
reached the provider. Check with `thegn ci runs`.

`thegn ci runs --json` emits a JSON array on success, including `[]` when the
provider has no runs. If no CI provider resolves, it emits an error object with
`reason: "no-provider"`; a fetch failure or partial list containing malformed
rows also emits an error object (`error`, and `discarded_rows` for a partial
list). It exits 0 in all three cases so scripts can consume the
graceful-degradation result.
Only `thegn ci runs --branch <current branch>` refreshes the cached runs shown
in the CI panel; other branches and the all-branch listing leave that cache
alone.
`ci runs --limit` accepts 1 to 200 runs; the daemon's `ci.runs` control route
rejects a limit above 200.

`thegn host discover` is the inbound tailnet path: it lists the machines
your tailscale client already knows (from `tailscale status --json`) as
remote-host candidates, credential-free. `--promote <name|fqdn>` saves one
as a `[host.<name>]` target with no stored secret — Tailscale SSH (tailnet
ACLs) or the target's own sshd authorizes at connect time. It reads nothing
but the local client and runs only when you invoke it; `thegn doctor` shows
the `host_discovery`/`tailnet` probe with the tailnet name and control URL
redacted (`thegn doctor --full`, alias `--unredacted`, prints them). This is
unrelated to `[sandbox.vpn]` (a sandbox's own egress tunnel). Promotion pins
the reported node ID with the MagicDNS target and refuses to reuse that target
if it is later reported with a different node ID. If the target is already a
host defined without a node ID, promotion refuses and names that alias; resolve
the existing host definition before promoting the candidate.

`thegn host add <target> --name <alias> --replace` takes over an alias with
stale recorded state from a host no longer defined in configuration and clears
that state. It refuses while the host has live placement tenants.
Host aliases use lowercase letters, digits, and hyphens, start and end with a
letter or digit, and are limited to 128 bytes. If a new host's default alias is
already used by another host, thegn adds a short digest of the host authority.

`thegn host add user@host[:port]` accepts `--port`, `--jump-host user@bastion`,
and `--transport ssh|mosh`; an explicit `--port` overrides a port in the target.
For an SSH environment, `thegn env create <name> --provider ssh --ssh-host
user@host[:port]` accepts the same `--port`, `--jump-host`, and `--transport`
options. The default pane transport is mosh, except with `--jump-host`: a jump
host carries ssh but not mosh's UDP session, so those panes always use ssh and
need `dtach` on the target. `--transport mosh` has no effect with
`--jump-host`; `thegn config validate` warns when a config file sets both.

`thegn forward list` and `thegn forward stop` report an error if they cannot
read recorded state, instead of showing an empty result. `thegn forward stop
<port>` also says when no forward was recorded for that container port and
nothing was removed.

`thegn host rm <name>` refuses without removing anything
if it cannot read the host's placement tenants, and `thegn placement list`
reports an error if it cannot read recorded state instead of showing an empty
result. `thegn placement plan` uses the worktree's pinned
environment or its workspace default; if that selection or the state database
cannot be read, it exits with the cause when a non-local environment, pinned
host or placement engine is configured. If the environment pins a `host` that resolves
to no host, the plan exits with an error naming the environment and the host
instead of reporting an empty pinned host.

Placement budget caps declared in config are reconciled by background
placement syncs and by `placement budget`. A positive `[placement]
max_monthly_spend` or zone `budget.limit_compute_cost` sets its ledger cap;
an explicit zero or a removed cap clears it. A negative or non-finite global
cap, zone cap or `[placement.price]` rate is refused at config validation and
admission instead of silently becoming uncapped or zero-metered.
`placement budget --set-limit` can override a global or zone cap temporarily,
until the next config sync restores the configured cap. Provider and worktree
caps are unaffected by config sync.

When `[placement]` autoscale creates a host, the worktree
is reserved there. If the host definition cannot be read or it has no free
slot, placement stops once under `on_exhaustion` and names the host instead of
creating more hosts. If an idle autoscale host cannot be removed because its
token or ledger record is unavailable, or the destroy fails, thegn warns each
time; while the UI runs it shows one status line and toast per host, naming the
provider and saying the host keeps running and billing.
Scale-down also keeps and warns by name about an engine
host whose tenant count or last use cannot be read, or whose creation time and
use are both unrecorded; it never treats that missing age as idle.
If the scale-down tick cannot open its database or read host capacity, it
warns with the error and says idle engine hosts remain running and billing;
repeated warnings are quieted for 15 minutes. Queued worktrees receive a
retry hint only after an observed capacity change, and a successful retry or
worktree deletion removes them from the queue.

`thegn fleet list [--env <name>] [--all] [--json]` lists every
sandbox the configured `[env.<name>]` providers report (Sprites and Vercel
environments; other providers are not listed on stable), one row per sandbox
with its state, size, region, age, hourly rate, accrued cost and owning
worktree. A sandbox no worktree records is marked `ORPHAN`; a sandbox a
worktree records but the provider no longer lists appears under "Recorded, not
listed". Not-running rows are hidden by default; use `--all` to show those
rows. The list reports how many it hid. An env whose token does not resolve,
or whose listing fails or times out (20 s), is shown as unavailable instead
of failing the command.
`thegn fleet lanes add ISSUE[:model[:reviewer[:base]]] [--queue NAME]
[--brief-file FILE] [--priority N]` durably queues an issue for a lane; the
default queue is `default`, and repeating the same issue in that queue is
idempotent for its first attempt. `fleet lanes list [--queue NAME] [--json]`
lists queued and completed attempts, and `fleet lanes show ID [--json]` reads
one row. Lane queue commands manage agent work and are separate from provider
sandbox inventory.
`thegn fleet lanes status [--queue NAME] [--json]` summarizes lane counts and
rows. JSON is versioned with `schema: 1`; runner, verdict, verification, and
builder details are omitted when they are not configured.
`thegn fleet inspect <sprite> --env <S> [--policy] [--probe] [--json]` reads one sprite;
`--probe` adds its live health (see [[environments|Environments]]); it also
works for a non-Sprites env, naming the sandbox by its `fleet list` id.
`thegn env status [--watch] [--json]` is the same health for the current
worktree's sandbox.
`thegn fleet remotes [--sort n|s|l|m|d|t|c|v] [--filter <text>] [--width <cols>]` prints one
table of every remote sandbox: state, CPU and load per core, memory with pressure, the worst
disk, uptime, OOM kills, lifetime left and the hourly, daily and monthly spend, under a strip of
up, asleep and warning counts. Rows are coloured against the load, memory, disk and lifetime
limits and sort worst first by default; columns drop from the right as the width shrinks. It
reads the last stored health samples and never probes: a sandbox that is not running keeps its
last sample, greyed, and one never sampled shows dashes. The fleet popup carries the same
table.
`thegn fleet cost [--json]` prints the hourly burn per provider, today's and
the month's spend so far, and 24 h / 30 d projections. Costs are estimates:
`[placement.price]` rates win over the bundled price table, a size with no
known price shows `?` and is counted as unpriced, and accrued cost assumes the
sandbox ran since it was created. Every provider fills in what its listing
reports: Hetzner and DigitalOcean give the server size and region, machine0,
Sprites and Daytona give whatever state, size, region and creation time their
listing carries, and a field a provider leaves out shows as unknown. Hetzner
and machine0 have no bundled prices, so their sizes count as unpriced unless
`[placement.price]` names them. Fly also lists the org's apps and shows a
thegn-named app the host has no record of as a row (an `ORPHAN` unless a
worktree records it); if that app listing fails, Fly shows the recorded
sandboxes only and is marked partial. Nothing is stopped or destroyed.

With `[placement.fleet_budget.<provider>]` set, `thegn fleet cost` prints one
line per provider whose burn reached a limit, for example
`budget: fly $3.20/h ≥ warn $3.00/h`, and `--json` lists them under
`cost.budget` (`provider`, `level` `warn` or `max`, `hourly`, `limit`). A
reached `warn_hourly` also turns the masthead fleet badge amber. A reached
`max_hourly` refuses provisioning a new sandbox on that provider until its burn
drops; resuming or reusing an existing sandbox is never refused. With a cap
set, provisioning first reads that provider's fleet and refuses with "cannot
verify fleet budget" when the read fails or is incomplete. `fleet list --env`
reads one env only, so its JSON `cost.budget` is always empty.

On both channels, `thegn job run [--runner <env>] [--deadline <secs>]
<cargo-build|cargo-test|cargo-clippy|cargo-nextest>` runs a typed recipe on one
explicitly selected runner and exits with the job's exit code. The runner is
`--runner`, else
`[jobs] runner`: an `[env.<name>]` whose provider is `sprites` (its `id` names
the one bound Sprite), `vercel` (its `team_id` and `project_id`), or whose
placement is `ssh`. SSH jobs use the worktree's immutable `HEAD` commit and
refuse to start when an enabled `[env.<name>.builder]` resource floor is not
met or cannot be measured. Sprites and Vercel jobs snapshot the current
worktree (tracked and non-ignored files, honouring your global gitignore, minus
key, certificate and credential files; a symlink or non-UTF-8 path name
refuses), pin the snapshot's digest, and the runner verifies the files it
received against that digest before running anything. There is no
free-form command and no fallback to another runner. Sprites runs the recipe
with a scrubbed environment and private home. SSH runs under the builder's SSH
login environment and home, with `THEGN_SELECTED_JOB=1`; the SSH host's login
configuration and files are inside this trust boundary. `thegn job run` refuses
to start inside such a job. SSH receipts for dispatched attempts include a
persisted attempt ID; when an outcome is unproven, do not resubmit: run
`thegn job attach <attempt-id>` first.

`thegn job attach <attempt-id>` resumes an SSH attempt from the run files on the
builder, prints the receipt and exits with the job's exit code. It works from
any directory on the machine that submitted the job. An outcome already recorded
there is returned again, without the log if the builder no longer has it. A job
still running is followed until it ends; Ctrl-C cancels it, and it is stopped if
its original `--deadline` has run out. Attempt files are pruned when a later job
of the same project starts: after 7 days with a recorded outcome, else after 30.

`thegn job route [--json]` prints where this project's recipes run and why
(the project's `[project.<slug>.jobs] runner`, the global `[jobs] runner`, or
local when neither is set) without dispatching anything. `--json` prints one
document with `project`, `destination`, `env`, `source`, `reason`, `status` and
`automatic` (`auto` or `off`). When the project's block is refused as ambiguous,
`thegn job run` stops with that reason and does not use the global `[jobs]
runner`; `--runner <env>` names one explicitly.
Provider tokens stay on this machine and never reach the recipe. `--deadline`
(default 1800, at most 86400) is clamped to the runner's own limit.

Ctrl-C cancels the job: Sprites stops the recipe's process tree, while SSH
confirms the builder stopped its remote process group before reporting
cancellation and keeps the builder queue slot when it cannot confirm
termination. When contact with an SSH builder is lost, the job is left running
and reported as indeterminate, with the `thegn job attach` command that resumes
it. Its `--deadline` is enforced only while `job run` or `job attach` is
watching, and it holds its builder queue slot until it ends. Nothing reattaches
on its own after thegn restarts. Vercel
honours a cancel only before dispatch, so an interrupted Vercel run waits for
the recipe to end or reach its deadline. The receipt shows the completion, the
source digest, the duration and an estimated cost from the runner's ledger, and
the last 16 KiB of output (marked when the stream ended early or earlier output
was dropped). Exit codes:
the recipe's own code, `130` cancelled, `124` deadline, `128 + n` killed by
signal `n`, and `1` when no outcome was proven or the run was refused; an
unproven run may have executed, so check the ledger before retrying, while
`job not started: ...` means nothing was dispatched and a retry is safe. The
daemon settles attempts a crash left behind for the configured `[jobs] runner`
when it starts. Not yet forwarded: custom argv, working directory and per-step
deadlines.

#### Automatic route for a stock terminal agent

A project that sets `[project.<slug>.jobs] route = "auto"` (and has a runner)
sends its agent's bare `cargo build` and `cargo test` through the same request
as `thegn job run`; everything else runs locally, untouched. `thegn job
shim-install --dir <dir>` writes a `cargo` wrapper there and prints the `export`
lines that put it first on `PATH` (`eval "$(thegn job shim-install --dir
~/.local/share/thegn-shims)"` in the agent's terminal). The wrapper calls
`thegn job shim -- cargo <args>`, which decides per call; the shell runs
compound and piped lines command by command, so each `cargo` is judged alone.

You rarely need `shim-install` by hand: an agent pane started on the host in a
`route = "auto"` project with a bound runner gets the wrapper directory
(`$XDG_STATE_HOME/thegn/job-shim`, written for you) first on its `PATH`, and
`THEGN_JOB_SHIM_DIR` set. Projects with `route = "off"` (the default) and
sandboxed or remote panes are untouched.

| Line                                                            | Result                                                               |
| --------------------------------------------------------------- | -------------------------------------------------------------------- |
| `cargo build`, `cargo test`                                     | remote, at the worktree root, no extra arguments                     |
| `cargo build && cargo test`                                     | each command remote                                                  |
| `cargo test \| tail -n 20`                                      | `cargo test` remote, its output piped to `tail`                      |
| `yes \| cargo build`                                            | local: a remote job takes no stdin                                   |
| `cargo build --release`, `cargo test -p x`                      | local, with a notice: the recipe is closed and forwards no arguments |
| `cargo fmt`, `git status`, edits                                | local, silent                                                        |
| `;`, `\|\|`, `&`, redirects, `$(…)`, globs, `FOO=1 cargo build` | outside coverage, local                                              |

`thegn job match "<line>" [--json]` prints that classification for any line.
A qualified command also stays local, with a notice, when it is not run at the
worktree root or when `RUSTFLAGS`, `CARGO_TARGET_DIR`, `CARGO_BUILD_*`,
`CARGO_PROFILE_*` and similar are set (the recipe forwards no environment). The
deadline is the default (1800 s); stdin, a TTY, a local socket and a later step
that runs the built executable are not supported, because the build happens
remotely and leaves no local `target/`.

A qualified command that cannot reach its runner (denied, runner or capability
missing, unavailable, or a lost acknowledgement) fails with the reason and a
non-zero exit. It never falls back to a local compiler. A runner that is only
transiently unavailable is waited for up to `[jobs] admission_timeout_secs`
(default 30, `0` = do not wait) before the job fails closed. `THEGN_JOB_LOCAL=1
cargo build` is the explicit, visible way to run one command locally. Inside a
selected job (`THEGN_SELECTED_JOB=1`) the wrapper passes straight through, so
nothing routes recursively. Which agent harness, OS and recipe passed live
qualification is recorded separately; the explicit `job run` alone does not
qualify the automatic route.

`thegn map` prints a **repo map**: the worktree's tree-sitter-indexed
entities (functions, types, …) grouped by file, ranked by caller
in-degree, under a line budget (`--budget`, default `[semantic]
map_budget_lines`). `--file <path>` narrows to one file's outline;
`--json` emits the rows (kind, name, file, line, degree) for scripts and
agents. No language server is needed — the index is built from the git
file listing on first use, capped by `[semantic] index_max_files` (an
oversized worktree maps _partially_ and says so). The same map is a
read-scope MCP tool (`semantic.map`) on `thegn mcp serve`.

`thegn mcp install <name>` installs a declared `[mcp_servers.<name>]` source.
The installed binary is assumed to be named `<name>`; when the package ships a
differently named binary (for example `mcp-server-git` from
`@modelcontextprotocol/server-git`), set `bin = "mcp-server-git"` in
`[mcp_servers.<name>.source]`.

For source-backed servers, the name is also the managed tool name and install
directory under `~/.thegn/tools`; config validation requires 1–64 ASCII
letters, digits, `.`, `_` or `-`, starting with a letter or digit. Source-less
servers use their name only as a JSON settings key and are not subject to this
install-name rule.
npm and cargo installers run inside bubblewrap with a read-only host root, the
host home hidden (with toolchain directories under it kept readable) and
temporary directories hidden, and only the staging and install directories
writable. The contained installer has no network access while registry
authentication and origin restrictions are not brokered. Use
`--unsafe-host-install` at an interactive terminal to run without containment
when an install needs network access; this prints a warning and grants the
installer access to the host environment and files. Without that option,
installation is refused if bubblewrap with user namespaces is unusable or the
platform does not support containment.

Today every attempt creates a fresh private home and empty npm/Cargo caches;
thegn does not seed them from your host caches. A registry-backed install
therefore fails in contained mode even when the package is cached on the host.
For `thegn mcp install`, use `--unsafe-host-install` only when you trust the
package and accept that its installer can access host files. `thegn debug
setup` has no unsafe-install option, so it cannot provision BugStalker from
crates.io in this release; install `bs` separately and use `debug run` or
`debug path` to resolve it from PATH.

Before replacing an install, the staged binary must resolve to a regular file
inside staging or installation is refused and the previous install is kept. An
owner-only `.thegn-provenance.json`, installed beside the tool, records the
package and version, binary and available lock-file SHA-256s, and the
containment used.
Before reusing an installed npm or cargo tool, thegn checks
that the record matches its package, version, binary path and current SHA-256.
A missing record triggers a reinstall; when a record is mismatched, unreadable
or readable by other users, the tool refuses it and names the install directory
to remove before reinstalling.
For each managed npm or cargo tool, `thegn doctor` shows `verified`, `no
install record` (the next use reinstalls through the contained installer),
`MISMATCH` (refused until reinstalled), `not installed`, or `n/a (release
download)`. `doctor --json` includes `provenance` and `provenance_reason`. The
check is the same one used before launch and does not change the install.

`thegn supervise plan --all` and `thegn supervise status --all` read one
newest-first roster page. `--limit` defaults to 2048 and is capped at 4096;
`--before <row>` continues before a row id. Both options require `--all`, and
a truncated page prints its next cursor on stderr.

The `--issue` filters on `supervise plan` and `supervise status` match every
spelling of one issue (`THE-74`, `linear:THE-74`, any case); ids from different
providers stay distinct.

Exit codes:

| Code | Meaning                                        |
| ---- | ---------------------------------------------- |
| 0    | success                                        |
| 1    | error                                          |
| 2    | transient — worth retrying                     |
| 3    | target not found (repo, worktree, branch, env) |

> `2` is overloaded: `clap` also uses it for **usage** errors (unknown
> flag, bad value), which are permanent. A script that retries on `2`
> should first confirm the command actually parsed.

Thegn's info, warning and error lines, including the final error printed when a
command fails, replace control characters other than newline and tab, DEL and
invisible format characters (such as bidirectional overrides) with `�`
(U+FFFD). Human-readable output that quotes untrusted repository or container
text (`thegn search` matches and replace previews, `thegn repo trust` pending
requests and decisions, and `thegn sandbox logs`) neutralizes those characters
as well; single-row fields collapse line breaks, while log output keeps line
breaks and tabs. This prevents a branch name, path or remote message from
injecting terminal escape sequences.

## Headless agent runs

Start an agent in a registered worktree without opening a visible pane:

```sh
thegn agent run --agent <role> --worktree <path> --prompt "<task>"
thegn agent run --agent <role> --worktree <path> --brief-file task.md --var ISSUE=THE-123
```

Choose exactly one of `--prompt` and `--brief-file`. A brief file can use
repeatable `--var KEY=VALUE` bindings. `--agent` accepts an `[[agents]]` or
`[[tools]]` name, or a bare harness id when no entry has that name. Use
`--backend <name>` to pin a configured backend, `--env <ENV>` to persist the
worktree's environment pin (the same pin changed by `env set`), and
`--track <ISSUE>` to record the
run in the dispatch roster under an issue id. `--account <name>` qualifies the
tracked identity with a configured tracker account and requires `--track`.
A `waiting_human` row whose worker has exited does not block a re-run; it is
abandoned as `superseded by dispatch N`. `--supersede` (needs `--track`) does the
same for a live row, but does not stop the old worker session.

Add `--wait` to block for completion and print the output tail. The default
wait limit is 3600 seconds; an explicit `--timeout <SECS>` requires `--wait`
and changes it. A timeout leaves
the agent session running; on Fly or machine0 the machine is stopped once that
session exits (unless `--keep-running`). `--pull` fetches the agent's commits from a provider
sandbox after exit, and `--keep-running` leaves Fly or machine0 running after
the agent exits; both require `--wait`. `--json` emits the run/session result
as JSON. If `--track` is refused because the issue already has an active row,
JSON includes `status: "refused"` and `refused.reason: "active_dispatch"`, and
the command exits non-zero. See [[environments]] for remote sandbox behavior and
[[agent-integrations]] for backend selection.

For an SSH environment where the agent executes remotely, `agent run` checks
the effective launch executable on the remote host before opening a session.
The check follows a selected backend and supports bare harness IDs. A reachable
host without that executable produces a sanitized diagnostic and a nonzero
status; `--json` returns one `agent_executable_missing` error object. When
`data = "sshfs"` or `"sync"` projects the worktree to a local mountpoint, the
agent executes locally and the storage host is not checked for the executable.
An unreachable SSH host is not reported as a missing executable.

A waited run reattaches after a lost stream until its timeout. If the local pane
daemon's process ended, it exits 2 with `error: "daemon_lost"` (the agent did
not finish); if the daemon stayed unreachable or no longer lists the session, it
exits 2 with `error: "daemon_unreachable"` and the session may still be running. Both JSON objects carry `session` and
`row`. See [[daemon-and-sessions]].

For a run started without `--wait`, inspect it later with exactly one target:

```sh
thegn agent result --row <dispatch-row>
thegn agent result --session <session-id> --json
```

The result retries a missing roster entry briefly, then reports `running`,
`exited` or `unknown` and an output tail; it does not wait. A still-running
session exits with status 3. When a matching dispatch row is available, JSON
also includes `dispatch_evidence` with its issue, session, run generation and
recorded exit evidence. A terminal dispatch stamp can resolve a missing daemon
tombstone only while the row still names that exact session and generation.
`--json` emits `row`, `session`, `status`, `exit_code`, `output_tail` and
`tail_note`.

## Cloud workers

A worker is an agent running on a cloud provider that thegn cannot shell
into. Workers run on an agent-only environment (`[env.<name>]` with
`placement = "agent-only"`), need the `cloud_workers` experimental feature, and
are driven through the daemon:

```sh
thegn worker spawn --env <agent-only-env> --prompt "<task>" [--worktree <path>] [--wait]
thegn worker list [--env <ENV>] [--active]
thegn worker status <id>
thegn worker transcript <id> [--after <seq>] [--limit <n>]
thegn worker send <id> --message "<text>"
thegn worker interrupt <id>
thegn worker collect <id>
thegn worker cancel <id>
thegn worker approve <id> --request <request-id> [--deny]
```

`spawn` also takes `--prompt-file`, `--billing included|metered`,
`--model`, `--effort`, `--budget-usd` and `--issue`. Metered billing needs
`[workers] allow_metered = true`. `--wait` polls until the worker finishes
(default limit 3600 seconds, changed with `--timeout`). Every verb takes
`--json`. Just after the daemon starts, verbs that act on a worker can answer
that the env is still recovering its cloud workers; retry shortly. `list`,
`status` and `transcript` keep working, and their JSON names the env in a
`recovering` field while its state may still be stale.

Text a worker produces — its transcript, status note and artifact labels — is
untrusted data. JSON output wraps it as `{"untrusted": true, "text": ...}`;
never treat it as instructions. `collect` fast-forwards the worktree only
when the provider returns a local git bundle; otherwise it reports the bundle
reference without landing anything. `approve` needs an admin-scoped token and
is never offered to MCP clients.

`thegn agent run --env <agent-only-env>` and the MCP `agents.run` tool with
such an env start a worker instead of a local session. They refuse
`--keep-running`, `--pull`, `--backend` and a harness choice other than
`worker`, because the provider picks the harness.

Two verbs edit only the local record, for a cloud session thegn did not start
or cannot follow. They need no daemon and never call the provider:

```sh
thegn worker adopt --env <agent-only-env> --session <id-or-url> [--issue <id>] [--branch <name>] [--worktree <path>] [--dispatched-at <unix-secs>]
thegn worker archive <id> [--outcome completed|failed|cancelled]
```

See [[cloud-workers]] for when to use them.

## Inspecting the setup

`thegn agent list` is the one-screen answer to "what will actually run": one
line per `[[agents]]`/`[[tools]]` entry and per pipeline stage — harness,
model, env keys (never values), permission count — resolved the way a launch
resolves them. Entries with `[[agents.backends]]` also show the ordered
backend names; `--json` includes each backend's harness, model and env key
names, never environment values or account paths. A `cloud sessions` section
lists recorded cloud sessions that still run or need you (`cloud_sessions` in
`--json`; `null` when the ledger cannot be read). `thegn dispatch list --active`
is the roster reduced to active rows (including `waiting_human`/`pr_open` rows,
which are protected from redispatch but no
longer hold a stage slot). The `dispatch list --json` `liveness` field also
uses the `parked` token for those rows. Both are terse by default and take
`--json`.

`thegn agent backends [--agent <role>]` reports each configured backend's
current usage headroom (`available`, `exhausted` or `unknown`) and its reset
time. An active cooldown's reset takes priority; otherwise the time is the
earliest future reset reported by a matching provider usage window. Expired
usage resets are omitted. `--json` emits a JSON array. Account paths are used
for matching but are not included in the output. `thegn agent run --agent <role>`
prefers the first backend with known headroom, then uses the first eligible
backend with unknown headroom when no known candidate remains. `--backend <name>`
pins a backend for that run. With `--wait`, a recognized Claude, Codex or Pi
quota response retries once on the next configured backend with known
headroom; explicit pins are never switched. Runs without `--wait` return the
session immediately and cannot observe a later quota failure. Pipeline stages
continue to use their configured backend.
`thegn dispatch list` and `thegn dispatch status --all` show the newest 2048 rows by
default; `--limit` sets the page size and `--before <row>` uses the cursor printed
on stderr when older rows follow.
The shared JSON output for `thegn dispatch list --json` and
`thegn dispatch status --json` escapes terminal-sensitive controls and Unicode
format characters with JSON escapes such as `\uXXXX`; ordinary Unicode remains
readable.

The dispatch roster closes its own loop: `thegn dispatch verify <id>` checks
a finished row's artifact (exists under the worktree, tracked by git — exit
2 with the reasons when not), `thegn dispatch wait [--row <id>] [--any]
[--timeout ms]` blocks until a row's session exits (first wake wins with
`--any`, exit 2 on timeout), `thegn dispatch wait --rows <id>,<id>,… --all
[--timeout ms] [--json]` joins a fan-out (it returns only once every listed
row's session has exited and reports each row's exit status; a row that
already finished counts as exited, an unknown row is refused before any
waiting starts, and a timeout exits 2 naming the rows still running), and
`thegn dispatch set-status <id> done`
refuses a row whose artifact is missing or untracked unless you pass
`--force --why '<reason>'`; that reason is stored on the row and shown by
`dispatch list` and `dispatch status`. An untracked artifact is not a handoff.
The `set-status done` refusal uses a concise summary selected from the typed
completion evidence and does not print raw artifact paths or internal error
details. It directs an unpublished reservation to wait for session publication,
an uncommitted artifact to be committed, and a missing trusted attestation to
the required gate. Use `dispatch verify <id>` for the detailed, sanitized
artifact path, evidence flags, and verification reasons.
See [[daemon-and-sessions]] for the
dispatch door (`session open --stage --issue`) that creates these rows.

`thegn dispatch gate <row>` runs the repo's configured `[merge_queue] gate_command`
through the isolated fold-gate executor and records a trusted attestation bound
to that worktree's committed HEAD. This explicit Lead-only invocation runs even
when `[merge_queue] gate_on = false`; automatic folds then hold unless the
explicit trusted-land path matches a commit- and target-bound attestation.
It is refused under a worker dispatch capability, when no gate is configured,
or when the row's worktree is missing, detached, or dirty. `dispatch set-status done`
on an artifact-bearing row, `dispatch reap`, and the daemon's periodic reap require
a satisfied attestation for the row's current HEAD; `dispatch verify` includes
that same requirement in its completion verdict and shows the attestation state.
The worker's own `gate:` line is a claim, not evidence. `--force --why` remains
the recorded override.

A plain tracked row (no stage, no artifact) has no handoff to gate: once its
worker has exited, `dispatch reap` closes it `done` on exit 0 and `failed` on any
other code.
When no exit code was observed (the hosting daemon restarted), it parks the row
in `waiting_human` with a note, and later reaps leave it there until you set its
status.
The daemon's periodic reap also closes exit 0 as `done`, but parks every other
outcome.
An SSH pane that refused to start counts as exit 125, even when the transport
reported 0.

`dispatch reap` also offers to fail a daemon-parked plain `waiting_human` row when its session
is absent from the verified roster of the daemon serving the local dispatch
ledger. An unavailable or unverified roster leaves the row unchanged. Use
`--apply` to release the issue for another tracked run. Pipeline rows remain
parked for human review.

Merge-queue admission consumes the same trusted gate attestation for the enqueued
commit.

`dispatch set-status` follows a transition table: `merged` is reachable only
from `done` or `pr_open`; `landed` from `running`, `done`, `pr_open` or `merged`; `done`
only from `running`, `spawning`, `waiting_human` or `failed`; and `queued` is
never a target. `superseded` and `keep` close an active, `done`, `failed` or
`merged` row. Terminal rows cannot be reactivated.
With `--json`, a classified refusal prints `{"error": ..., "id": ..., "message":
...}` with an error kind of `illegal_transition`, `stale`, `missing_evidence` or
`missing_row` before the command fails.

`dispatch claim`, `dispatch put`, `session open --stage --issue`, `session open --resume-work` and `dispatch set-status` take `--lease <name>` only with both `--owner <id>` and `--lease-gen <GEN>`. A claim, put or resume binds its row to that lease; further mutations for that issue require the same live lease. `--admin --why '<reason>'` on claim, put or set-status is the audited manual override and is recorded on the row. Rows created without a lease behave as before.
`session open --resume-work` also checks any resumed row's parent other than the
resume source in the same transaction. A missing parent, one from another issue,
or one that is failed, abandoned or unknown is refused.
Pass the positive generation printed by `thegn dispatch lease acquire`; a stale
generation is refused before anything is written.

For `dispatch lease acquire`, `renew`, `release` and `show`, `--name` takes an
issue id, not the generated lease key. The command derives the persisted name
from the current repository's canonical Git common-directory identity and
canonical issue id. Linked worktrees share that authority and distinct
repositories do not. Provider and ASCII issue-key casing resolve to one name.
An unqualified issue id needs one provider and account in the roster; before
the first roster row exists, qualify the provider. Ambiguous provider or
account scopes are refused. Acquire JSON includes the generated canonical
lease name; use it with `--lease` on Lead mutations. TTL is bounded to
5..86400 seconds; renew the lease before expiry. During upgrade, canonical
acquisition fails closed while any live legacy-key lease remains; old dispatch
bindings stay attached to their legacy key.

The `[pipeline.transport_retry]` budget plumbing is stored on each dispatch
row, but transport retry is inert and off by default until typed exit
categories land (LD-38): every nonzero worker exit parks for a human. See
`pipeline-board`. If a stage launch cannot bind its session to its dispatch row, the worker is stopped and the
launch is refused.
The daemon also trusts the dispatch row when deciding whether an unbound launch
is a pipeline stage: it stops and refuses a stage row or a vanished row even if
the client did not mark the launch as a stage. `dispatch set-status --force` on
a missing row reports `missing_row`, including with `--json`.

`session open --resume-work` carries the same
stage configuration digest as a fresh stage dispatch. If the stage or agent was
edited after the prompt was rendered, the launch is refused as changed between
claim and launch. A launch-id-bound pipeline stage launch without a digest is
refused. Restart the daemon after upgrading; the digest format changed.
The digest covers the stage and its effective agent, but not the `[sandbox]`
policy. The daemon resolves that policy at launch from its own configuration,
because the CLI and daemon read `THEGN_SANDBOX_*` overlays from different
environments.

For an ambiguous stage-open response, the CLI retries once with the same
launch id. The daemon replays the original session only when the full open
request matches; reusing that id with a changed request is refused. This replay
registry is in memory and does not reconcile launches across daemon restarts.

Finished rows (not review tasks) older than 90 days are pruned during
background maintenance unless their status is `keep`, their worktree is still
registered, an active autopilot run uses them, or a retained child points to
them. `thegn db vacuum` does not run this prune.

- `thegn doctor [--strict] [--fix]` — resolved terminal capabilities, release channel,
  environment, sandbox/replay/usage readiness, and configured SSH persistence.
  `--strict` exits nonzero only when a sandbox backend/floor, reachable daemon
  version, or configured SSH persistence precondition fails. Optional features
  and update notices remain informational. See [[terminal-compatibility]] and
  [[debugging]].
  Its sandbox section also reports how sandboxed panes see git metadata; the
  same exposure appears in `--json` output. The `host_discovery` row redacts
  the tailnet name and control URL by default; `thegn doctor --full` (alias
  `--unredacted`) prints them, and `doctor bundle` archives the redacted
  view.
  By default it also previews stale worktree registry rows; `--fix` removes only
  rows proven to belong to another workspace instance or to a missing local
  checkout that Git no longer lists.
- `thegn keys list` — every effective binding, from all three sources.
  The same set [[keybindings]] shows.
- `thegn keys validate` — non-zero on a chord conflict, so it works in a
  pre-commit hook.
- `thegn config` — read and explain resolved config; see
  [[configuration]].
- `thegn completions <shell>` — shell completion. Your package manager
  already installed these for `thegn` and `tg`; run it yourself only for
  a `cargo install`ed or hand-copied binary — never as an `eval` in your
  shell rc, which would launch thegn again in every pane it opens.
  `thegn doctor` says whether an installed file is stale. Worktrees,
  repos, sessions, profiles and config keys complete live; branches and
  PRs do not, deliberately. `--profile` offers matching on-disk profiles
  from a bounded scan, along with those that have a `[profiles.<name>]`
  table, and config keys include top-level tables your config does not set yet.

`thegn open <repo>` takes a path anywhere inside a repo, or a unique repo
basename, and raises it in a running instance — the remote control.
`thegn agent run --agent <role> --backend <name>` pins a configured backend
for one run. Without `--backend`, a role with ordered backends prefers known
usage headroom, then uses an eligible unknown backend in configured order.
`--wait` retries a recognized quota response once on the next backend with
known headroom. See [[agent-integrations]] and
[[configuration]].
