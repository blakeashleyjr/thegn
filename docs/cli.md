# The `thegn` CLI contract

The TUI is the product; the CLI is the launcher, the remote control, and the
automation surface. This page is the stable contract scripts and agents can
rely on.

## Select an installation

Use `--instance stable` or `--instance dev` with the global options. For
example, `thegn --profile work --instance stable api call issues.list` runs
the stable installation with its config, state and daemon paths. `--instance
dev` selects the installation managed by `just live`.

`thegn instance env stable|dev [--json] [--unset]` prints the selected
environment. Scripts can use `--unset` to remove inherited instance and
secret overrides before applying the exported values. `thegn instance exec
stable -- git push` runs a command directly with that clean environment and
returns its exit status; no shell parses the command arguments.

For hooks, run a check through `instance exec` inside the pre-push hook. Run
`thegn instance exec stable -- git push` from the shell after the hook has
passed; do not put the push command in the hook itself.

## Grammar

Noun-verb namespaces mirror the domain model (repo → workspace → worktree):

| Group         | Commands                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | Channel |
| ------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------- |
| Workspace     | `wt list\|new\|rm\|folder\|reopen\|prune\|diff\|disk\|clean` · `repo list\|recent\|trust\|provenance\|forget` · `program` — Manage programs (multi-repo groups — grouping only, no policy; alias: `project`; `list\|create\|rename\|rm\|assign`) · `open <repo>` · `info` · `map` · `land` · `integrate` · `merge` · `stop --project <slug>\|--worktree <path> --dry-run` · `release prepare --bump <alpha\|beta\|rc\|patch>` · `search <pattern> [--regex\|--structural] [--replace <tpl> [--apply]]` — workspace find & replace (read/write scoped)                                                                                                                                                                                                                                                      | stable  |
| Privacy       | `scrub [--check\|--apply] [--paths PATH ...] [--include-dirty] [--json]` — check or rewrite private strings in worktree text files                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | stable  |
| Forge         | `pr` · `issue` · `dispatch` · `supervise` · `kaneo` · `ci` · `autopilot status [--repo PATH] [--json]` — Read-only issue-to-PR supervisor audit                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | stable  |
| Environments  | `env list\|show\|status\|set\|clear\|up\|down\|forward\|provision\|deprovision\|snapshot\|snapshots\|restore\|image-bake\|create\|rm\|test\|pull\|reap\|adopt\|disown\|sync-retry\|pool-fill` · `zone` · `host` · `builder status\|list\|admit` inspect SSH builder headroom and job queue, or ask for an admission decision · `placement` · `fleet` — provider sandbox inventory (`list\|cost\|inspect\|remotes`) and durable agent lane queue (`lanes add\|list\|show\|status`) · `job` · `sandbox` · `debug` · `browser setup` — install the pinned native agent-browser CLI · `mcp` · `plugin`                                                                                                                                                                                                         | stable  |
| Session       | `session move\|list\|search\|open\|fork\|close\|send\|snapshot\|attach\|wait\|split\|record\|leases` · `notify` · `automations` — Inspect trusted automation rules, dry-run an event fixture, or manage stored rules (`list\|test\|add\|rm\|runs`), and the automations kill switch (`pause [--kill-sessions] [--json]\|resume`) · `lead` — The same kill switch for the Lead (`pause [--keep-sessions] [--json]\|resume\|status [--json]\|login [--mcp <server>]`) · `inbox` — The native inbox, mail, Todoist or any command (`list [--account <a>] [--unread] [--json]\|test <account> [--json]\|status [--json]`) · `logs` · `share` · `forward` · `sandbox-argv` · `events` — Stream the daemon's filtered live event feed (`events tail`) · `views` — Follow the daemon's view topics (`views tail`) | stable  |
| Control plane | `serve` · `session` · `attach` · `pair` · `api list\|coverage\|schema\|call` · `proxy` — Model proxy: status/stats (read), start/stop (admin) (`status\|stats\|start\|stop`) · `agent list\|backends\|sessions\|run\|result`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | stable  |
| Credentials   | `creds list [--json]` · `creds show <name> [--json]` · `creds audit [--since 1d] [--json]` — Show configured credential references, their consumers, and value-free audit history                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | stable  |
| Meta          | `instance env` · `instance exec` — Select an installation environment · `voice setup\|status\|model list\|model pull\|model rm` · `config` · `usage [--json] [--tokens]` — Per-account AI usage windows as a table or JSON · `secret` — Credential broker: store/remove/list/migrate/seal/audit secrets, rotate SSH keys (`set\|rm\|list\|migrate\|seal\|audit\|ssh rotate`) · `keys` — Inspect and check keybindings: `list`, `validate`, `hints` · `theme` · `skills` · `doctor` · `db` — Inspect or reclaim unused state database space (`vacuum`, `tidy`) · `setup` · `completions`                                                                                                                                                                                                                    | stable  |
| Group         | Commands                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | Channel |
| ------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------                                                                                                                                                 | ------- |
| Workspace     | `wt list\|new\|rm\|folder\|reopen\|prune\|diff\|disk\|clean` · `repo list\|recent\|trust\|provenance\|forget` · `program` — Manage programs (multi-repo groups — grouping only, no policy; alias: `project`; `list\|create\|rename\|rm\|assign`) · `open <repo>` · `info` · `map` · `land` · `integrate` · `merge` · `stop --project <slug>\|--worktree <path> --dry-run` · `release prepare --bump <alpha\|beta\|rc\|patch>` · `search <pattern> [--regex\|--structural] [--replace <tpl> [--apply]]` — workspace find & replace (read/write scoped)                                                                                                                                                                                                                                                      | stable  |
| Privacy       | `scrub [--check\|--apply] [--paths PATH ...] [--include-dirty] [--json]` — check or rewrite private strings in worktree text files                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | stable  |
| Forge         | `pr` · `issue` · `dispatch` · `supervise` · `kaneo` · `ci` · `autopilot status [--repo PATH] [--json]` — Read-only issue-to-PR supervisor audit                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | stable  |
| Environments  | `env list\|show\|status\|set\|clear\|up\|down\|forward\|provision\|deprovision\|snapshot\|snapshots\|restore\|image-bake\|create\|rm\|test\|pull\|reap\|adopt\|disown\|sync-retry\|pool-fill` · `zone` · `host` · `builder status\|list\|admit` inspect SSH builder headroom and job queue, or ask for an admission decision · `placement` · `fleet` — provider sandbox inventory (`list\|cost\|inspect\|remotes`) and durable agent lane queue (`lanes add\|list\|show\|status`) · `job` · `sandbox` · `debug` · `browser setup` — install the pinned native agent-browser CLI · `mcp` · `plugin`                                                                                                                                                                                                         | stable  |
| Session       | `session move\|list\|search\|open\|fork\|close\|send\|snapshot\|attach\|wait\|split\|record\|leases` · `notify` · `automations` — Inspect trusted automation rules, dry-run an event fixture, or manage stored rules (`list\|test\|add\|rm\|runs\|pause\|resume`) · `lead` — The Lead kill switch (`pause [--keep-sessions]\|resume\|status [--json]\|login [--mcp <server>]`) · `inbox` — The native inbox, mail, Todoist or any command (`list [--account <a>] [--unread] [--json]\|test <account> [--json]\|status [--json]`) · `logs` · `share` · `forward` · `sandbox-argv` · `events` — Stream the daemon's filtered live event feed (`events tail`) · `views` — Follow the daemon's view topics (`views tail`)                                                                                      | stable  |
| Control plane | `serve` · `session` · `attach` · `pair` · `api list\|coverage\|schema\|call` · `proxy` — Model proxy: status/stats (read), start/stop (admin) (`status\|stats\|start\|stop`) · `agent list\|backends\|sessions\|run\|result`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | stable  |
| Credentials   | `creds list [--json]` · `creds show <name> [--json]` · `creds audit [--since 1d] [--json]` — Show configured credential references, their consumers, and value-free audit history                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | stable  |
| Meta          | `instance env` · `instance exec` — Select an installation environment · `voice setup\|status\|model list\|model pull\|model rm` · `config` · `usage [--json] [--tokens]` — Per-account AI usage windows as a table or JSON · `secret` — Credential broker: store/remove/list/migrate/seal/audit secrets, rotate SSH keys (`set\|rm\|list\|migrate\|seal\|audit\|ssh rotate`) · `keys` — Inspect and check keybindings: `list`, `validate`, `hints` · `theme` · `skills` · `doctor` · `db` — Inspect or reclaim unused state database space (`vacuum`, `tidy`) · `setup` · `completions`                                                                                                                                                                                                                    | stable  |

`thegn voice` is stable; native capture is available only in builds that include native voice support. See [voice help](help/voice.md) and [release verification](voice-verification.md).

`thegn issue handoff THE-123` creates and prints the current worktree's
writable per-issue handoff directory. It matches the path from
`just agent-context THE-123` and does not open the state database.

Launch presets stay CLI-only because their configuration and environment
resolve in the local compositor.

### Channels

Stable verbs are available in every build. Dev verbs are available in the dev
channel (`.#dev` flake output, the dev instance, or `channel = "dev"` in the
instance's `config.toml`); a stable build refuses
dev-only verbs with a message identifying each as a dev-channel feature and
directing you to the dev build or the setting that enables it. Remote offload
(`host`, `placement`, `fleet`, `job`, Sprites and Vercel environments) is
stable. Plugin app tabs are stable. The stable/dev matrix is shown by
`thegn doctor` and [release channels](help/release-channels.md).

`voice setup [--language en|auto] [--model NAME] [--kind embedded|http|command|hex]`
configures dictation. Setup confirms model size before download;
`--yes` accepts it in scripts, and `--model-path PATH` uses a local GGML file.
HTTP setup accepts a full `--endpoint` and optional `--credential` secret reference;
`--final-only` avoids repeated audio billing for live previews. `voice status
--json` reports readiness without microphone access. `voice model list --json`,
`voice model pull NAME [--yes]`, and `voice model rm NAME` manage pinned artifacts.
Native capture needs a build with native voice (default on Linux glibc and
macOS; absent from musl and the Linux release tarball). See [voice help](help/voice.md) and
[release verification](voice-verification.md).

`thegn api list [--json]` prints the capability catalog, and
`thegn api coverage [--json]` prints the per-surface coverage ledger. Its JSON
form also includes the current counts for the API dogfooding ratchets.
`thegn api schema` prints the control wire schema.
`thegn api call <cap> [--params '<json-object>'] [--idempotency-key KEY]` calls a nonstreaming HTTP
capability over the control socket; `--params` is a JSON object and is optional
when the capability takes no parameters. Streaming routes such as
`sessions.attach` must use their streaming client instead.
`--idempotency-key` makes a create safe to retry: when the outcome is unknown,
repeat the exact call with the same key and it runs at most once. The flag is
refused locally for a malformed key or a capability that is not keyed.

`thegn autopilot status [--repo PATH] [--json]` shows read-only issue-autopilot
run summaries for the selected repository (the current repository by default).
`thegn usage [--json] [--tokens]` prints local per-account usage windows and,
with `--tokens`, host-wide token totals from local transcripts.

`thegn worker spawn --env <agent-only-env> (--prompt <text>|--prompt-file <path>)
[--worktree <path>] [--billing included|metered] [--model <m>] [--effort <e>]
`issue tracker create --title TITLE [--body-file PATH]`creates a Linear
tracker issue through the repo-selected account. Optional`--children-file`accepts a JSON array of up to 50 child drafts; use`--parent`for an existing
parent or`--title`to create the parent first.`--account`, `--project`,
`--parent`, repeatable `--label`, `--priority`, `--dry-run`and`--json`select
the account and issue fields or print prepared payloads without writing.`issue tracker close <provider:key> --account NAME [--comment TEXT-or-@FILE]`marks the issue Done before posting the optional comment. A comment failure
reports the completed close. Agent calls to`issues.create` require an explicit
sandbox tracker-write grant and are denied by default.

[--budget-usd <usd>] [--issue <id>] [--wait [--timeout <secs>]] [--json]`starts
a cloud worker: an agent running on a cloud provider that thegn cannot shell
into.`thegn worker list [--env <env>] [--active]`, `status <id>`,
`transcript <id> [--after <seq>] [--limit <n>]`, `send <id> --message <text>`,
`interrupt <id>`, `collect <id>`, `cancel <id>`and`approve <id> --request <request-id> [--deny]`drive it through the`workers.*`capabilities; each takes`--json`. Provider text (transcript,
status note, artifact labels) is untrusted and is wrapped as
`{"untrusted": true, "text": ...}`. The MCP tools `workers.spawn`, `list`,
`status`, `transcript`, `send`, `interrupt`, `collect`and`cancel`mirror the
CLI;`workers.approve`is admin-only and never an MCP tool.`thegn agent run --env <agent-only-env>`and MCP`agents.run`with such an env
spawn a worker and refuse`--keep-running`, `--pull`, `--backend`and any
harness other than`worker`.

`thegn worker adopt --env <agent-only-env> --session <id-or-url> [--issue <id>]
[--branch <name>] [--worktree <path>] [--dispatched-at <unix-secs>] [--json]`
records a cloud session that already runs outside thegn (`{created, session}`).
`thegn worker archive <id> [--outcome completed|failed|cancelled] [--json]`
closes the local record of a session thegn cannot follow (`{session}`).
Neither calls the provider.

`thegn builder status [ENV] [--json]` probes one configured
`[env.<name>.builder]` SSH environment, or all configured builders when `ENV`
is omitted. `thegn builder list [--json]` also probes every configured builder.
Both emit schema 1 JSON with a `builders` array. Each row contains `env`, `host`,
`state` (`up` or `unknown`), `heartbeat_age_ms`, `headroom`, `jobs`, and `reason`;
the heartbeat is the age of this command's successful probe, so it is `0` for
`up` and `null` for `unknown`. `thegn builder admit <ENV> [--json]` emits schema 1
JSON with `env`, `host`, `decision` (`admit`, `queue`, or `refuse`), `reason`,
`headroom`, and `jobs`. A failed probe or configured resource floor refuses;
existing running or queued work queues; an idle builder that meets its floors is
admitted. These commands use the local SSH transport and do not read or store a
private key. In a sandbox that hides private-key files, pass through an
authorized `SSH_AUTH_SOCK` socket with the configured builder identity loaded
in the agent. The socket must be reachable by the CLI process; without an
authorized agent or another usable authenticated SSH connection, the probe
fails and status reports `unknown` or admission returns `refuse`.

`session open --resume-work <row>` resumes an eligible unfinished pipeline row
through the roster: it refuses an unstamped spawning/running source
whose worker may still be live, reconciles eligible parked or exited work, and
atomically admits the finisher against the stage's duplicate/capacity gate
(refusal leaves the source unchanged). It renders the new row's exact id and
artifact target into the stage prompt, with the source artifact and
git status/diff-stat facts carried as bounded, untrusted recovery data (prior
terminal output is not replayed).

`session open --track <issue>` is the plain-open path for an ad-hoc worker. It
requires `--worktree`, reserves a roster row for the supplied issue id (for
example, `linear:THE-1976`) before opening the session, then publishes the
session identity onto it; if publication fails, only the new session is torn
down and a concurrent verdict or competing binding is preserved, with the
refusal naming the row, validated session id and teardown outcome. The row is
visible to `dispatch list`, `dispatch wait` and `dispatch verify`. For a lane
without an issue, `session open --brief-file F [--vars key=value]` reads the prompt from a
file; repeatable `--vars` bindings render `{key}` placeholders in that file.
`--brief-file` and `--vars` are for plain opens and cannot be combined with
`--prompt`, `--issue` or `--resume-work`; `--vars` requires `--brief-file`.

For `session snapshot`, `session attach`, and `session wait`, provide exactly
one target: positional `SESSION` or `--session SESSION`. `snapshot` emits the raw ANSI screen
by default, or plain rows with `--text` and geometry plus base64 ANSI with
`--json`; `attach` streams live output until Ctrl-C without stopping the
session. `wait` accepts
`--until exited|idle|blocked|done|match:<regex>|screen:<regex>|stable:<ms>` and
optional `--timeout <ms>`; a timeout exits 2. `session send` types text, or with
`--key <KEY>` (repeatable, at most 64) presses named keys such as `up`, `esc`,
`f5` or `ctrl+c`; `--paste` sends the text as a paste and cannot be combined
with `--key`. Select the target with `session send --session SESSION`;
`--enter` appends a carriage return. `session wait --json` emits machine-readable
output, and `session list --live` omits exited sessions. `session split
--session SESSION [--dir right|down] [PROGRAM ...]` opens a sibling pane. A
bare `session record <session>` starts recording; `--status` queries its status
and `--stop` finalizes it. Native harness sessions can be forked with
`session fork <session> --harness <harness>`.

`session search <query> [--scope worktree|workspace] [--regex] [--json]`
searches the daemon's retained live history and recent exited-session tombstone
tails. Workspace is the default; worktree scope uses the current directory.
Closed-session hits include `closed_at_ms`; their original per-line capture
time is unavailable. Output is bounded and reports `truncated` in JSON when a
limit cuts the results.

`thegn stop --project <slug> --dry-run [--json]` or `thegn stop --worktree
<path> --dry-run [--json]` prints the registered dispatch and lane ownership
records for a target. Rows without a verifiable process start identity are
reported as refused. Stopping processes is not available until launch records
persist identities that can be checked safely.

`session fork <id>` asks the daemon to start a new PTY from a live session.
Use `--scrollback` for a bounded handoff, `--tab` for a new tab, and
`--fork-worktree` to create a separate worktree first. `--json` includes the
child's `forked_from` lineage without exposing the launch recipe.

`session open --stage --chunk`, `dispatch claim --chunk`, and
`dispatch put --chunk <file>` record the chunk a row dispatches under through
one atomic admission decision. The file's `files:` frontmatter (globs: `*`
within a segment, `**` across) is checked against every active sibling scope
for that issue and worktree;
overlaps and unmet `after:` dependencies refuse without leaving a row. Active
siblings whose scope cannot be read or parsed also refuse with the row and path
named. `dispatch claim --allow-scope-overlap <reason>` and
`dispatch put --force --force-reason <reason>` are explicit, audited overrides;
`session open` has no override. A `dispatch put` row recorded without
`--session` names no worker, so a pane exit never stamps it (a daemon session id
that matches no row is stale); close it with `dispatch set-status`. Pass
`--session <id>` to give the row an identity. Scope display:
`dispatch list` carries a `chunk` column (the file's basename), and JSON rows
carry `chunk_path` plus `chunk_files_from_file_at_display_time` (the parsed
`files:` list read at display time, not a claim of admitted ownership).

The legacy bare verbs (`list`, `diff`, `disk`, `clean`, `repos`, `recent`)
keep working forever with byte-identical output; they are merely hidden from
`--help`. Global flags everywhere: `--config`, `--log-level`,
`--set key=value` (repeatable), `--profile <name>`.

## Worktree targeting

Every verb that acts **on** a worktree (rather than taking one as its object)
uses the same scope selector: `--worktree <path>`. When the flag is omitted,
the target resolves in order:

1. `$THEGN_WORKTREE` (injected into every thegn pane), if it exists locally;
2. the git toplevel of the current directory;
3. the current directory itself.

Note that step 1 **overrides your current directory** inside a thegn pane: a
script that `cd`s into a _different_ repo and runs, say, `thegn sandbox-argv`
or `thegn placement plan` with no `--worktree` targets the **pane's** worktree,
not the directory it stands in. Pass `--worktree .` (or an explicit path) to
target the cwd regardless of the pane. (`sandbox-argv` and `placement plan`
adopted this shared resolution in 0.1.0-alpha.1; they previously used the raw
cwd only.)

Verbs whose argument **is** the object keep positionals: `wt rm <target>`
(path or branch), `wt new [name]`, `merge add [worktrees…]` (multi-target),
`open <repo>` (a repo, not a worktree).

Two verbs keep their own default rule: `wt disk` scans **all** known
worktrees unless `--worktree` narrows it to one, and `placement explain`
shows the most recent decision overall unless `--worktree` filters it.
An explicit relative `--worktree` (such as `.`) is resolved against the
current directory to the owning local Git worktree root, so
`placement plan --worktree .` and `placement explain --worktree .` match the
worktree's pins and decision traces.

`placement budget --scope <scope>` refuses to set a cap or kill-switch on a
scope nothing charges (anything other than `global`, `zone:<configured zone>`,
`provider:<configured provider>`); every mutation of an unknown scope requires
`--force`, even if an earlier release wrote a row for that scope.

The legacy trailing worktree positional on actions that flatten
`WorktreeTarget`, including target-bearing `env` actions, `placement plan|explain`,
`merge rm|land`, `land`, and `sandbox-argv`, still parses but is deprecated
and hidden from help; passing both the flag and the positional is a usage
error. Scripts should move to `--worktree`. A usage error exits with clap's
argument-parse code (`2`) and is **permanent — do not retry it** (see the
exit-code note below); it is distinct from the retryable runtime failures the
table describes.

### thegn info

`thegn info` explains the effective workspace or worktree settings and the
layer that supplied each value. Use `--workspace` or `--worktree` to inspect a
different target, or `--json` for the stable machine-readable report.

```sh
thegn info [--workspace SLUG|PATH] [--worktree PATH|BRANCH] [--json]
```

The JSON document has top-level keys such as `schema`, `target`, `workspace`,
`workspace_stats`, `worktree`, `sessions`, `settings`, `backends`, `overrides`,
and `notes`.

## Headless worktree lifecycle

```sh
wt=$(thegn wt new fix-parser --repo ~/code/app)   # prints the path only
cd "$wt"
thegn wt rm fix-parser --yes                      # teardown + git + DB
```

`wt folder <worktree> (<name> | --clear)` assigns or clears a sidebar folder.
`wt reopen <path>` clears a worktree's close record and adds it back to the
sidebar without starting a pane.
`wt claim [<path>...]` records this thegn instance as the owner of its unowned
worktrees, or takes over the named ones, so other instances leave them alone.
`wt new --program <name> [--repos <names>]` creates a feature across a
program's member repositories. `wt clean [--worktree <path>] [--all] [--force]`
cleans build artifacts for one or all known worktrees.

`wt new` reuses the TUI wizard's pipeline (branch naming templates, base
resolution, the serial git-mutation lock, DB registration) but never
provisions a sandbox — the compositor prepares lazily on first open.
Use `--isolation standard` or `--isolation sealed` to override the worktree's
inherited sandbox profile. The worktree stores a pin only when the choice
differs from its effective default — the wizard's **Isolation** row cycles
`standard` and `sealed`, so choosing the effective default stores no pin.
Inspect it with `thegn sandbox profile show`; change it with
`thegn sandbox profile set <standard|sealed>` or remove the override with
`thegn sandbox profile clear` to inherit again. Each profile command accepts
`--worktree <path>`.
`wt rm` runs provider/sandbox teardown synchronously. `--yes` skips only the
confirmation prompt; a failed sandbox pull still refuses removal and keeps the
sandbox and worktree row. `--discard-sandbox` permits losing unpulled or
uncommitted sandbox work and prompts with the sandbox name unless paired with
`--yes`. Deprecated `--force` aliases `--yes --discard-sandbox --discard-changes`
and warns on stderr. The combined flags keep the legacy forced-removal behavior for
blocking hooks and offline remote branch resolution. A provider-confirmed
not-found sandbox is reported as already gone and does not block removal. Git
removes the worktree before the command cleans every DB row, including tab
groups, so a removed worktree is never resurrected at the next launch.

### `wt prune`

```sh
thegn wt prune [--merged [--cherry] [--contained]] [--merged-into BRANCH[,BRANCH...]] [--ignore-thegn-metadata] [--missing] [--target BRANCH] [--apply] [--delete-branch] [--wip --stale-days N] [--json]
```

The command classifies each candidate branch as `ancestor`,
`patch-equivalent`, `empty`, `unique`, or `unknown`. By default, `--apply`
removes clean, idle ancestor worktrees and keeps their branches. `--cherry` also
allows patch-equivalent branches and branches whose tip equals the target.
`--contained` also allows a branch whose merged tree matches the target or a
local branch already merged into it, and reports the containing ref. These
modes combine: `--cherry` and `--contained` add eligible classes to `--merged`.
`--merged-into A,B` selects multiple protected bases; a branch is eligible when
its exact tip is an ancestor of any listed base. When supplied, the list replaces the
default base; `--target` still selects the classification target.
Patch classification is limited to 256 branch-only commits; a branch without
a merge base or above the limit is `unknown`. Without `--apply`, the command
only reports what it would remove. `--missing` removes only stale local database
rows whose folders are confirmed absent; it leaves any Git worktree registration
and branch untouched. Provider and remote rows are kept. `--delete-branch` opts
into branch deletion. With `--wip --stale-days N`, a dirty worktree at least N
days old is committed as `wip: preserved before prune`; its branch is kept even
when `--delete-branch` is also given so the commit remains reachable. Each
`--ignore-thegn-metadata` opts into treating changes under the checkout's root
`.thegn/` directory as disposable metadata; tracked changes beneath `.thegn/`
remain dirty. Prune removes only verified metadata
and invokes Git worktree removal without force. Apply rechecks identity, base
tips, cleanliness, Git locks, and ownership holds under teardown admission.
Queued or running fleet lanes, merge-queue rows, live sessions and dispatches
keep their worktrees. Only `.thegn/` metadata dirt is disposable: apply removes that
directory after checking its canonical path is inside the worktree, then removes
the worktree without force.

Worktrees are inspected in parallel, and progress goes to stderr. `--json` writes
NDJSON as results arrive, in no particular path order. Each worktree gets one line:

```json
{"type":"worktree","path":"/w/a","action":"remove","class":"ancestor","reason":"merged","delete_branch":false,"branch_retained":null,"size_bytes":null}
{"type":"worktree","path":"/w/b","action":"keep","class":"unique","reason":"not-merged","dirty_path":null}
```

`action` is `remove` (dry run), `removed`, `failed` or `keep`. The last line is
`{"type":"summary","target":…,"applied":…,"removed":…,"kept":…,"skipped":…,"failed":…}`,
where the last four are counts. If a run is interrupted, the lines already
written stay valid and the summary line is missing.

`wt new --batch FILE` creates one lane for each non-comment, non-blank line in
the file. Each line is `<name>` or `<name> <base>`; a per-line base overrides
the shared `--base`. The complete file is validated before the first checkout.
The batch form accepts the usual `--repo`, `--env`, `--isolation`,
`--exact-branch`, `--folder` and `--json` options.

## Build lanes (`wt disk --lanes`)

```sh
thegn wt disk --lanes [--worktree PATH] [--json]
thegn wt disk --lanes [--worktree PATH] --apply [--json]
```

Build lanes are the coordinator's per-lane build sandboxes: the immediate
subdirectories of a checkout's `target/lanes/` — the 129 GiB the repository
hygiene audit found with no owner attached. `--lanes` inventories exactly one
checkout's lanes, largest first. Without `--apply` it is a report: it removes
nothing, rewrites nothing, does not touch the `worktree_disk` cache, and visits
no other worktree. `--all` is a usage error here, because a lane inventory is
scoped to one checkout.

Each lane is measured with the same apparent-byte walk as `thegn disk`, so the
two surfaces agree byte for byte. `BYTES` is the whole lane directory and
`BUILD` is the regenerable output inside it: a lane that is a copy of the
repository contributes its `target/` subtree, a directory that is itself a
Cargo target dir contributes itself, and anything else contributes nothing.

Classification is evidence-based, and every row prints its reason:

- **Owner** — checkout lanes use their own git checkout (`HEAD`'s branch), read
  from a `.git` directory or a linked worktree's `gitdir:` file. Bare target
  lanes use a `.thegn-lane-owner` regular JSON file with `creator_path`,
  `worktree_id`, `created_at` and `last_used_at` (Unix seconds), read without
  following symlinks and bounded in size. The host refuses to publish a marker
  over that size limit and keeps any existing marker when it refuses. A marked
  bare lane is eligible only if its creator path is absolute, its parent
  exists, the creator is gone, the marker is older than the recent-activity
  window, and the lane has no `.git`, `Cargo.toml`, `src/` or `.rs` file.
  Missing, unreadable, symlinked, oversized, unregistered or mismatched markers
  and unverifiable creators remain unknown. Symlinked lane entries are listed
  as unknown and never followed.
- **Activity** — Cargo's per-profile `.cargo-lock` first (a `try_lock` that
  fails means a build is running; the probe never waits and releases
  immediately), then the newest write anywhere in the lane, compared against the
  same one-hour recency window the low-disk rule uses.
- **Eligibility** — `eligible` only for a build lane with a verified owner, no
  held lock, and no write inside that window. A held lock or a recent write is
  `held`; unknown ownership, an unreadable lane, or a non-build directory is
  `unknown`. Only `eligible` lanes contribute to the eligible total.

The report ends with lane count, total bytes, build output, eligible bytes and
the scan duration. `--json` emits one object with the same fields; each `lanes`
row carries `lane`, `path`, `bytes`, `build_bytes`, `kind`, `owner`, `branch`,
`activity`, `activity_evidence`, `eligibility` and `reason`.

### Reclaiming eligible lanes (`--apply`)

`--apply` reclaims the build output of the lanes the inventory classified
`eligible`. Review the dry run first: it lists every candidate, its estimated
`BUILD` bytes, and the reason each other lane is held or unknown.

Each candidate is re-inventoried immediately before anything is removed. The
lane directory's identity, its kind, the verified owner and branch, Cargo's
`.cargo-lock` probe, the newest write anywhere in the lane, and the measured
bytes must all still match the dry run; if any of them changed — the lane
started building, took another branch, or was replaced — the lane is left
touched and the new reason is printed. Ambiguous lanes are never reclaimed.

Removal takes only regenerable output. A checkout lane keeps its `.git`,
`Cargo.toml` and sources; only its `target/` subtree goes. A bare target lane is
removed whole only with a verified owner marker whose worktree ID matches an
absolute creator path registered in the worktree store, proving its creator is
gone while the lane is idle and contains no checkout or source files. Unmarked
lanes and lanes with a live or unverifiable owner remain unknown or held. The Cargo
build locks are held across each removal, and any failed or partial removal
makes the command exit non-zero. Measuring the next comparable build time is a
manual operator step; nothing measures rebuild cost. Nothing outside the
selected lane's output is touched: the checkout being scanned, other lanes, and
ordinary `target/` output stay.

The apply report lists each removed lane with the apparent bytes removed, every
lane left untouched with its reason, the total reclaimed, and the cleanup
duration. `--json` emits the dry-run `report` object plus `reclaimed_bytes`,
`removed` (`lane`, `path`, `bytes`), `skipped` (`lane`, `eligibility`, `reason`)
and `apply_duration_ms`; a skipped lane's `eligibility` is its report class, or
`retained` when the apply's re-check kept a lane the report had called eligible.
Removal is per lane, so a partial run is retryable: the lanes it could not
remove stay eligible for the next `--apply`.

Cleanup is opt-in and never runs automatically; to stop future cleanup, stop
passing `--apply`. After a real apply, record the `reclaimed_bytes` and skipped
lanes from the report together with the elapsed time of the next comparable
build in the issue handoff, so rebuild cost sits beside the recovered bytes.

## Environment selection

The environment command family also includes `env list [--json]`, `show`,
`status [--watch] [--interval SECS] [--json]`, `clear`, `up`, `down`, `forward`,
`provision`, `deprovision`, `snapshot`, `snapshots`, `restore`, `image-bake`,
`create`, `rm`, `test`, `pull`, `reap`, `adopt`, `sync-retry`, and `pool-fill`.
`status --interval` requires `--watch`; it controls the refresh interval in
seconds. Worktree-scoped verbs accept the shared `--worktree <path>` selector.

`env test <name>` checks a provider environment token. `env rm <name>` removes
an environment definition and forgets only the token thegn stored for it; shared
and foreign credentials stay. It fails when no global `[env.<name>]` table
exists, or, with a retry command, when the stored token may remain after the
definition is gone or when surviving config could not be read to verify that no
other reference remains (the token is then kept). `env create <name> --provider <kind>` creates or
updates one; additional provider settings are available as flags. `env forward
<port|local:remote>` forwards a port to localhost. `env clear [--worktree <path>]`
clears a worktree selection, while `env clear --workspace [--yes]` clears the
workspace selection.

`env up [--shell-ready | --wait]` starts the environment; the options conflict.
`env down --stop` parks supported machines so a later `up` resumes them.
`env down --force` permits destruction after pull-back failure and can lose
commits that were not pulled back. It also deletes a sprite whose creation
marker cannot be read, but never one another thegn instance has taken over. `env deprovision <id> [--env NAME]` destroys
one managed sandbox; `env deprovision --all [--env NAME] [--yes]` destroys
eligible sandboxes in that environment. `--all` requires confirmation, and
noninteractive use must pass `--yes`.

`thegn env set <env> [--worktree <path>]` selects an environment for one
worktree. `thegn env set <env> --workspace [--yes]` selects it for the workspace;
the command prints the number of registered existing worktrees without their
own env selection that will inherit it, and asks for confirmation when that
count is nonzero. `--yes` confirms for non-interactive use. If
`sandbox.main_env` names a local env, the main checkout stays on it unless the
main checkout already has an explicit worktree env selection. Selection
precedence is worktree > workspace > repo `.thegn.toml` > configured default.

`thegn env create <name> --provider ssh --ssh-host user@host[:port]
[--port PORT] [--jump-host user@bastion] [--transport ssh|mosh]` writes the
SSH connection into `[env.<name>.ssh]`. `--port` overrides a port in
`--ssh-host`; the default pane transport is `mosh`, or always `ssh` when a jump
host is set.

`thegn host add user@host[:port] [--port PORT] [--jump-host user@bastion]
[--transport ssh|mosh]` saves a selectable host in the state database.
`--port` overrides a port embedded in the target.

## Vercel orphan reap (`env reap`)

`thegn env reap --provider vercel [--apply] [--yes] [--json]` finds Vercel
sandboxes that carry this controller's tag but have no ledger record. It is a
dry run by default and prints names, ages, tags and a cost estimate.
`--apply` deletes only sandboxes that pass the tag proof, asks you to type
`yes` on a tty unless `--yes` is given, and refuses with no tty and no `--yes`.
A partial or unknown listing refuses `--apply`. It never runs automatically.
See [Vercel sandboxes](help/vercel-sandbox.md).

`thegn env reap --provider sprites [--apply | --unrecorded] [--yes] [--json]` is the Sprites
counterpart (`--unrecorded` is a read-only listing that refuses `--apply`). It lists orphans, sprites past `max_lifetime_secs` and sprites
"not recorded by this host", and `--apply` destroys only sprites the local
ledger recorded (never an unrecorded one). `thegn agent run --wait --pull` runs
`env pull` for the worktree after the agent exits. See
[Environments](help/environments.md).

`thegn env reap --workers [--unrecorded] [--apply] [--yes] [--json]` previews
or archives idle, completed agent-only workers that are unbound to registered
worktrees and have no uncollected result. `--unrecorded` lists provider workers
without a ledger row and never acts on them.

`thegn env adopt <sprite> --env <S> [--yes] [--json]` registers an existing
sprite after showing its name, status, `created_at`, this host's controller id
and the account fingerprint; type the sprite name back on a tty, or pass
`--yes`. Adoption leaves the sprite itself unchanged at that time. Registration
gives thegn authority to destroy it later (including on `env down`, `env reap`,
`land --release-sandbox`, worktree deletion, and the opt-in reaper) and counts
it toward `max_instances`. `thegn land --release-sandbox`
destroys a provider worktree's proven sandbox after a successful land (the
default keeps it). `thegn agent run --wait --keep-running` skips the stop of a
Fly or machine0 machine after the run. See [Environments](help/environments.md).

`thegn env disown <sprite>` relinquishes the current controller's Sprites
ownership without contacting the provider. The sprite's current state is
unchanged; the old controller's `env reap` omits it, and `env reap --apply`
will not delete it. Use this when handing an existing sprite to another
controller. See [Sprites](help/sprites.md).

## Filling the warm pool (`env pool-fill`)

`thegn env pool-fill [--worktree W] [--size N] [--json]` provisions the missing
warm spares for a worktree's project and provider env, one at a time, in the
foreground. `--size N` (0 to 8) first saves the per-project pool target, the
same setting as the TUI's warm-pool keys. The command never destroys anything:
`--size 0` only turns the pool off, and the TUI drains extra spares. It refuses
Vercel envs (their pool target is always 0) and envs that are not provider
envs, and it stops with a retry message while the TUI's own reconcile holds the
pool lease. A claim made from a CLI or daemon process does not refill the pool;
it prints a hint to run this verb. See [Environments](help/environments.md).

## Retrying a failed pull-back (`env sync-retry`)

`thegn env sync-retry [--json]` retries the pull-back for every journal entry in
state `Failed` whose worktree directory exists. It never destroys a sandbox, and
exits nonzero while any entry still fails. A failed pull-back on close shows a
warning that names this verb.

## Headless agent runs

```sh
thegn agent run --agent <name> --worktree <path> (--prompt <task> | --brief-file <file>)
```

Choose exactly one of `--prompt` and `--brief-file`. Repeat `--var KEY=VALUE`
only with `--brief-file`. `--agent` selects a configured agent/tool or a bare
harness id; `--backend <name>` pins a backend and `--env <name>` persists the
worktree's environment pin, the same pin changed by `env set`. `--track <issue>` records the run in the dispatch roster;
`--account <name>` qualifies that identity and requires `--track`.
`--supersede` abandons the issue's active row, even a live one, and requires `--track`.
`--wait` waits for completion (default timeout 3600 seconds); an explicit
`--timeout <secs>` requires `--wait` and changes that limit. `--pull` fetches provider sandbox commits after exit, and
`--keep-running` leaves supported machines running; both require `--wait`.
`--json` emits machine-readable output.

`thegn agent result` reads a run started without `--wait`. Pass exactly one of
`--row <dispatch-row>` or `--session <session-id>`, with optional `--json`.

`agent run` starts the pane daemon when none is running. It refuses with the
reason when `[daemon] enabled` is false, `THEGN_NO_DAEMON` is set, or it runs
inside a sandbox.

## Pane daemon (`daemon`)

`thegn daemon start` starts the pane daemon in the background, or reports the
one already running. `thegn daemon status` prints its pid, version, uptime, live
sessions and last recorded exit, and exits 1 when none is running.
`thegn daemon restart [--yes]` stops and starts it; it asks before ending live
sessions and refuses without a terminal unless `--yes` is given.
`thegn daemon stop` stops every daemon of this state directory. Bare
`thegn daemon` runs the daemon in the foreground.

## Listing provider sandboxes (`fleet list`)

`thegn fleet list [--env <name>] [--all] [--json]` lists provider sandboxes
and their worktree ownership. Not-running rows are hidden by default; `--all`
includes them, and the default output reports the number hidden.

## Fleet lane status

`thegn fleet lanes status [--queue <name>] [--json] [--watch]` reports counts
and one row per durable lane attempt. `--watch` refreshes the read-only
snapshot every second and prints when durable rows change. JSON uses schema
version 1 with the keys `schema`, `generated_ms`, `counts`, and `lanes`; each
lane has `id`, `queue`, `issue`, `state`, and optional `model`, `reviewer`,
`commits_ahead`, `verdict`, `verify`, `landed`, and `report_line`. Unavailable
projections are omitted. Human rows are capped at 120 display columns.

## Inspecting a sprite (`fleet inspect`)

`thegn fleet inspect <sprite> --env <S> [--policy] [--probe] [--json]` reads
one sprite's status, `created_at` and URL auth. `--policy` reads the memory
policy; `--probe` runs a health check inside the sandbox and can wake a cold
sandbox. Errors never print the request URL.

## Listing remote health (`fleet remotes`)

`thegn fleet remotes [--sort n|s|l|m|d|t|c|v] [--filter <text>] [--width <cols>]`
prints a table of every remote sandbox with state, load, memory, disk, lifetime
and spend, plus a summary strip. It reads stored health samples without probing
and keeps a sleeping sandbox's last sample greyed. Sorting defaults to worst
severity first; columns drop from the right to fit the requested width.

## Warming the devShell cache (`sandbox warm-devshell`)

`thegn sandbox warm-devshell [--json]` runs `nix print-dev-env --json` in the
current repository's main checkout and writes the cache read by
`[sandbox] inject_devshell` (0600 file, 0700 directory). It evaluates the
flake as you; nothing runs it automatically.

## Provisioning in `agent run --json`

`thegn agent run --json` carries `provision`: `none`, `claimed_spare` or
`provisioned`.

## Forgetting projects (`repo forget`)

`thegn repo forget [--keep <path>] [--copy-from <DB>] [--apply] [--json] [paths...]`
removes project rows from this instance's database only; files, worktrees and
branches are untouched. `--copy-from <DB>` first seeds this instance's empty
state dir from another instance's database (SQLite backup, verified), then
forgets. It refuses when this instance already has a `thegn.db`, when the
schema differs, or when source and destination are the same file; the source is
never written. See [Running two instances](help/two-instances.md).

## Embedded and configured skills (`skills`)

```text
thegn skills list [--json]
thegn skills show <name> [--json]
thegn skills seed [--worktree <path>] [--json]
```

`list` prints deterministic metadata for the merged skill registry; `show`
prints one canonical, unmarked `SKILL.md` without writing anything. When stdout
is an interactive terminal, `show` neutralises terminal control and invisible
formatting characters before display; redirected output stays byte-identical to
the canonical document. The three
shipped skills are compiled into the binary, so both commands work without a
network, a state database, or prior setup. Directories in `[skills].user_dirs`
extend that set from immediate `<name>/SKILL.md` packages. Discovery is
bounded and non-recursive, and the shipped entry wins if a configured package
reuses its name; unreadable or invalid packages are reported as diagnostics
without hiding the rest of the registry.

`seed` applies the explicit phase to one worktree, using the normal
`--worktree` resolution above. It selects the distinct harnesses referenced by
configured agents and pipeline stages (Claude when none are configured), and
writes only their native project layouts:

- Claude: `.claude/skills/<name>/SKILL.md`
- Codex: `.agents/skills/<name>/SKILL.md`
- Pi: `.pi/skills/<name>/SKILL.md`

A configured harness without a project skill layout is diagnosed and skipped.
Selection also respects each skill's harness list, lifecycle `when`, and
feature `gate`: the bundled `supervise` entry is always eligible, `mq` requires
the merge queue, and `pipeline` requires at least one configured pipeline
stage. All three permit create, startup, and explicit seeding. `[skills]
enabled = false` disables automatic create/startup seeding; it does not disable
an explicit `skills seed` command.

Every file thegn writes carries `thegn_managed`, the shipping version, and a
SHA-256 hash of the canonical unmarked document. A current managed file is a
no-op; an unmodified older managed file is updated. An unmarked file is
user-owned, and a managed file whose recorded hash no longer matches its
contents is treated as user-adopted: both are preserved and reported. An entry
named in `[skills].exclude`, or one no longer present in the registry, is
removed only when that same marker/hash proof says it is still unmodified.
Seeded paths are also added to the worktree's repository-local git exclude.

This is per-worktree provisioning, not synchronization of `~/.claude`,
`~/.codex`, `~/.pi`, or any other harness home. See the in-app `skills` page
for the package format.

## Machine-readable output (`--json`)

Most list-shaped read surfaces accept `--json` and emit exactly **one
compact JSON document** on stdout with no ANSI sequences: `wt list` / `list`,
`repo list`, `repo recent`, `repo provenance`, `env list`, `host list`,
`ci runs`, `share list`, `forward list`, `merge list`, `session list`,
`pair list`, `disk` (and `wt disk --lanes`, which emits the lane inventory as
one object), `map`,
`dispatch list` (the agent-dispatch roster; `--active` keeps only rows that
occupy a slot; rows carry the daemon-written retry `note` — failed headless
workers without trusted typed exit evidence are parked for human review), `agent list` (`{agents, stages, cloud_sessions}` — the effective harness /
model / env keys / permission count of every entry and pipeline stage, plus the
recorded cloud sessions that still run or need a person, `null` when the ledger
cannot be read), and
`wt new --json` (`{branch, path, root, base}`). Treat the shapes as a stable
API. (Two pre-existing surfaces keep their historical shapes: `notify list
--json` is NDJSON, `doctor --json` is one object. `wt prune --json` is NDJSON so
that an interrupted run keeps its results.) A few list surfaces are
text-only today — `zone list`, `mcp list`, and `theme list` have no `--json`.

`merge list --json` rows add a `claim` object (`null` when unclaimed) and a
`landed` object for landed rows, with `source_oid`, `target_base_oid` and
`result_oid` (`null` when not landed). Older landings carry only recorded
values; existing fields keep their shapes.

## Exit codes

| Code | Meaning                                                             |
| ---- | ------------------------------------------------------------------- |
| 0    | success                                                             |
| 1    | error                                                               |
| 2    | transient/retryable (e.g. a `host provision` step worth re-running) |
| 3    | target not found (repo, worktree, branch, env)                      |

Caveat: code `2` is **overloaded**. thegn returns it for retryable runtime
failures (above), but `clap` also uses `2` for argument/usage parse errors
(unknown flag, mutually-exclusive args, bad value) — those are **permanent**,
not retryable. A script that retries on `2` should first confirm the command
parsed (e.g. it is not a usage error printed to stderr) before treating the
exit as transient.

`automations pause` and `lead pause` give `3` their own meaning: the pause flag
is set, but the halt is incomplete or unconfirmed (see the automations help
page).

## Remote control (`open`)

`thegn open <repo>` resolves its argument (a path anywhere inside the repo,
or a unique repo basename) and:

- **live instance running** — enqueues a `focus_workspace` intent in the
  SQLite `intents` mailbox; the compositor's model refresh claims it within
  ~1s (no control-plane call — the DB is the mailbox, same as notifications);
- **no instance** — sets the active-workspace pointer and launches the
  compositor on that workspace;
- `--no-launch` — records the pointer/intent only (for scripts).
- `--preset <name>` — applies a configured `[[presets]]` shape to the focused
  worktree on arrival.

## Direct Iroh control pairing

On the server, start the foreground control service with its separate direct
Iroh listener enabled:

```sh
thegn serve --iroh-direct --no-pair-url
```

The listener prints its stable peer ID and concrete IP socket addresses. The
peers need a working direct IP path (for example, the same LAN with the
relevant UDP traffic allowed). This mode does not use Tailscale, a relay,
endpoint lookup, or the sandbox `ExecReq` transport. Existing HTTP pairing is
unchanged.

Relay mode uses `[serve.iroh]` and remains dev-channel only. With `relay =
"custom"` it uses the configured `relay_urls`; with `relay = "n0"` startup
prints the relay URL and warns that n0's relays see connection metadata, not
content. `relay = "off"` refuses with the `serve.iroh.relay` config key.
Startup prints the peer ID, any direct addresses and the relay URL. Relay mode
cannot be combined with `--iroh-direct`.
Use `--relay-url` to include relay URLs in an invitation. Redeem may use only
the specified relays, plus any direct IP addresses supplied in the invitation,
and saves the relay URLs in the profile. Invitation files are versioned JSON
(v2); older files without `v` still redeem.

```sh
thegn serve --iroh-relay --no-pair-url
```

On the server, use the printed peer ID and addresses to create a protected
invitation file with the printed direct address or relay URL. This command
mints the existing scoped one-time code and writes it directly to an owner-only file:

```sh
thegn pair direct new --endpoint-id <peer-id> --relay-url https://relay.example.com \
  --out invite.json
```

For a direct IP invitation, use:

```sh
thegn pair direct new --endpoint-id <peer-id> --address 192.0.2.7:12345 \
  --scope read --out invite.json
```

`--out` creates a missing parent directory owner-only (0700) and never
overwrites an existing file. When `THEGN_ADMIN_WRAPPER` is set, as in the server
image, the startup banner prints the command through that wrapper with
`read,write,git,exec` scopes, a 10-minute code and
`--out /data/tmp/desktop.invite`. Remove a used or expired invitation file
before running it again.

To pair the phone app, use `thegn pair phone`. It issues a device-scoped code
limited to the given worktrees, takes the peer ID, addresses and relay URLs from
the running `thegn serve`, and prints the invitation as a QR code. `--out <file>`
writes an owner-only file instead. `--endpoint-id`, `--address` and `--relay-url`
override the running server. The code redeems only over Iroh, so no HTTP link is
printed:

```sh
thegn pair phone --worktree /path/to/worktree
```

To show an ordinary direct invitation as a terminal QR code, add `--qr`.

**This is not a restricted phone pairing.** The redeemed token is an ordinary
control token, even when a phone scans the code: it has no worktree fence,
endpoint binding or idle expiry, and no forced approval. A lost phone keeps the
token's scopes until you run `thegn pair revoke <pairing-id>`, so grant only the
scopes you need. `thegn pair list` shows the `<pairing-id>` to revoke; the
redeemed token has its own id, and the direct QR output prints none. Use
`thegn pair phone` for a restricted phone invitation.

The command prints one-line warnings and then the QR code; `--out` becomes
optional. The QR holds the one-time code, so do not screenshot or share it. If
the code is wider than the terminal (long labels, addresses or relay URLs grow
it), the command says so and stores nothing:

```sh
thegn pair direct new --endpoint-id <peer-id> --address 192.0.2.7:12345 --qr
```

On the receiving peer, redeem the invitation from a file (or pipe it to stdin)
and verify the saved profile with an authenticated read request:

```sh
thegn pair direct redeem home --invitation-file invite.json
thegn pair direct me home
```

The `me` command prints `path: direct <ip:port>` or `path: relay <url>` for the
path selected when its reply arrived; `--json` adds a `path` object with `kind`
and `addr` fields. If Iroh has no selected path when the reply completes,
`--json` reports `"path": null`.

The bearer is stored through Thegn's OS keyring, with its protected secret-file
fallback; it is not printed or accepted in argv. The client rejects a malformed,
wrong-kind, or mismatched control token in the pairing reply, validates the
reply scopes against the protocol scope vocabulary, and neutralizes terminal
controls and bidi formatting in peer-supplied text before printing it.
Credential-shaped tokens echoed in peer metadata are redacted from both human
and `--json` output, while legitimate metadata keeps its parsed JSON value.
Profile metadata is kept in a private state directory. The client pins the
invited peer ID and uses only the explicit IP addresses and relay URLs. Requests
use the existing scoped token and revocation state. Revoke it on the server with
`thegn pair revoke <pairing-id>`. This experimental surface requires the dev
release channel.

## Docs + live-state endpoint for agents (`mcp serve`)

`thegn mcp serve` runs thegn itself as an MCP server over stdio — a
Context7-style endpoint a coding agent connects to in order to learn how thegn
works, inspect the live config, and (once explicitly granted) drive the pane
daemon: open a session, send it input, wait on it, kill it. Register it once:

```sh
claude mcp add thegn -- thegn mcp serve
# or, generic MCP config:  { "command": "thegn", "args": ["mcp", "serve"] }
```

It speaks newline-delimited JSON-RPC (`initialize`, `tools/list`, `tools/call`,
`resources/list`, `resources/read`) and exposes the docs tools unconditionally:

| Tool             | What it returns                                                                  |
| ---------------- | -------------------------------------------------------------------------------- |
| `search_docs`    | full-text search of the in-app help corpus → matching page ids                   |
| `read_doc`       | a help page's markdown by id (incl. generated `keybindings`, `config-reference`) |
| `list_docs`      | every help page (id + title) — the browse index                                  |
| `get_config`     | your current effective config as JSON (secrets redacted); optional dotted `key`  |
| `explain_config` | how a config key resolves — effective value + which layer set it                 |

Resources mirror these: `thegn://help/<id>` per page, `thegn://config/current`,
`thegn://config/schema`, `thegn://doc/cli`, `thegn://doc/readme`. Docs
resources/tools never serve secrets — token/key/credential fields are masked
before `get_config` / `thegn://config/current` go out.

Beyond the docs tools, `--scopes` (comma-separated `read,write,git,exec,admin`,
default `read`) gates a set of **state tools** that talk to a running pane
daemon — default-deny: a tool neither appears in `tools/list` nor is callable
until its scope is granted.

| Tool                        | Scope         | What it does                                                              |
| --------------------------- | ------------- | ------------------------------------------------------------------------- |
| `sessions_list`             | `read`        | list the daemon's live sessions                                           |
| `worktrees_list`            | `read`        | list registered worktrees (daemon, else DB cache)                         |
| `worktrees_sandbox_profile` | `read`        | a worktree's pinned sandbox profile (null = inherit configured policy)    |
| `leases_list`               | `read`        | relay lease state per session                                             |
| `me`                        | `read`        | the caller's pairing id, label, granted scopes                            |
| `fleet_list`                | `read`        | provider fleet inventory, agents joined by worktree, and estimated costs  |
| `env_status`                | `read`        | a worktree's remote sandbox health: state, lifetime, cost, one probe      |
| `sessions_wait`             | `read`        | block until a session reaches a state (exited/idle/blocked/done/regex)    |
| `sessions_snapshot`         | `read`        | a live session's current emulator screen (`session`)                      |
| `semantic_map`              | `read`        | ranked, budgeted repo map of a worktree's indexed entities                |
| `semantic_blast_radius`     | `read`        | a worktree's blast-radius: changed entities, callers, untested, risk      |
| `git_status`                | `read`        | list changed files in a worktree                                          |
| `merge_list`                | `read`        | list the merge queue for a worktree's repository                          |
| `pr_status`                 | `read`        | read cached pull-request status, one row per worktree                     |
| `calendar_events`           | `read`        | merged calendar events in an inclusive ISO-date window                    |
| `calendar_clocks`           | `read`        | resolved home and world clocks                                            |
| `issues_list`               | `read`        | list tracker issues (team/state/label/status/limit/project/query)         |
| `issues_get`                | `read`        | one tracker issue with detail and comments                                |
| `dispatches_list`           | `read`        | the agent-dispatch roster, newest first (limit/before paging)             |
| `merge_add`                 | `git`         | enqueue a worktree's branch on the merge queue                            |
| `notify_push`               | `write`       | push a tray notification (title, optional body/urgency/source)            |
| `sessions_open`             | `write`       | open a session — raw `argv`, or a configured agent by name                |
| `sessions_kill`             | `write`       | kill a session's process (idempotent)                                     |
| `sessions_resize`           | `write`       | resize a live session's PTY (`session`, `rows`, `cols`)                   |
| `sessions_split`            | `write`       | split a session: sibling pane (`session`, `dir`, `argv`, `cwd`, `env`)    |
| `worktrees_open`            | `write`       | focus a workspace in the running instance (`repo`, optional `branch`)     |
| `dispatches_put`            | `write`       | append a roster row (`issue_id`, `worktree_path`, `agent_name`, ...)      |
| `dispatches_set_status`     | `write`       | set a roster row's status (`id`, `status`, optional `lead` proof)         |
| `agent_dispatch`            | `write`       | launch a configured agent in a worktree and track its dispatch row        |
| `agents_run`                | `write`       | the same launch; for the Lead, the daemon starts the lane for an issue    |
| `issues_update`             | `write`       | patch an issue (`id`, optional `status`, `assignee`, `priority`, `title`) |
| `issues_comment`            | `write`       | comment on an issue (`id`, `body` up to 64 KiB)                           |
| `sessions_input`            | `write` **+** | send raw terminal input/control characters to a live session              |

The effective `mcp serve` scopes are the clamp-only intersection of every
present level: global `[mcp.serve].scopes`, the active profile's
`mcp_serve.scopes`, the startup worktree's trusted
`[workspace.<slug>.mcp_serve].scopes`, and the `--scopes` flag. A narrower level
cannot widen a configured ceiling. Omit any level to skip it. When every
configuration level and the flag are absent, the built-in default is `read`;
when every configuration level is absent, `--scopes write` supplies the set
directly. A configured ceiling without `write` blocks `--scopes write`, even
when both flags are present.

The two `semantic_*` read tools (default `--scopes read`) answer from the
state DB + git listing directly — **no running daemon required** — and take a
`worktree` argument (plus `budget`/`file` for `semantic_map`). `semantic_map`
builds a capped index inline on first use; `semantic_blast_radius` returns a
clear "graph unavailable" result rather than erroring when no graph exists.

`sessions_input` needs an additional, explicit `--allow-session-input` flag
on top of `write` scope — typing into an arbitrary live session (whatever is
running there executes exactly as if typed at its keyboard) is a materially
larger blast radius than the daemon's other write verbs, so it stays off even
under `--scopes write` until an operator opts in per-invocation:

```sh
thegn mcp serve --scopes write --allow-session-input
```

Every mutating tool call is audited (`tracing`, target `thegn::mcp`) with its
capability id and a redacted view of its arguments — terminal input bytes and
launch environment values are replaced by a size descriptor, and free text (an
issue comment body, a dispatch task) by a length-and-digest marker, never logged
verbatim.

Every tool in `tools/list` carries MCP `annotations`: the docs tools and the
`read`-scope state tools (including `sessions_snapshot`) are `readOnlyHint: true`; `sessions_kill`,
`sessions_input`, `agent_dispatch`, `dispatches_set_status`, `issues_update` and `tools_run` are `destructiveHint: true`; `folders_assign`,
`editor_open`, `merge_add`, `notify_push`, `sessions_open`, `sessions_fork`,
`sessions_resize`, `sessions_split`, `worktrees_open`, `dispatches_put` and `issues_comment` are write tools marked `destructiveHint: false`. A new write tool is marked destructive until it is
reviewed. The hints help clients ask before acting; the scopes above are what
thegn enforces.

## Third-party MCP aggregation (`mcp proxy`)

`thegn mcp serve` is thegn's _own_ tool endpoint; `thegn mcp proxy` is the
**hub** for _third-party_ upstreams. It aggregates every **exposed**
`[mcp_servers.<name>]` behind one stdio endpoint an agent registers as its
single MCP server — tools namespaced `<upstream>__<tool>`, calls routed to the
owning upstream, health-checked with a per-upstream circuit breaker.

```sh
thegn mcp wire                 # write `thegn` + `thegn-serve` + lifecycle hooks/extensions into configured or installed agents
thegn mcp wire --agent codex   # a specific vendor (claude|codex|pi|hermes|cursor|windsurf|vscode|zed|gemini|amp)
thegn mcp wire --agent pi      # pi MCP support requires pi 1.8.0 or later
thegn mcp wire --remove        # take thegn's entries back out (only the ones thegn marked)
thegn mcp status               # per-upstream: exposed/hidden/rejected/colliding tools, scope, breaker
thegn mcp reload               # daemon: re-read config + reconcile upstreams
thegn mcp emit --proxy         # print the single secret-free entry (what `wire` writes)
```

- **Default-deny filtering.** An upstream contributes nothing until
  `[mcp_servers.<name>.proxy] tools = [...]` (globs; `["*"]` is the explicit
  everything opt-in) — the tool-poisoning blast-radius control. `thegn mcp list`
  shows each upstream's exposed-vs-hidden tools.
- **Credential custody.** Upstream `env` values may be `keyring:`/`env:`/`file:`
  secret refs, resolved **only at spawn** in the hub. The wired/emitted proxy
  entry carries **no env** — agents get the tools, never the keys. Manage keyring
  entries with `thegn mcp secret set|list|rm <name>` (`list` names entries, never
  values).
- **Partitioning.** `[mcp_servers.<name>.proxy] scope = "global"|"workspace"|
"worktree"` runs one instance per scope key, templating `{workspace}` /
  `{worktree}` / `{repo_root}` / `{worktree_root}` / `{branch}` into the server's
  env/args. `{worktree_root}` is the connecting worktree's absolute path; the
  scope key is the repo's git common dir or the worktree's absolute path, so
  same-named repos never share an instance.
- **Presets.** `thegn mcp preset list | show <name> [--write]` ships vetted
  `[mcp_servers]` blocks (memory servers among them, at least one fully local and
  offline) — references, not bundled dependencies.

## Completions

**If you installed a package** (Nix, or the release completions asset):
completions for both `thegn` and `tg` are already installed for bash, zsh and
fish. Nothing to do. They are generated by the same build that produced the
binary, so they cannot drift from it.

**Otherwise** (`cargo install`, a bare binary), write the file yourself, once,
per shell — and repeat each command with `tg` in place of `thegn` if you use the
alias (a script registered for `thegn` never fires for `tg`):

| Shell      | Command                                                                     |
| ---------- | --------------------------------------------------------------------------- |
| bash       | `thegn completions bash > ~/.local/share/bash-completion/completions/thegn` |
| zsh        | `thegn completions zsh > ~/.zfunc/_thegn` (any directory on `fpath`)        |
| fish       | `thegn completions fish > ~/.config/fish/completions/thegn.fish`            |
| elvish     | `thegn completions elvish` — no standard location; source it yourself       |
| powershell | `thegn completions powershell` — likewise; add it to your `$PROFILE`        |

Create the directory first if it does not exist. For zsh, the directory must be
on `fpath` before `compinit` runs (`fpath=(~/.zfunc $fpath)`) — that line is
cheap; the `eval` below is not.

**Do not put `eval "$(thegn completions zsh)"` in your shell rc.** That is the
usual advice for `gh` and `rustup`, and it is wrong here: thegn spawns a shell
per pane and a warm reattach restores many at once, so an rc-file `eval` puts a
`thegn` process launch into every pane restore. The installed file costs
nothing — your shell loads it lazily, on the first `<TAB>` for the command.

**Staleness.** The installed script is a registration shim: it contains no
command names, it asks the binary at completion time, so new verbs and flags
appear the moment you upgrade. A package regenerates it with the binary anyway.
For a hand-installed file, `thegn doctor` reports `fresh` / `stale` / `absent`
per shell and prints the command that fixes it. For a missing zsh file it
suggests `~/.zfunc`, the directory above, and names the `fpath` line that makes
zsh load it.

**What completes:** verbs and flags always; and, with the shim installed, live
values — worktrees (`wt rm`, `--worktree`, `land`, `merge add`), repos
(`open`, `wt new --repo`), daemon sessions (`attach`, `session …`), registered
hosts, config keys (`config get|set`, `--set`), capability ids (`api call`),
and names from your config (`--profile`, `[env.<name>]`, `[[agents]]`,
`[mcp_servers.<name>]`). Values come from the state DB read-only, under a
budget (`THEGN_COMPLETE_BUDGET_MS`, default 300), and any failure completes
nothing rather than printing an error. Branch, PR and issue completion are
deliberately **not** offered: a `<TAB>` does not run git and does not call the
forge.

`thegn completions <shell> --static` emits a self-contained script instead —
structure only, no live values. It is the fallback if the dynamic mechanism is
ever unavailable.
