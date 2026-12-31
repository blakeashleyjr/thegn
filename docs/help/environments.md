---
id: environments
title: Environments
parent: sandboxing
order: 5
actions:
  [warm-pool-increment, warm-pool-decrement, toolchain-install, retry-pullbacks]
contexts: [panel:environments]
---

# Environments

Part of [[sandboxing]]. Named environments, worktree toolchains, lifecycle hooks and remote worktrees.

Sprites use a static `thegn-musl` resident bridge. Release archives and
Homebrew ship it next to `thegn`, and the host finds it automatically; set
`THEGN_BRIDGE_BINARY` to override. The shipped bridge is x86_64. For an ARM
machine, put a static arm64 build next to `thegn` as `thegn-musl-arm64`;
without one, thegn logs a warning, pushes nothing and runs git per operation.
The bridge is uploaded on demand into a
digest-addressed path and checked before it runs, so a fresh sprite needs no
manual preinstall. See [[sprites]] for setup, token handling, sync, recovery,
reaping and resource limits. Vercel does not install a resident binary:
`vercel-exec`
runs its bridge through Vercel's exec API, so a fresh sandbox also needs no
manual preinstall.

Sprites and [[vercel-sandbox]] environments are supported on the stable
channel, including `thegn fleet list`, `cost` and `inspect` for them and the
**New environment…** wizard. SSH and mosh remotes are stable too (see
Remote worktrees below), as are Kubernetes placement, `[host.*]` and
`[placement]` (see [[release-channels]]); other managed sandbox providers are
offered by the wizard and `thegn fleet` on the dev channel only. Claude Cloud
worker environments are configured as `placement = "agent-only"`, remain
experimental pending live release proof, and do not appear in the environment
fleet. On stable, `thegn fleet` shows Sprites and
Vercel environments only (an ssh env is not a provider env and is not listed),
and the wizard offers only `local`,
`ssh`, `sprites` and `vercel`. Where this page
says "on the dev channel" about provider behaviour, the same behaviour applies
to Sprites and Vercel environments on the stable channel.
For a concise setup, readiness, cost, and failure guide, see
[[remote-offload]]. For configuring SSH build hosts and reading their doctor
status, see [[builders]].

For a Vercel sandbox health probe, name its provider environment explicitly:
`thegn fleet inspect <sandbox> --env <name> --probe`. Plain `fleet inspect`
requires a Sprites environment; `--probe` enables the provider-neutral path.

## Environments

Named `[env.<name>]` execution environments (local, container, or a cloud
provider) appear in the panel's **system → environments** section — `↵`
(re)binds the cursor env to the active worktree, `t` tests its provider
token (the outcome pops as a toast and is logged), `n` opens the add
wizard (on the stable channel it offers `local`, `ssh`, `sprites` and `vercel`;
the other kinds appear on the dev channel), and `x`
removes it after a confirm. Removal deletes the global `[env.<name>]` table
and forgets its stored token only when the removed table's `api_key_env`
names a credential thegn created for this env and no surviving config field
still references the same account (including keyring/file aliases). Tokens
read from variables, user files or literals, foreign credentials, and shared
accounts are left in place; an env defined only by a profile overlay has no
global table, so removal fails and preserves its credential. If the keyring or
secrets file refuses or times out, a toast says the token may remain and shows
a quoted retry command such as `thegn secret rm -- 'team dev'`; backend
details are in System ▸ Logs. `thegn env rm <name>` follows the same rules and
exits non-zero with that retry command when the token may remain. The
selected env expands into labelled rows: placement and provider, health and
last check, what it is used for (this worktree and its jobs), target, data
mode, sandbox overlay, failover, and the token state in words (`present` or
`missing`, with the variable it resolves from). Sprites and Vercel envs also
show how model credentials are handled. The footer names each action
(`use for this worktree`, `test token`, `remove env`, `new env…`). On a
[[vercel-sandbox]] env, `p` runs `thegn env pull` for the worktree (it may resume
the sandbox) and the row shows `results not pulled` until a pull succeeds. An
environment can keep a **warm spare pool** so new worktrees start
instantly; raise or lower the active project's pool target with the
warm-pool actions (`Ctrl-Alt-=` / `Ctrl-Alt--`, also palette-runnable). The
target update runs in the background: `warm pool: updating target…` appears
while it is queued, followed by the result, and raising the target stops at
eight spares for the workspace's environment.
To fill the pool by hand, run `thegn env pool-fill` (see
[[cli|the CLI reference]]). A short-lived process (a CLI command or the
daemon) never refills the pool after a claim: it prints a hint to run
`thegn env pool-fill` from the worktree. The hint keeps the command path-free
so it is safe to paste into the user's shell. Only the TUI refills in the
background. `thegn doctor`
shows a `warm pool: N ready, M provisioning` line per provider env (Vercel
shows `not used for vercel`).

`thegn env test <env>` reports machine0 MCP tools that the server no longer lists.

Headless agent launches stop when their selected remote env cannot start by
default. To opt `agent run` into a sandboxed local retry for one remote env,
set `agent_failover = "local"` in that env's `[env.<name>]` table. Thegn picks
a configured local placement (or the default local sandbox), reports the
remote failure and chosen local env on stderr, in `agent run --json`, and in
the notification inbox. It also adds the reason to a tracked dispatch record
when `--track` is used. The fallback still uses the resolved local sandbox
profile; it never runs directly in a host shell. This setting currently applies
to `agent run`; pipeline stages and Lead dispatches keep their existing failure
behavior.

If the spare ledger cannot be read, reconciliation warns and makes no pool
changes rather than treating the pool as empty.
When a worktree opens and its spare ledger cannot be read, a warning appears on
the status line and in a toast, and the worktree is provisioned fresh instead
of claiming a spare.
Warm-pool claims are published only after the requested branch checks out and
local parity succeeds. If either step fails, the spare is quarantined and the
worktree is provisioned fresh; the failed spare remains visible in `thegn doctor`.
If a Sprites exec WebSocket returns HTTP 404 during checkout or parity replay,
thegn checks the Sprites inventory and records whether the spare is gone or its
exec route was rejected while the Sprite still exists. `thegn doctor` shows that diagnosis;
quarantined spares are retained for operator review by default. The opt-in
Sprites lifetime reaper can still destroy a recorded, unbound cold or warm
Sprite after its configured lifetime, on a pass throttled to 300 seconds. That
provider reaper does not remove the warm-pool row, which remains visible in
`thegn doctor` for review.
On the dev channel, and for Sprites and Vercel environments on stable, before a spare is handed to a worktree, the worktree's
network allow/block policy is verified on that spare and re-applied if it
drifted. An unverifiable spare is quarantined (listed in `thegn doctor`) and
the worktree is provisioned fresh. Empty policies skip this check. A provider
without an egress policy API (every provider except Sprites and Vercel) also skips it, and
thegn warns that the env's network allow/block lists are NOT enforced: once
when a worktree opens or claims a spare, in `thegn env provision` and
`thegn env restore` output, and in `thegn doctor` (`network rules [env.<name>]`).
If the current warm-pool target cannot be read, reconciliation makes no pool
changes rather than falling back to the configured size. The warm-pool keys
report `warm pool: cannot read the current target: ...` and save nothing.
Reconciliation halts, such as lease, ledger, target, or spare-read failures,
appear as a status-line toast; the same halt is shown once until it clears or
its message changes. When deleting a worktree cannot recycle a claimed spare,
its ledger row remains until the provider confirms destruction, so a failed
destroy leaves it listed for a later retry.
A stale or released spare is recycled from its base checkpoint only when the
provider's checkpoint list confirms that checkpoint exists; if the list cannot
be read, the spare is destroyed instead. Checkpoint restore and warm-pool
recycling apply only to providers with checkpoint operations (Sprites and
machine0); Vercel supports network policy but does not support checkpoints.
On the dev channel, and for Sprites and Vercel environments on stable, after a
checkpoint restore, `thegn env restore` and warm-pool recycle verify an
environment's non-empty network allow/block policy when the provider supports
egress control. If needed, the policy is re-applied and read back. If
verification fails, `thegn env restore` fails and reports that the sandbox is
running without verified egress; warm-pool recycle destroys the spare. A
successful `env restore` reports the verified counts. Before it restores a
Sprites checkpoint, thegn reads the checkpoint: a missing one (404) refuses with
"no checkpoint", a non-empty `health` refuses as unhealthy, and any other failed
read refuses too, so nothing is rolled back to a checkpoint that is gone or
broken.
A Sprites checkpoint or restore may run for up to 10 minutes, and fails sooner if its progress stream is silent for 2 minutes.
If a restore does not report a result, `thegn env restore` still checks the network policy, then fails and says the sandbox's state is unknown.

With `auto_checkpoint = true`, closing a worktree checkpoints its sprite only
when files changed since the last automatic checkpoint. Temporary files, `/run`
and `/var/log` do not count as changes. If thegn cannot check, or the
configured provider `workdir` is under one of the ignored paths, it creates the
checkpoint. With `data = "sync"`, opening the worktree uploads its files, which
counts as a change, so the next close creates a checkpoint even without edits.
`thegn env snapshots` marks these checkpoints `(automatic)`. thegn does not
delete old checkpoints.

On the dev channel, and for Sprites and Vercel environments on stable,
opening a worktree against an existing provider sandbox with egress control
also verifies its non-empty network policy and reapplies it if it drifted. If
the policy cannot be verified, opening is refused and the sandbox is left in
place; a newly created sandbox that fails verification is still destroyed.

If a worktree's environment selection cannot be read from the state database,
thegn never falls back to the default environment. `thegn env` verbs report an
error; worktree deletion refuses before removing anything; closing a tab does
path-only cleanup and warns that an SSH sandbox container may remain. On the
dev channel, provider SSH connect, warm-pool operations, hibernation,
provisioning and host placement are refused or skipped with the reason. The
close auto-checkpoint is also skipped with a warning on the dev channel, and
for Sprites and Vercel environments on stable. In
the panel's system → environments section, an unreadable selection marks
no environment bound, adds a red `binding unreadable: <reason>` row and a
`binding?` badge, and `↵` refuses to rebind until the state database is
readable.

When the state database exists but the worktree's recorded location cannot be
read or is unrecognised, writes and code runs refuse instead of using the host
checkout. This covers panel git actions, Tests and Jobs, `thegn land`, mutating
`thegn pr` actions, `thegn ci rerun`, `thegn ci trigger` and `thegn ci cancel`,
worktree delete, Sandbox container stop or restart, clipboard image paste and
toolchain install. With no state database, worktrees remain local as before.

If an environment selection cannot be read and a non-local `[env.*]` is
configured (dev channel), the tab shows `env?` and the loading splash shows
`env: unknown`. `thegn doctor` reports an unknown environment; a failed pane
connection is not blamed on a guessed provider. Provisioning skips trust-gated
devcontainer steps and launch skips devshell injection, with a warning. On the
dev channel, and for Sprites and Vercel environments on stable, an unreadable
account selection refuses a provider pane; failed
SSH sandbox teardown identifies the container that may still be running, and
hibernation refuses a restore when its record cannot be read while hibernation
is enabled. Teardown and close auto-checkpoint warnings appear on the status
line and in a toast while the TUI runs; the CLI prints them to stderr.

An unreadable recorded worktree location makes the control API's commit, review handoff,
autopilot push or worker sandbox, `thegn issue create` and `thegn issue comment`, PR creation,
worktree-resolving `thegn env` commands, `thegn repo trust` and submodule init refuse. Background
fetch and merged-worktree cleanup skip it. On the dev channel, hibernation refuses and its
bridge-key drop warns and skips; provider provisioning and attach, provider and host worktree
pipelines, and host placement refuse too. A plain local worktree is unaffected unless a provider
or host placement is configured. For Sprites on any channel, a missing, unreadable,
unusable or expired selected Claude login, or a failed credential upload, marks
“Sync agent logins” Failed with the affected credential and a safe reason.
Configured Claude credentials are copied to sprite-local homes and selected for
the matching agent launch; the default login is copied to the sprite user's home.
Optional settings and unrelated config omissions remain best-effort, and
provisioning continues. Cached sprite refresh failures are surfaced on launch.
Failed account-home uploads name each account. The resident
bridge uses the pinned environment or workspace default; if that selection is unreadable, it skips
connecting and logs a warning.
On the dev channel, if the worktree location cannot be read, pane launches and
provider connections are refused when a remote placement is configured
(`[placement]`, `[sandbox.remote]`, or a non-local or host-pinned `[env.*]`);
without one, panes use the local path.
On any channel, if a worktree launch that resolves its execution environment
cannot read the worktree environment or sandbox profile selection, it stops
in the halt modal with the read error instead of using the default environment.
This applies to local worktrees too: the sandbox pin cannot be inferred safely,
so that launch is refused as well. Explicit command splits launch directly and
do not resolve the worktree environment. Run `thegn doctor`, or clear the pin
once the database opens. For host
placement, if another provisioning run for the same container is active, this
open skips provisioning; when `THEGN_LOG` is set, the warning is written to
`thegn.log`. The next open checks again.

On any channel, closing a tab whose location cannot be read tears down by path
only and warns on the status line that a remote sandbox may remain. Idle
hibernation also keeps the sandbox, logs a warning and retries later when it
cannot tell whether a shell is attached.

Pool state shows on the sidebar's project chip, not in this section.
`thegn doctor` lists claimed warm-pool spares without a bound worktree and
quarantined spares under `Warm pool (provider spares needing review)`; it will
not destroy them on its own. `thegn doctor --json` includes the same report in
`warm_pool`.
`[sandbox] default_env` picks the environment new worktrees use.
A repo's `env =` setting is only a hint; if that environment would weaken
user policy, it is ignored with a warning.

Environment selections resolve in this order: worktree, workspace, repo
`.thegn.toml`, then the configured default. When `sandbox.main_env` names a
local environment, `thegn env set <remote> --workspace` records that environment
for the main checkout if it has no worktree selection, while linked worktrees
inherit the workspace's remote environment. The command reports how many
registered existing worktrees will inherit the workspace selection and asks
for confirmation; use `--yes` to confirm in scripts. Worktrees with their own
selection are not counted or changed.

### Worktree toolchains

When a worktree declares a mise or asdf toolchain, thegn adds its safe shims to
the pane `PATH`. The optional mise environment layer is lower precedence than
an environment bundle or devshell and is applied only after the current repo
config set is approved. Use the command-palette action `toolchain-install` to
run the bounded, explicit install operation; opening a pane never downloads
tools. A `(mise ~)` token means approval is pending, while `(mise !)` means
the provider or shims are unavailable. Remote worktrees remain responsible
for installing their tools on the remote target.

Cached flake devShell injection (`[sandbox] inject_devshell`) is off by
default. Turn it on in your own config (globally, per project or per
environment), or approve a repository's `.thegn.toml` request with
`thegn repo trust . --approve <id>`; an unapproved request is listed as pending
and changes nothing.

`thegn sandbox warm-devshell [--json]` fills the cache explicitly. It runs
`nix print-dev-env --json` in the current repository's main checkout, which
evaluates the repo's flake as you, so running it is your consent. It writes the
cache (0600 file in a private 0700 directory) that the injection reads, and
refuses a directory with no `flake.nix`. Nothing runs it automatically.

### Nix daemon access in local NixOS panes

When `[sandbox] nix_daemon` is omitted, a standalone local interactive terminal
pane on NixOS uses the host Nix daemon only after resolving a native local
`bwrap` or `systemd` backend, when a compatible socket exists, the effective
network mode is NAT, no network allow/block/audit or VPN policy is configured,
and the profile is not sealed. OCI backends are excluded, whether their engine
is local or remotely addressed. Set `nix_daemon = false` to opt out, or `true`
to request the existing explicit behavior. This setting is separate from
`inject_devshell`: it does not evaluate the repository's `.envrc` or devShell
on the host.

Automatic access is not enabled for agent or unattended runs, SSH worktrees,
provider placements, sealed profiles, or panes with `network = "none"` or other
explicit network/VPN policy. A mounted daemon socket lets sandbox processes ask
the host to build arbitrary derivations and access paths in the host Nix store;
use it only for work you trust with that authority.

## Lifecycle hooks and pane setup

`[hooks]` commands are host-side worktree/session lifecycle jobs. They run
outside the sandbox with a curated environment, capture stdout/stderr in the
worktree state log, and use the event-specific repository/worktree directory;
see [[configuration]] for the six events, ordering, trust gate, timeout, and
failure policy. The legacy `[sandbox].prepare` list is the compatibility
alias for `post_create`, not a second fire-and-forget path.

`[sandbox].init_script` remains separate: it is a POSIX shell snippet executed
inside the sandbox before each agent or shell pane starts. Use it for
per-pane/container setup; use lifecycle hooks for host-side worktree setup,
teardown, or session edges.

## Sprites

A Sprites env (`provider = "sprites"`, `placement = "provider"`) is stable since
alpha.132 and opt-in; it requires Sprites credentials. The alpha.144 release
proofs pass live on Linux and macOS. On a fresh account, first-time setup takes
about one to two minutes, with a usable shell after about 20 seconds. Because
Sprites is paid, thegn is strict about what it creates and deletes.

- **First `env up` timing.** A first create on a fresh account takes about
  one to two minutes before everything is done, and your shell is usable after
  about 20 seconds. `thegn env up` prints each phase with its elapsed time
  (for example `Install coding agents — done (51.2 s)`) and a total at the end;
  the loading card shows the same phases with a hint under the slow ones.
  The repository seed and the Nix and direnv installs run at the same time, so
  two phases can be running at once; the dev shell build and your setup start
  when both are done, and a failed seed or Nix check still stops the create.
  Typical phases: boot 0.4 s, workspace and repository seed 3 s, setup 12 s,
  coding-agent install 45 to 60 s (the agent CLIs download in parallel), agent
  logins 10 s, snapshot 4 s. Later opens are fast: a sprite that is asleep wakes
  in under a second, and `thegn env snapshot` keeps a checkpoint you can
  `thegn env restore` instead of installing again. Use `env up --shell-ready`
  to return as soon as a shell opens and let the installs finish in the
  background.
- **Ledger before create.** thegn writes a `creating` record to its local
  ledger before it asks Sprites to create a sprite, and `ready` after. It
  deletes only sprites recorded by this controller, including sprites you
  explicitly adopt. Sprites made outside thegn are not deleted unless adopted.
- **Reuse needs proof.** When a sprite with the wanted name already exists,
  thegn reuses it with a matching local ledger record or recovers ownership
  from a valid creation marker. Without either proof it refuses and offers
  `thegn env adopt X --env <env>`. Stable and dev instances have separate
  ledgers, but either can recover the other's sprite when the marker names the
  same sprite and account and the current controller owns its lease or the
  foreign lease has lapsed. A live foreign lease or missing marker requires
  explicit adoption.
- **Automatic recovery across instances.** thegn stamps a creation marker
  (`/workspace/.thegn/sprite-owner`: sprite name, account fingerprint,
  controller id, 30 minute lease) on a sprite it creates or reattaches. When a
  listed sprite has no record here, reattach, `env snapshot` and `env restore`
  read that marker and record the sprite for you if its name and account match
  and its lease is ours or has lapsed, so stable can pick up a sprite
  dev made (and the reverse) without `env adopt`. A live lease held by another
  instance, or a missing marker (sprites made before this release), still
  refuses with the `env adopt` line. The sprite becomes yours only once this
  instance's own marker is on it. If that write fails, thegn does not use or
  delete the sprite, and the next `thegn env up` tries again. The check reads
  the sprite and, on reattach, writes the marker, which wakes a cold sprite.
- **Destroy checks the marker too.** The instance that lost a sprite this way
  still has its old ledger record, so right before every delete request
  (`env down`, `wt rm`, `env reap --apply`, the lifetime reaper) thegn reads the
  marker, which wakes a cold sprite. If the marker names another instance,
  thegn refuses, sends no delete and marks its own record `disowned`, even if
  that lease has lapsed or this instance uses another credential name. Delete
  the sprite from the other instance, or take it back with `thegn env up` after
  that instance's lease lapses. After an explicit `env adopt`, a delete waits
  for the previous owner's lease to lapse, or for `env up` here. Reattach and
  lease renewal make the same check and never overwrite the live marker of an
  instance that took the sprite over. A missing marker does not block a delete.
- **`env disown` is final.** thegn never takes back a sprite you disowned
  yourself, whatever its marker says.
- **When the marker cannot be read,** thegn keeps the sprite and its record and
  tells you. Retry, or use `thegn env down --force` to delete it anyway.
  `--force` never deletes a sprite whose marker names another instance. Only the
  rollback of a sprite that thegn has just created skips this, so a create that
  never came up is not left behind. The lifetime reaper retries such a sprite
  after 6 hours, so it is not woken on every pass.
- **Checkpoint and restore need a record too.** `thegn env snapshot` and
  `thegn env restore` run the same ledger proof first. Without a record they
  refuse with the `thegn env adopt` line. A sprite made before the ledger
  existed needs `env adopt` once before it can be checkpointed or restored.
- **Restore keeps the current owner.** A checkpoint can hold an earlier owner's
  marker, or none, so `env restore` checks the marker first and writes this
  instance's marker back afterwards. It refuses if another instance owns the
  sprite or the marker cannot be read. If only the last write fails, it says so;
  run `thegn env up` to finish.
- **Create pins URL auth.** Create sends `"url_settings": {"auth": "sprite"}`,
  the documented default, so the sprite's URL never depends on that default.
  If create answers with a different name than the one asked for, thegn errors
  and keeps no record, because a kept record would prove ownership of a
  sprite it did not name. A sprite that answer made shows under
  `thegn env reap --provider sprites --unrecorded`; a 409 names that verb and
  `env adopt`.
- **Unrecorded sprites.** `thegn env reap --provider sprites [--apply] [--yes] [--json]`
  (or `--unrecorded`, below) lists orphans, sprites past `max_lifetime_secs`
  (age from the later of the provider and ledger creation timestamps) and
  sprites "not recorded by this host". It is a dry run by default. `--apply`
  destroys only recorded sprites past their lifetime, and
  removes ledger records whose sprite is gone. It spares records younger than
  60 seconds, skips unrecorded sprites, and refuses on a partial listing. There is
  no background reaper unless you opt in with `lifetime_reap` (below).
  `thegn env deprovision --all` keeps its prompt, destroys only recorded sprites, and
  says how many it skipped.
- **Agent-only workers.** `thegn env reap --workers [--apply] [--yes] [--json]`
  previews which finished workers the worker reaper would archive: those bound
  to no registered worktree, holding no uncollected result, and idle past
  `[workers] idle_archive_after_secs` (default one day; `0` turns idle
  archiving off). `--apply` archives them after a typed `yes` (or `--yes`).
  `--unrecorded` lists provider workers this host has no record of and never
  touches them. `thegn doctor` reports each agent-only env's ledger intents,
  orphans, slots in use, routing and `allow_metered` state, plus the provider's
  credential, reachability and version checks.
- **Fleet states.** A recorded sandbox the provider does not list is `missing`
  only when this host still holds its local provisioned marker. Otherwise it is
  `down` (never provisioned, or `env down` already ran; the worktree keeps its
  env pin). A sprite in the account listing with no worktree and no ledger
  record on this host is `unrecorded`, not an orphan. Neither `down` nor
  `unrecorded` turns the masthead badge amber, because neither is a fault:
  one is a sandbox you stopped, the other belongs to someone or something else.
  Budget admission still counts every listed row.
- **Listing unrecorded sprites.** `thegn env reap --provider sprites --unrecorded [--json]`
  is read-only: it refuses `--apply`, takes no lease and destroys nothing. It
  lists unrecorded sprites oldest first with status, age and 30-day CPU and
  reserved-memory GB-hours (one usage request per sprite, at most 50 per
  account), and prints one `thegn env adopt <name> --env <env>` line for each
  sprite whose name is safe to paste. The Sprites list API reports no size, so
  none is shown. Run `env adopt` to take a sprite under management.
- **Git audit file.** Seed, pull and push-lane events are appended as JSON lines
  to `$XDG_STATE_HOME/thegn/provider/git-audit.jsonl`, rotated at 1 MiB with one
  previous file kept. A failed write only warns.
- **No background creates.** `eager = "workspace"` or `"all"` never creates a
  sprite for an unfocused worktree. The focused worktree still provisions when
  you focus it.
- **Keep-awake.** Headless work on a sprite (`thegn agent run`, a headless
  `session open`, stage launches, or `thegn sprite-exec --hold <dur>`) runs
  inside a small `sh` heartbeat that holds the sprite awake. It registers a task
  `thegn-hold-<16 hex>` with a 5 minute expiry, refreshes it every 60 seconds,
  deletes it when the command exits, and stops at a ceiling: `max_lifetime_secs`
  when set, else 4 hours (`--hold` is capped at 24 hours). Ctrl-C stops the
  command too. Interactive panes get no hold. Whether an open, idle exec (a
  pane or the resident bridge) keeps a sprite awake, and so bills, is
  unverified. After a crash the worst case is the ceiling plus 5 minutes. If
  `curl` or the socket is missing in the VM, one line is printed and the command
  runs unheld.
- **Background work does not survive its exec session.** A process a plain
  `sprite-exec` (or `agent run`) starts with `nohup … &` or `setsid` is not
  guaranteed to outlive that session: Sprites can stop it when the session
  ends, and nothing keeps the sprite awake for it. Use
  `thegn sprite-exec <sprite> --detach [--max <dur>] -- <cmd>` instead. It
  starts the command as its own server-side exec session, prints the session
  id and returns at once. The command runs inside the keep-awake heartbeat
  above, so the sprite stays awake while it runs, independent of any client,
  for at most `--max` (default 4 hours, capped at 24 hours); the same value is
  asked of the server as `max_run_after_disconnect`. Follow it with
  `sprite-exec <sprite> --attach <session>` (streams the output from the start,
  reattaches across dropped streams and exits with the command's code) and
  `sprite-exec <sprite> --status <session>` (prints `running`, `finished exit
N`, or `not found`; exit 75 when the session is gone). A detached command has
  no stdin. If `curl` or the socket is missing in the VM the command still
  runs, unheld, and the sprite may sleep. Sprites only.
- **Size.** Sprites have a fixed 8 vCPU; `size`, `min_vcpu`, `gpu` and `nvme`
  are ignored and validate warns. `min_ram_gb > 0` sets the sprite's memory
  limit to `min_ram_gb * 1024` MB (no autoscale) once, at create. The policy is
  a per-sprite document the API stores, so reuse, resume and a warm-spare claim
  do not re-apply it. Read it back with
  `thegn fleet inspect <sprite> --env <S> --policy`.
- **Exec protocol errors.** A command stream that ends without a valid exit
  status is a failure, never a success, on any remote. On Sprites, a stream that
  breaks what the client relies on (a malformed exit, two exits with different
  codes, output after the exit, an unknown stream) is reported as
  `sprites exec: protocol error: <what>` and the command fails. The server
  repeats the exit in two forms and sends control messages the protocol document
  does not list; a repeated exit with the same code and a control message of an
  unknown type are accepted.
- **Instance cap.** `max_instances` applies through the ledger; `0` (the
  default for sprites) means no cap. Creation and adoption both reserve against
  the cap, and adopted sprites count toward it. The cap covers sprites recorded
  by this controller/account; it is not a provider-wide spend limit.
- **Cost.** `thegn fleet cost` also prices Sprites from the account usage
  API (today, month to date, and an `est.` burn from recent usage at the
  published rates, including sprites this host did not record); an incomplete
  usage window or failed usage read adds "partial usage window (lower bound)" to that line. It shows a Sprites block with CPU hours and
  reserved GB-hours per recorded sprite, read from the Sprites usage API only
  when you run that verb. It is priced only when `[placement.price]` has a
  `sprites` entry; otherwise it is labelled "usage from the Sprites API;
  unpriced". The usage window starts at the ledger `created_at` floored to its
  UTC hour. A sprite whose usage rows carry no `last_recorded_at` shows "no
  usage reported yet" (JSON `reported: false`) rather than 0.00, and a failed
  usage request marks that row only. Below the per-sprite rows `fleet cost`
  adds one **account** row per distinct Sprites account: month-to-date CPU and
  GB-hours for all sprites in the account (`GET /v1/usage` from the start of the
  UTC month), deduplicated by account fingerprint (a second env on the same
  account says "same account as <env>") and marked `(partial)` when the API says
  the figures are incomplete. A sprite younger than an hour (by its ledger
  `created_at`) is marked `recent` (JSON `recent: true`) in the partial column,
  because the usage API may not have reported it yet. If that young sprite's
  usage reads zero, the row shows `-` with `partial: true` (JSON `partial: true`,
  `usd: null`) instead of a confident 0.00, and a note says the usage is not
  recorded yet; run `thegn fleet cost` again later. A failed account read shows
  "account usage unavailable" and never hides the per-sprite rows.
  On Sprites, reading costs calls the provider's usage endpoints, and a sprite
  has been seen to read `running` once right after such a read; thegn makes no
  command or wake call for a cost read.
- **Results.** A sprite pulls its commits back on exit. `thegn agent run --wait --pull`
  also runs `env pull` after the agent exits and reports it in text and `--json`.

### Interactive output quirk (THE-2450)

Interactive exec can print `/dev/pts/<n>` and the next output on one line: the
Sprites server sends the tty line without its line ending, and thegn forwards
bytes as received. Live step 6c reports this as a WARN, not a failure. To make an
upstream report, run `python3 -B test/sprites_exec_repro.py <sprite> --run`.

### Live script

`THEGN_CHANNEL=dev test/sprites-live.sh --env <name> --i-accept-spend [--keep-going]`
drives a real sprite and spends money. By default it stops at the first failed
step. With `--keep-going` a failed step prints `FAIL <id>`, the run continues and
the exit status is non-zero if anything failed. It proves pull with a real commit
made inside the sprite (not a stub), and prints the `fleet cost` JSON. A pass shows
those steps worked on that run; it does not verify the paths it does not touch.
It also checks the fleet `down` and `unrecorded` states and the read-only
`thegn env reap --provider sprites --unrecorded` listing, so it needs a build
with those changes. This is the read-only command to inspect unrecorded
Sprites; `--provider` is required. A paged
listing test (`SpritesProvider::with_list_page_size`, `max_results=n` on every
list page, `#[ignore]`d and read-only) compares paged and unpaged results.

Additional live-script checks (a pass covers only the paths it exercises):

- `4b` checks that `sprite-exec` returns the command's exit status (3) and its
  stderr to the caller, accepting the remote command's error text on either
  output stream.
- `10b` reads the sprite's state up to four times, ten seconds apart, after the
  cost read. It fails only if the sprite reads running every time it can be
  read, and warns on a single running reading or an unreadable listing.
- `10w` wakes a cold sprite with `sprite-exec -- true` and prints how long the
  wake took (it must finish within 150 s).
- `--with-agent <name>` is opt-in. It adds the agent steps (7g-7i), which run
  `agent run --wait --pull --json` and so spend model usage. Without it those
  steps are skipped and the plan prints no spend.
  A failed agent step prints the agent's status, exit code, error and last
  output lines, never secrets.
- The teardown removes a sandbox through its worktree when `env deprovision`
  refuses it.
- The state checks are specific to the row they exercise, not to the whole
  fleet.

`test/remote-daily.sh` checks the `agent run` JSON and adds three steps for
sprites and vercel: `11m` commits inside the worktree through the exec bridge,
`11k` lands it without `--release-sandbox` (the sandbox is kept), and `11j`
confirms the record is still `ready` and still listed. Step 8 requires the land
to report releasing the sandbox; `11k` requires the land to report pulling the
sandbox's branch and the commit to be in main. Both lands pass a gate command
that always succeeds, because the scratch repository has no build. All of these
stay plan-only without the spend flags.

### Warm claim, agent preflight and progress

- **Warm claim.** A fresh worktree whose stored location is local but whose
  resolved env is provider-placed may claim a warm spare. The other gates are
  unchanged: the worktree is not live, the env is poolable, nothing is bound
  yet, provisioning is pending and the sandbox floor holds. The pool stays
  opt-in (`[lifecycle.pool] size`). The TUI create path claims the same way.
  `thegn env up` also claims with the pool off when a `ready` spare baked
  against the repo's current `flake.lock` already exists, so a repeat first
  open skips the cold create; a spare baked against an older lock is ignored.
- **Agent CLI preflight.** After provisioning and before the open,
  `thegn agent run` runs `command -v <prog>` in the sandbox (60 s deadline),
  where `<prog>` is the selected backend's CLI. A missing CLI prints one
  warning that names the fix; it never blocks a launch. The check runs again
  before a quota retry on another backend, and only warns there too. Network
  errors are only debug-logged.
- **Progress lines and exit hints.** While `--wait` observes a sandbox run on
  a terminal, stderr gets one progress line every 60 s. Exit 75 and exit 127
  print a hint line, and `--json` carries an `exit_hint` key when there is one.
- **Wake notice.** On a terminal, when opening the exec on a Sprite (or the
  resume, upload and open on Vercel) takes more than 3 s, one line says the
  sandbox is waking. Capture mode stays silent because callers own its
  stdout and stderr.
- **Doctor.** Each remote-live row also shows `placement`, `placement_warning`,
  `sandbox_agents`, `max_instances` and `max_lifetime_secs`. When providers
  are channel-clamped and no rows remain, doctor adds a `warning` row. Doctor
  makes no network calls.

### Retry, inspect, drain and provision

These behaviors are available on the stable channel for Sprites and Vercel
environments. Live proofs cover the release paths; individual provider edge
cases remain called out below where they have not been exercised.

- **Retry failed pull-backs.** The palette action "Retry failed pull-backs"
  (`retry-pullbacks`, no default chord) runs the same code as
  `thegn env sync-retry`, off the loop, and posts one toast with the counts. It
  never destroys a sandbox.
- **Inspect.** `thegn fleet inspect <sprite> --env <S> [--policy] [--probe] [--json]`
  reads one sprite from the org-level API: name, status, `created_at` and URL
  auth, with a warning when URL auth is public. It never runs or resumes the
  sprite. `--policy` also reads the memory policy and your configured
  `min_ram_gb`; that read is separate because it may wake a cold sprite. Its
  errors never print the request URL.
- **Live health.** `--probe` runs one short read-only command inside the
  sprite (this wakes a cold sprite) and adds its health: CPU load and cores,
  memory used against the limit (the cgroup limit when one is set) with memory
  pressure, disk use of `/`, uptime and boot id, and the time left before
  `max_lifetime_secs`. The health is `ok`, `warn` (memory or disk at 90% or
  more, or the kernel killed a process for memory this boot) or `unknown` (the
  probe could not run; the reason is printed). Warnings name the cause, for
  example `sprite out of memory: kernel killed rustc 3.7 GB`, and a lifetime
  under an hour. With `--json` the same report is the `health` object.
- **Background health sampler.** While thegn runs, it probes each running
  provider sandbox that belongs to a worktree about once every 5 minutes
  (including after a failed or timed-out probe). A sandbox the provider reports
  cold, warm or stopped is never probed, since that would wake and bill it. A
  changed boot id raises one notification naming the cause (`sprite restarted:
likely out of memory (3.7 GB of 4.0 GB used before the restart)`, `it slept
while idle`, or `it reached its maximum lifetime`), a new kernel OOM kill
  raises one naming the process and its size, a disk (`/`) that reaches 90%
  raises one (again only after it has dropped below 85%), and a sandbox with
  under an hour of lifetime left raises one. Each is also kept in a bounded per-sandbox event
  journal (500 events, 30 days). When a `thegn sprite-exec` stream ends without
  an exit status and a fresh probe shows a new boot id, the specific warning is
  printed instead of `exec stream ended without an exit status`.
- **SSH hosts are sampled too.** The same probe runs over ssh, on the same
  5-minute cadence, on the host of each `placement = "ssh"` env; envs that share
  one host are probed once. Restarts, OOM kills and a filling disk raise the
  same notifications, naming the env (`ssh host builder-a disk is 91% full (9.2
GB free)`). A host that cannot be reached is skipped until the next pass, and
  the login must work without a prompt. The probe opens its own ssh connection
  and never forwards your ssh agent, even when the env does.
- **Where health shows.** A remote worktree row in the sidebar carries a
  health dot (green `ok`, amber `warn`, faint `unknown`) and, when there is
  one, the warning text. The fleet popup adds `mem`, `up` and `life` columns
  (memory percent, uptime, lifetime left) and lists each warning below the
  table; they appear once any listed sandbox has been sampled. A sandbox that
  has not been sampled has no health reading, and a failed probe shows `unknown`
  with its reason, never a made-up reading.
  `--probe` also works for a Vercel, VPS, Fly or machine0 env: pass the
  sandbox id from `fleet list` as the name and the provider's own listing is
  used instead of the Sprites API.
- **Status for this worktree.** `thegn env status [--watch] [--interval SECS]
[--json]` reports the current worktree's remote sandbox on any exec-capable
  provider: provider state, size and region, time left before
  `max_lifetime_secs` (for a sprite, counted from the later of its creation
  and its ledger record, so an adopted sprite counts from adoption, as
  `env reap` does), estimated cost (hourly burn and accrued), and the same
  health probe. It also says when local changes were not copied into the
  sandbox. A sandbox the provider reports cold, stopped or suspended is
  not probed (a probe would wake and bill it); its health shows `unknown` with
  that reason. `--watch` refreshes every 5 s (`--interval`, at least 1) and
  prints a line when a restart, an out-of-memory kill or a disk reaching 90% is
  detected between two probes. Within a running host process, SSH and mosh status reuses the
  host/tool observation for up to five minutes across watch, control API and
  fleet reports. The same report is served read-only as `GET /v1/env/status`
  and the MCP tool `env_status` (read scope; both take an optional `worktree`).
- **Provision field.** `thegn agent run --json` and a headless `session open`
  carry `provision`: `none` (not a provider env, or already provisioned),
  `claimed_spare` or `provisioned`.
- **Drain warning.** `thegn merge drain` prints one line, and adds it to the
  `--json` `warnings`, for each queued worktree whose effective env is a
  provider env: commits made inside the sandbox are not in the drain until
  pulled (`thegn env pull`, or `thegn land`, which pulls first). It still
  drains them.

### Adopt, the daily loop and release

These features are available on the stable channel for Sprites and Vercel
environments; Fly and machine0 parts need the dev channel
(`THEGN_CHANNEL=dev`). Live proofs cover the release paths, while individual
provider edge cases remain called out below where they have not been exercised.

- **Adopt.** `thegn env adopt <sprite> --env <S> [--yes] [--json]` records a
  sprite you made elsewhere so thegn may manage it. It reads the sprite (a 404
  refuses) and prints its name, status, API `created_at`, this host's
  controller id and the account fingerprint, then says thegn will be able to
  destroy it on `env down`, `env reap`, `land`, worktree delete and the opt-in
  reaper, and that it counts toward `max_instances`. On a tty you type the
  sprite name back; with no tty you need `--yes`. It writes a `ready` record
  with `created_at` set to now, so lifetime counts from adoption (`fleet
inspect --probe` counts lifetime left the same way). It refuses a record
  owned by another controller, account or provider before asking you to type
  the name, refuses when
  `max_instances` is reached, and says "already recorded" if the sprite is
  already yours. It never touches the sprite itself. Stable and dev instances
  keep separate ledgers. A matching marker with an eligible lease can recover
  the other instance's sprite automatically; if marker recovery is unavailable
  or refused, explicitly adopt from the instance that needs it.
- **Daily loop.** `thegn agent run --wait --pull` runs the agent, pulls the
  commits back and, on a Fly or machine0 env that bills while started,
  stops the machine and prints `stopped <name> (it bills while started)`.
  `--keep-running` (needs `--wait`) skips the stop. Sprites and Vercel
  self-suspend and are untouched. A stop is skipped while another live session
  is bound to the worktree. A `--timeout` that expires leaves the session
  running; on Fly or machine0 the machine is then stopped once that session
  exits. Pulls of one worktree are serialised across
  processes by a lock; a second caller waits up to 120 seconds, then reports
  `up to date` or "another pull of <worktree> is running".
- **Land.** A worktree has a sandbox when its stored location is a provider
  location, or its environment is a provider environment and the sandbox exists
  (the local provisioned marker, or a complete provider listing shows it). So a
  worktree created from the command line (`thegn wt new --env`, then
  `thegn env up`) is handled the same as one opened in a pane. `thegn land` on
  such a worktree first pulls the sandbox's branch, then lands the local
  branch, then prints `released sandbox <name>` (with `--release-sandbox`) or
  `sandbox <name> kept`. When the provider's listing cannot say whether the
  sandbox exists, land is refused and names the sandbox: retry when the provider
  answers, or move the worktree to a local environment with `thegn env set`.
  `--release-sandbox` on a worktree with no provider sandbox prints
  `! --release-sandbox ignored: this worktree has no provider sandbox (its env is not provider-placed, or a complete provider listing lacks it); nothing was released`
  and still exits 0. A diverged or dirty pull refuses and
  names the kept ref; a missing sandbox lands the local branch. The sandbox is
  kept, because it holds gitignored state that exists nowhere else:
  `sandbox <name> kept (thegn land --release-sandbox, or env reap, removes it)`.
  `--release-sandbox` destroys the proven sandbox after a successful land and
  prints `released sandbox <name>`; a failure there is a warning, not an error.
  `merge drain` is unchanged.
- **Crash recovery.** After a crash during cleanup, a merge-queue row whose
  worktree has no registry record is kept and retried when the repository's
  environment is remote; it is retired only when the environment is local.
- **`lifetime_reap`.** `[env.<n>.provider] lifetime_reap = true` (sprites only,
  default false, needs `max_lifetime_secs > 0`) lets a running client destroy
  recorded sprites past their lifetime, checked every 300 seconds. It lists the
  org once per account and deletes nothing on a partial or unknown listing. A
  sprite whose API status is `running` is skipped and reported once. It never
  creates, resumes or execs. With no env opting in it does no I/O at idle.
- **`login_homes`.** `[env.<n>.provider] login_homes = { claude = "<dir>", codex = "<dir>" }`
  (your own config only, like `model_credentials`) makes the sprite login copy
  and resync read that directory instead of your live host login, so a
  dedicated account can be used. Auth files are written with mode 0600 where the
  file API supports a mode. The codex list is `.codex/auth.json` and
  `.codex/config.toml`, plus the two older json paths.

Unverified: how long the Sprites usage API lags behind a new sprite (the one-hour `recent` window is a guess); whether Sprites reports `health` on a fresh checkpoint; which file-write parameter the Sprites server honours (file write and delete send both the documented and the previous form); whether the policy GET wakes a cold sprite; Fly's 404 timing after an app DELETE; whether a Claude refresh token shared between host and sprite is
invalidated when one side refreshes; whether a Sprites checkpoint can be cloned
to a new sprite (checkpoints restore in place only, so there is no warm
golden image); the Fly IPv4 cost; and which login files pi needs.

The live scripts `test/sprites-live.sh` and `test/vercel-live.sh` spend real
money. They need `THEGN_CHANNEL=dev` and `--i-accept-spend`, and touch only
sandboxes recorded in the run's own temporary ledger.

With `--min-ram-gb N`, step 5d proves the memory limit: a process inside the
sprite allocates past it. The step passes when the process is stopped at the
limit. It prints a WARN, not a failure, when the provider accepts the limit but
does not enforce it inside the guest.

Step 5d also reports the guest's available memory next to the policy and
classifies the allocation as enforced, not enforced, stopped above the limit, or
inconclusive.

The live scripts print `TIME <step> <seconds> s` after each step and
`STARTUP <label>: <seconds> s` lines at the end: cold create, first interactive
output and wake for Sprites; create, first command, stop and resume for Vercel.
With `--with-agent` the Sprites check starts and stops its own pane daemon for
the agent step.

### Removing and releasing provider sandboxes

- **Sprites `model_credentials`.** `[env.<n>.provider] model_credentials` is
  valid for `provider = "sprites"` with `none` or `upload`; `proxy` and
  `inject` are refused. `upload` forwards model credentials and agent login
  files into the sandbox. `none` withholds the fixed list of model credential
  variables from provisioning, the pane environment and repo exec, and skips the
  agent login upload and resync; provisioning prints one line naming what was
  withheld and how to grant it. Leaving `model_credentials` unset asks once per
  project and provider on the first interactive launch: forward and remember,
  not now (this launch only), or never. The answer is stored per project, so
  later launches do not ask. A headless launch with no stored answer withholds
  and prints the hint instead of blocking, except `thegn agent run` with a
  known agent (claude, codex, pi, aider), which refuses instead of starting
  logged out. A stored "forward" answer lifts that refusal, and so does a model
  API key the agent can use in the `env` of an active `[bundle.<name>]`; an
  explicit `none` is never refused. A quota retry onto another backend is
  checked again for its harness. `thegn doctor` and config validation
  report an unset Sprites value as waiting for that answer. Names you add to
  `env_passthrough` yourself are not affected. Not yet verified live.
- **Sprites destroy needs proof.** After the provider accepts the DELETE,
  thegn polls the sprite every 2 seconds for up to 30 seconds until it gets a
  definite 404. Only then does it revoke custody and forget the record.
  Otherwise the record is kept and destroy fails, so a second `wt rm` or
  `env reap` can finish the job. A 404 on the DELETE itself counts as done.
- **Reopening wakes Fly.** Reopening a worktree whose Fly machine was stopped
  while idle starts the machine and waits until ssh answers, with or without
  `auto_provision`. A stock image reinstalls sshd on each boot, so allow about a
  minute. Background provisioning and git polling never start it.
- **Fly destroy needs proof.** After the DELETE answers 2xx, thegn polls
  `GET /v1/apps/{app}` every 2 seconds for up to 30 seconds. Only a 404
  retires the record. Otherwise destroy errors, naming the app being
  destroyed, and keeps the record so a later destroy can finish.
  A retry that reaches Fly destroy retires the record if the app is already
  gone (a 404 before the DELETE); any other lookup error keeps it.
- **Closing keeps the environment.** Closing a worktree tab or pane never
  destroys its sandbox. The close resolves the worktree's location, repo root
  and env first and then forgets the worktree, so the background close and
  auto-checkpoint act on that snapshot. Only `wt rm`, `env down`, `env reap`
  and `land --release-sandbox` destroy.
- **Exec deadline.** A single provider exec has an overall 31 minute deadline,
  above the 30 minute provisioning step ceiling, so shorter caller timeouts fire
  first. On expiry the Sprites session is closed.

- **Pull-back survives restarts.** Every successful `data = "sync"` upload
  writes a journal entry, so closing a worktree or `thegn wt rm` in any process
  (a restarted UI, or the CLI) pulls the sandbox's changes back first, using the
  in-memory record when there is one and the journal otherwise. The pull marks
  the entry `pulling`; success removes it. A failed pull marks it
  `failed {reason}` and **keeps the sandbox**. A `pulling` entry younger than 15
  minutes means another process is pulling, and the command refuses and keeps the
  sandbox. A journal whose target (provider kind, sandbox id, workdir) no longer
  matches the current env, or an entry that cannot be read, also refuses, keeps
  the entry and names the file (remove it by hand once you have checked it).
- **`thegn doctor`** lists a pending pull-back as its own row per sandbox.
- **`sprite-exec` routes to the owning account.** It reads the sprite's ledger
  record and uses the Sprites env whose provider account matches. With no record
  and exactly one Sprites env it uses that env; otherwise it refuses and names
  the candidates. `vercel-exec` capture mode picks its env the same way as the
  terminal path and refuses when several Vercel envs are configured and none
  resolves.
- **Vercel failures show stderr.** On a nonzero exit the last 8 KiB of stderr is
  appended to the error with control characters removed. Raw stdout used for
  file transfer is unchanged.
- **Failed one-shot exec shows stderr.** When a Sprites one-shot exec exits
  non-zero, the last 8 KiB of stderr, control characters removed, follows the
  stdout. A zero exit prints exactly what it did before.

A destroy counts as done only when a complete provider inventory no longer
lists the sandbox. A partial listing proves nothing.

- `thegn wt rm` refuses when the sandbox cannot be confirmed gone: the provider
  token is unset, the destroy is not confirmed, or a provider location is
  stored under a non-provider env. The message names the sandbox and the two
  ways out: set the token and retry, or `thegn env set --worktree <wt> <local env>`,
  which clears the location and warns which sandbox is still running.
  `thegn env reap --provider <p>` keeps listing that sandbox.
- `thegn land --release-sandbox` clears the stored location only after the
  destroy is confirmed. Otherwise it prints `! sandbox <name> kept: <why>`
  after "landed" and keeps the location; the exit code is unchanged. A pool
  spare prints `returned sandbox <name> to the warm pool`.
- Closing a provider worktree keeps its sandbox and says so in one notice that
  names the sandbox and how to remove it.
- Keep-awake tells the truth: if the first hold call fails, the script runs
  unheld with a line on stderr, and on exit it does not release a hold it
  never got.
- `thegn doctor` has a "Remote live readiness" block per sprites and vercel
  env (offline; names only, never values): whether the token resolves and the
  controller id is readable, ledger counts, ledger sandboxes no worktree or
  spare is bound to (or "unknown" when the worktree table can't be read,
  rather than calling every sandbox unbound), and which env var names, git token and agent logins go
  into the sandbox. Sprites credential forwarding itself is unchanged.

### Build and test jobs on a Sprite or SSH builder

A project can bind one Sprite or an SSH builder as the runner for pinned `cargo build` and
`cargo test` jobs. Set `[jobs] runner = "<env name>"` and run
`thegn job run cargo-test` (both channels; see [[cli]]). Sprites runs each
attempt in a scrubbed environment with a private home. SSH runs under the
builder's SSH login environment and home, which are part of the SSH trust
boundary. Secrets stay out of the uploaded snapshot. A deadline or Ctrl-C asks
SSH to stop the remote process group; the queue slot stays held if termination
cannot be confirmed. An unreachable SSH job is left running and reported as
indeterminate; `thegn job attach <attempt-id>` resumes it. One project may
use one Sprite. An SSH runner stages the pinned commit on the builder and
checks `[env.<name>.builder]` RAM, disk and load floors after queue admission.
It refuses to launch when an enabled measurement is low or unavailable, and
`thegn doctor` marks a builder below its `min_free_disk_mib` floor `disk LOW`. For
Vercel, see [[vercel-sandbox]].

## Interactive remote panes

This section applies to every remote provider that opens panes through its own
exec API. Where only Sprites behaves a given way, it says so.

### Terminal identity

A remote pane is thegn's own terminal, so the remote shell gets what a local
pane gets, never the host terminal's own type.

- **Native panes** get `TERM=xterm-256color` and `COLORTERM=truecolor`.
- **`sprite-exec`** sends the host `TERM` when the remote is sure to have its
  terminfo (`xterm-256color`, `screen-256color`, `tmux`, `vt100`…), and
  `xterm-256color` for anything exotic such as `xterm-ghostty`. It adds
  `COLORTERM` when the host's is `truecolor` or `24bit`.
- **Locale.** The first non-empty of the host's `LC_ALL`, `LC_CTYPE` and `LANG`
  is read. When it names a UTF-8 codeset, the remote gets `LANG=C.UTF-8`.
  Otherwise no locale is sent. Any `LC_ALL` or `LC_CTYPE` from the host is
  dropped, so a stale value cannot override it.

### Close versus quit

Closing a remote pane (its close key, or `thegn session close`) ends its remote
shell: on Sprites thegn asks the server to kill the exec session with SIGHUP and
waits up to 5 s. Quitting thegn, or a dropped connection, only detaches: the
shell keeps running and the next open reattaches to it.

### Connection liveness

Interactive remote transports share one rule, and a new one should adopt it.

- **Armed only by input.** Typing starts a 5 s timer. Any message from the
  server, data or control, cancels it. Nothing runs while you are idle.
- **Two strikes.** At the first expiry thegn sends a WebSocket ping and waits
  5 s more. If still nothing arrives, thegn treats the connection as dropped,
  and the pane reattaches.
- **Self-calibrating.** It acts only on a connection that has already answered
  a ping, and only for interactive panes. A server that never answers pings is
  left alone, so a quiet but healthy session is never cut.
- **Idle keepalive.** Every exec socket, interactive or not, also sends a
  WebSocket ping every 15 s so a proxy never reaps a quiet stream (a build
  printing nothing for minutes). A connection that has answered a ping and then
  sends nothing for 45 s is treated as dropped and reattached.
- **`TCP_NODELAY`** is set on the exec and proxy sockets, so a keystroke is not
  held back to be batched.

### Local echo

Local echo prediction draws a burst only after the server has echoed an earlier
key of the same line, on any row, and never past the right edge. It is shown
only when the echoed cell holds the typed character, so nothing is predicted at
a password prompt.

Output retires only the keys the server actually echoed: output confirming k
predicted keys drops exactly those k and keeps the rest. Output that does not
move the cursor keeps the overlay, which is dropped at the next event once the
oldest unconfirmed key is over 2 s old (checked on events, not by a timer). A
mismatch, or pending non-ASCII text, clears everything. The first key of a line
is never predicted.

### Size, input batching and pastes

- **A tty exec states its size after connect.** The Sprites driver queues one
  resize on the fresh control channel right after an open or a reattach, so the
  remote never has to assume it from the open request (the URL still carries
  cols and rows, harmlessly). Before this, the first `stty size` in a remote
  pane was `0 0` until the first resize.
- **A pump that forwards decoded input coalesces queued input.** The
  `sprite-exec` bridge joins the keys already queued behind one event into a
  single stdin write, up to 32 KiB per message; one larger event, such as a
  bracketed paste, is sent whole. A lone keystroke and a lone Escape are sent
  at once: an Escape always travels alone so it cannot merge with the next key.
  A resize ends a batch and is sent after the bytes. `TCP_NODELAY` stays on.
  A 1 MiB paste took about 17 s before batching; the figure after it is not yet
  measured.
- **A paste sent just after Enter can arrive bracketed**, as it does over
  `ssh`: the remote shell enables bracketed paste once its prompt redraws, so a
  paste landing after that point is wrapped in the paste markers.

Measured on a live Sprites sandbox (alpha.113): 19 of 23 parity cases matched a
local pane; keystroke echo was about 123 ms slower than local; an output flood
was about 15 times slower, with the cause not yet established (no fix is
claimed); a new worktree's shell was ready about 21 s after the request, with
the agent install continuing in the background.

### Background setup (prompt first)

On every remote provider, a worktree's shell opens as soon as its workspace is
ready. Coding-agent install, agent logins, shell history and the snapshot finish
in the background, with progress on the status line (`background setup: <step>…`).
On Vercel the agent install and snapshot also run after the prompt now.

- The snapshot is taken after the agent install and user-listed
  `[sandbox.home] dotfiles`, and before agent logins, integrations and
  shell-history sync. A base checkpoint, machine0 image or warm-pool spare
  therefore excludes agent login files and atuin credentials, but includes
  configured dotfiles. A fresh create copies logins after the snapshot. After
  `thegn env restore` or warm-spare recycling, bring-up only re-syncs
  auth-critical files; agent settings, integrations and atuin are not re-applied.
- An agent launched meanwhile waits for its CLI and login before it starts.
- `thegn env up` in a terminal returns as soon as a shell can open and finishes
  the background steps in a detached `thegn env up --wait` (log:
  `$XDG_STATE_HOME/thegn/provider/deferred/<sandbox>.up.log`); a failure shows in
  `thegn env show`. Scripts (no terminal) and `--wait` wait for everything;
  `--shell-ready` returns without starting the background run.
- Each phase of a cold create (sandbox create, boot wait, workspace, clone, …)
  prints its duration on stderr (`provision: <step> — done (N.N s)`), and the
  create, boot and home-probe phases are also logged with `elapsed_ms` under the
  `thegn::startup` tracing target.
- A background phase that was interrupted or failed resumes on the next open and
  shows in `thegn env show`. A failure also raises a notice.
- A first provision that fails destroys the sandbox it created, and the next open
  creates a new one. If that destroy could not be confirmed, a later open may
  refuse with `initial provider object is unverified`; run
  `thegn env down --worktree <wt>` to clear the attempt, then retry.
- `thegn env down` cancels it when destruction starts, and deleting the worktree
  cancels it. If `env down` fails during provider preflight, the deferred setup
  journal remains unchanged so the setup can still resume.

### Agent login sync

Login sync copies an agent's config into the sandbox in two phases.

- **Phase 1** always runs and carries only the small set the agent needs to be
  logged in. For hermes that includes its auth files.
- **Phase 2** is an allowlist of top-level entries per agent: claude, codex, pi
  (`settings.json` and the `agent/` tree's settings, extensions, skills, agents,
  prompts and themes) and hermes (`config.yaml`, `SOUL.md`, skills, hooks,
  prompts, memories, scripts, plugins without their cache; no `.db` files and no
  `cache` directories). Telemetry, transcripts and runtime state never ship.
- **Dependency trees** such as `node_modules` are skipped for every agent.
- **An agent thegn does not know**, whose tree has more than 2,000 allowlisted
  files, ships its top-level files only, with one warning.

### Agent install log

The agent install step never fails the environment. It runs one `npm install -g`
for every missing npm agent (retrying per package if that fails) while hermes's
curl installer runs in parallel. Output and per-agent seconds go to
`~/.cache/thegn-agent-install.log` in the sandbox; read it when an agent
launched in the pane exits 127.

### Parity script

`test/remote-parity.sh` checks that a remote pane behaves like a local one:
identity and locale, size, colours, UTF-8, Ctrl-C, job control, paste, a
full-screen program, arrow keys, mouse, the alternate screen, an output flood,
the title, cwd, exit status, echo latency and a leak check after close. It takes
the env as an argument:

```
THEGN_CHANNEL=stable test/remote-parity.sh --env <name> --i-accept-spend [--keep-going] [--samples N] [--idle-probe] [--startup-only [--fill-spare]] [--tui-probe]
```

Without flags it only prints its plan and creates nothing. `--self-test` runs
the same cases with a local pane on both sides, using no provider and no
network. `just remote-parity` runs it. Each case prints PASS, WARN or FAIL;
THE-2450 is reported as a WARN.

The local self-test allows up to five minutes for the daemon to answer its
first session-list request. Both attached sessions share a 30-second initial
repaint budget; an attach process that exits before repainting is retried, and
its last error is shown if the budget expires. After command completion markers,
the driver gives output a short quiet period to collect delayed frames. For the
Ctrl-\\ signal check, it waits for both shell prompts to repaint before sending
those markers, so the compared output includes the foreground command's return
to each prompt.

Use `THEGN_CHANNEL=stable` for an SSH or mosh environment. Provider parity
still follows the channel's provider support, so the dev channel remains the
default for experimental providers.

- `--startup-only` measures only the cold and warm time to a first prompt.
- `--fill-spare` (needs `--startup-only`) also measures a warm-spare claim and
  spends one more sandbox; without it that row is skipped.
- `--tui-probe` turns on the full-screen-program probe
  (`test/remote_parity_tui.py`) for the run. The probe gives the TUI a
  throwaway home, config and state, copies only your `[env.<name>]` table into
  the config (read-only, so the pane is remote), and types the ready marker
  only after the pane shows the probe's known shell prompt. It fails when the
  pane reports this machine's hostname (a silent local fallback) and refuses
  to drive a TUI if any config or state path escapes the throwaway directory.
  A probe `SKIP` exits successfully by default; `--require-prompt` makes every
  `SKIP` exit nonzero, including when the ready command does not run after a
  prompt appears. The JSON status remains `SKIP` in either mode.

Latency and throughput are measured and printed, not held to fixed budgets.

## Sandbox safety on delete, down, deprovision, rm, set, restore, land and reap

Many lifecycle commands pull commits home and refuse when the pull fails or the
sandbox holds uncommitted or untracked paths (any `git status --porcelain`
line). Manual reapers are a data-loss boundary: Sprites can destroy an
unbound, over-lifetime sprite even while running, and Vercel orphan reap deletes
tag-proven sandboxes and their snapshots. Neither path pulls Git commits or
checks for dirty worktrees. Inspect the dry run and recover needed work before
applying either reaper.

| command                         | behaviour                                                                                                                                                                                                                                                                                                                                                                                | instead                                                                      |
| ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| `wt rm`, TUI delete             | pulls Git commits and synced files first; refuses on a failed pull or a dirty sandbox. `wt rm --yes` skips only the prompt; `--discard-sandbox` allows loss after an explicit confirmation, and deprecated `--force` also discards local changes. TUI force delete retains its existing behavior. With `--delete-branch`, a branch that received sandbox commits is kept, with a warning | commit inside the sandbox and retry, or `wt rm --yes --discard-sandbox`      |
| `env down`                      | refuses a dirty sandbox or a failed pull: `could not pull back from sandbox <id>: ...; nothing was destroyed. Re-run with --force to destroy anyway`. `--stop` never refuses                                                                                                                                                                                                             | `env down --force`, or `env down --stop` to park it                          |
| `env deprovision <id>`          | never destroys a sandbox bound to a registered worktree; `--all` skips those and refuses when a binding cannot be resolved                                                                                                                                                                                                                                                               | `env down --worktree <wt>` or `wt rm <wt>` first                             |
| `env rm`                        | refuses while a registered worktree resolves to that env with a provider sandbox                                                                                                                                                                                                                                                                                                         | `env down --worktree <wt>`, `wt rm <wt>`, or `env set <env> --worktree <wt>` |
| `env set`                       | away from a provider env, pulls best-effort and names the sandbox it leaves, for headless worktrees too                                                                                                                                                                                                                                                                                  |                                                                              |
| `env restore`                   | refuses a failed pull or a dirty sandbox and sends no restore request                                                                                                                                                                                                                                                                                                                    | commit inside and retry, or `env restore <id> --force`                       |
| `env reap`                      | manual Sprites and Vercel reap can delete directly without pulling commits or checking dirty paths; inspect the dry run before `--apply`                                                                                                                                                                                                                                                 | `thegn env reap --provider sprites` or `thegn env reap --provider vercel`    |
| `land --release-sandbox`        | re-checks right before releasing; a dirty sandbox is kept (exit 0, `!` line)                                                                                                                                                                                                                                                                                                             |                                                                              |
| `merge land`, TUI land          | pull first, as `thegn land` does. A pull that fast-forwards the branch makes the queued candidate stale: refused                                                                                                                                                                                                                                                                         | re-queue with `thegn merge add`, or `thegn land`                             |
| `wt prune`                      | never removes a worktree bound to a provider sandbox (keep reason `provider-sandbox`)                                                                                                                                                                                                                                                                                                    |                                                                              |
| closing (forgetting) a worktree | names the sandbox it leaves, for headless worktrees too                                                                                                                                                                                                                                                                                                                                  |                                                                              |

Lifetime reapers (Sprites) keep a sandbox bound to a registered worktree and
warn once; when any worktree's binding cannot be resolved they keep every
sandbox. Fly and VPS reaping is unchanged. Background passes decide "bound"
offline and never wake a sandbox; the hibernator only execs a sandbox of a
sleeping kind (Sprites, Fly, machine0) when a listing shows it awake.

## Exec streaming

Non-tty `sprite-exec` streams output without a cap, sends remote stderr to
stderr (stdout no longer carries the stderr tail or the 1 MiB marker) and
forwards a non-terminal stdin. TTY mode runs only when stdin and stdout are
both terminals. Provisioning (`run_exec`) is unchanged.

When a non-tty stream drops without an exit status, `sprite-exec` reattaches to
the session the server announced, after 1, 2, 4, 8 and 15 s, printing one line
per attempt on stderr. It asks the server to resume after the stdout and stderr
bytes already received, so stdout is not repeated, and it never runs the command
again. The exec protocol cannot resume stdin or confirm that the command read
it, so if the stream drops after any piped stdin was sent, even all of it,
`sprite-exec` does not reattach: it exits nonzero and says on stderr that some
input may be lost. The remote command may still be running with incomplete
input, so check it before you run the pipe again. A drop before any stdin was
sent still reattaches. When every attempt fails it exits with
`exec stream ended without an exit status` and the last reattach error.

A TTY session (a sprite pane) uses the same delays, then retries every 15 s for
as long as the sprite cannot be reached, so a laptop that slept or lost Wi-Fi
gets its pane back. A one-line notice names the session while it retries. What
you type meanwhile is sent after the reattach, up to 256 KiB; a paste that does
not fit is dropped whole, with everything typed after it. After about 30 s the
notice says that Ctrl-C stops the retries. It also stops at once when Sprites
answers that the session is gone. Any other refusal is retried, so with an
expired token press Ctrl-C: the last line then shows the refusal. If the stream
keeps dropping within a minute of each reattach, it checks the session list
after five drops and goes on only while the session is running or the list
cannot be read. The last line names the session and gives the command to attach
to it by hand: `thegn sprite-exec <sprite> --attach <session>`. Run it in a
terminal to use the session interactively.

## Parity run summary

`test/remote-parity.sh` ends with a `RUN SUMMARY` block listing each step's
result and timing.

## Unverified

Not confirmed against a live provider:

- the guest has the `C.UTF-8` locale;
- the shape of the server's replay on reattach;
- whether a non-tty session outlives a dropped socket long enough to reattach,
  and how the server honours `output_offset`;
- the largest WebSocket message the server accepts;
- whether an open, idle exec keeps a sprite awake;
- whether Sprites applies the cols and rows in the exec URL itself (the explicit
  resize makes it moot, and the live log will say);
- where the limit on a very large paste is;
- whether the hermes installer uses npm;
- the cause of the parity P15 failure (pending the live run);
- the P15C exit 1.

## Remote worktrees

`[sandbox.remote] host` runs worktrees on another machine. Control-plane
work (git reads, container lifecycle) always uses ssh; the interactive
pane uses mosh by default, so it survives network changes. `[remote]`
tunes keepalives, timeouts, and retry backoff for flaky links.

An SSH destination (`[sandbox.remote] host`, `[env.<name>.ssh] host`, and
the `sandbox.remote.host` of a profile or env) is trimmed before the
leading-dash and inner-whitespace checks: after trimming it may not start
with `-` or contain whitespace, and control characters are rejected anywhere.
Leading and trailing spaces are therefore accepted. Such a value fails
`thegn config validate` and the config is not loaded, because ssh would read
a leading-dash value as an option, not a host.

**SSH panes require a persistence transport before launch.** Plain SSH panes
start only when usable `dtach` is available. Mosh panes start with
`mosh-server`; if mosh cannot start and the pane falls back to SSH, that
fallback also requires usable `dtach`. A working mosh path also needs the
local `mosh` client to start the remote server. If a required tool is absent or
unusable, the pane prints a warning and exits before running the command. In
that case, the shell will not survive detach and relaunching opens a fresh
shell. `thegn doctor` reports the persistence status (below). Fix plain SSH or
SSH fallback with `brew install dtach` (macOS) or `apt install dtach`
(Debian/Ubuntu), or install `mosh-server`, install the local `mosh` client,
and set `transport = "mosh"` for the env.

`thegn doctor` preflights each `[env.<name>] placement = "ssh"` with its own
ssh target over a short, bounded ssh probe: whether the host is reachable, and
whether `mosh-server`, `dtach`, `podman` and `docker` are present. When the
configured pane transport has no usable persistence tool, doctor warns that
the pane will be refused and names the install commands above. Named-host SSH
envs use the same host connection settings as launch. When a target with a
`jump_host` is unreachable, doctor also checks the jump host alone and says
which of the two hops failed. If no container runtime is found, the launch
halts and names the fix: install podman or docker there, or set
`[env.<name>.sandbox] backend = "none"`
to run bare on that host with no sandbox. The halt also offers
`[h] run on host`, which runs that worktree bare on the ssh host (never on your
machine) for this session only; nothing is remembered.

For each `[host.*]` SSH host, `thegn doctor` always makes a fresh runtime
probe even when the earlier persistence probe failed. If a fresh probe
reports unreachable, the remaining backends are reported as not probed rather
than as live results.

If the remote host has no `mosh-server`, the pane prints mosh's error and a
one-line notice saying how to install mosh (or set `transport = "ssh"`), then
tries plain SSH. That fallback starts only when usable `dtach` is available;
otherwise it prints the SSH persistence warning and refuses to start the pane.
The same happens when mosh cannot start a server for another reason. A pane
that keeps crashing reports its last real error line, not the ssh login banner.

**Panes behind a jump host always use SSH.** `jump_host` carries mosh's ssh
bootstrap but not its UDP session, so with `jump_host` set the pane uses plain
SSH whatever `transport` says, and the target needs `dtach`. `thegn doctor`
notes each target where this replaces mosh, and `thegn config validate` warns
when `transport = "mosh"` is written next to a `jump_host`.
Doctor resolves each SSH env as a launch from the current worktree would, so an
env with no `host` of its own is reported with that worktree's target.

> Remote worktrees over SSH/mosh are supported on the stable channel. Kubernetes
> and cloud providers other than Sprites and Vercel are not live-verified and
> are offered by the wizard and `thegn fleet` on the dev channel only — see
> [[release-channels]].

Daytona is in maintenance: thegn drives its REST API; interactive panes need
the ssh gateway (planned). `thegn doctor` marks a Daytona env experimental and
`live_verified: false`, like Hetzner.

For Sprites, the static bridge is uploaded to a staged file and checked by
SHA-256 before it is moved into place. If the install cannot be verified, the
bridge connection is skipped. It lives at
`/var/tmp/thegn-bridge/<sha256>/thegn`, outside the worktree. Its digest is
re-checked before thegn starts it through the provider's native exec API or
for a reverse tunnel. A provider launch through its control command, such as a
vendor CLI, checks the digest again before running the helper; changed bytes
are refused with `thegn: resident bridge digest mismatch`. Vercel uses its
host-side `vercel-exec` bridge and does not upload or retain this helper.
When a provider's `exec_command` uses `ssh` with a host, its checked bridge
launch is passed to the remote shell as one quoted word.
The resident bridge scrubs secret-shaped text, including tokens, credentials in
URLs, and private-key blocks, from command error output before returning it;
standard output is returned unchanged.

A remote checkout with commits or changes made since thegn last synced it is kept for recovery, and thegn shows how to recover it.
An interrupted SSH staging transfer can retry only for the same remote authority,
destination, and source commit; other incomplete attempts stay in place for
reconciliation. Promotion and attempt cleanup refuse symlinked ownership paths
and preserve them for manual reconciliation. The destination is not marked
synced until staging is complete.

On provider placements, an explicit isolation request thegn cannot enforce is
refused before provisioning, credential access or upload. Without such a
request, the placement runs as `provider-managed (unverified)`; `thegn doctor`
shows that floor.

A thegn-derived VPS or Fly sandbox name is bound to the worktree that created
it. Another worktree resolving to the same name is refused before a provider
call.
VPS and Fly ledger records carry a credential-free fingerprint of the provider
kind, API authority, and configured (or default) token variable name, never the
token itself. A name recorded under another account is refused; the VPS reaper
quarantines that record and does not delete it.
VPS resources with only the legacy `tg-host` label are quarantined for manual
reconciliation, even if a local ledger row exists; that label does not identify
a controller generation.
VPS resources with a controller label but no readable ledger row are also
quarantined regardless of age; labels locate resources but do not authorize
deletion.
The Fly reaper also quarantines records for another account without revoking or
destroying them. If it cannot determine the current account, it quarantines
every record before making provider calls.
If the UI is running, a change to the non-empty set of resources a VPS or
Fly reaper keeps for review raises one alert toast for that provider, naming
the first and counting the rest. An unchanged set does not repeat it.
A VPS or Fly `max_instances` cap
counts sandboxes for the same provider account; records without an account or
that cannot be read count against every account.
VPS and Fly creates also refuse a name that already has a ledger record. If a
create response was lost, retry only after the reaper reconciles the record or
you destroy the sandbox; the existing intent prevents a duplicate billable VM.
On the dev channel, `max_lifetime_secs` is enforced by the Fly and VPS reapers
(Hetzner and DigitalOcean); Vercel has a background lifetime reaper, and
Sprites has an opt-in reaper. Providers without a lifetime reaper, such as
machine0, do not enforce it; `thegn config validate` warns when it is set.
Destroy those instances yourself or set the value to `0`.

A provider env with no remote transport fails closed: it halts before
provisioning instead of running the session on the host. Fly sessions run on
the Fly machine over thegn's ssh bridge. Sprites headless sessions use native
exec and start in the provisioned checkout; `interactive_command` is only used
with `exec = "cli"`: with `exec = "auto"` or `"api"` the `exec_command` and
`interactive_command` keys are ignored (`thegn doctor` warns), and a worktree
whose saved transport prefix is stale is repaired on its next launch. Fly
provisioning installs Nix even when running as root without sudo. A plain ssh
host with `data = "in_env"` has the repo seeded at `env up` or session open into
`$HOME/thegn-worktrees/<repo>/<worktree>-<hash>`, where `<hash>` is a short
hash of the local worktree path, so same-named repos or worktrees never share a
checkout. `env down` removes a remote checkout only when it has that layout
under the host's `$HOME`; any other recorded remote path is left in place and
only its location is cleared. `thegn wt rm` has the same limit and warns when it
leaves a checkout in place; otherwise it renames the checkout to
`.thegn-trash.*` beside it and the host deletes that in the background.
The provider "provisioned" marker and cached sandbox home
live in the state dir, so the CLI and daemon agree, and `.thegn-provisioned` is
excluded from git in remote checkouts. Provisioning fails clearly when Nix is
required but did not install, and interrupted Nix builds no longer leave the
store broken.

The Hetzner provider is experimental: its lifecycle has not been verified on a
live account, and `thegn doctor` says so.
For Hetzner and DigitalOcean, `thegn env image-bake` requires a shutdown poll
that explicitly reports the instance stopped; malformed or transitional
status keeps waiting and the bake fails closed at its deadline.

On the dev channel, an unreadable or malformed VPS or Fly ledger record is
refused rather than treated as absent. Destroy, retarget, address lookup,
`vps-ssh` and managed-key selection refuse it; a refused destroy keeps SSH
custody and tells you to fix or remove the record before retrying. SSH keys
that thegn registers with Hetzner, DigitalOcean and machine0 are named
`thegn-managed-` followed by the first 32 hexadecimal characters of a
domain-separated SHA-256 digest over the domain tag, the length-prefixed
provider and account, and the decoded public key. The same key gets a different
name for each provider and account, so you cannot recompute the name from the
public key alone. For Hetzner and DigitalOcean the VPS account input is derived
from the environment's credential reference and API authority (scheme, host,
and port), and is empty when no credential reference is set. For machine0 it is
the managed key's account label. If a key with the same material is already
registered under any name, thegn reuses it instead of adding another. An
invalid OpenSSH public key is refused.

On the dev channel, the Fly backend strictly parses an app's machine list and
rejects malformed lists or duplicate machine IDs. If more than one live
thegn-managed machine is present, it refuses to choose one.

Machine0 creates and restores are serialized across thegn processes by an
owner-only lock in the VPS registry. A create that cannot get the lock within
the six-minute readiness budget is refused with a busy message.
Machine0 image, SSH-key and VM lists are parsed strictly: an unrecognised
response shape, an unidentifiable row or a duplicate entry fails the operation
instead of being treated as an empty or shorter list. Machine0 readiness,
status and SSH-auth waits, and Fly's sshd probe, count each in-flight request
against their total time budget.
Machine0 records a pending reservation before creating a VM, and reservations
count toward `max_instances`. If the create outcome is unknown, such as after a
lost response, the reservation remains; retrying the create, or reopening the
worktree once machine0 lists the VM, adopts it (waits for it, applies
provisioning, and records its SSH key) instead of creating a duplicate. The
reservation is retired only after provisioning and SSH custody publication
succeed, including after restore. A custody-ledger lock wait is bounded and
runs off the async runtime. The error says to retry
later or destroy the sandbox to retire the reservation. A VM with that name
and no pending create from this machine is refused. A machine0 destroy
treats only an explicit VM absence from a machine0 business response as an
already-gone VM; a JSON-RPC "Method not found" or an HTTP error status from the
MCP endpoint itself, such as a 404 for an expired session or a wrong endpoint
path, fails the destroy and keeps local state and SSH custody. A machine0
restore records SSH custody for the recreated VM. The
Sprites list follows every page and refuses results over its page or row limit, or an ambiguous
continuation, rather than treating a partial list as complete. Configured
provider ids at `env.<name>.provider.id` must be lowercase for Sprites,
Hetzner, DigitalOcean, Fly, machine0 and Vercel; validation refuses uppercase ids.

Machine0 `provision_flake` accepts an absolute local flake path or a pinned
`github:`, `gitlab:`, or `sourcehut:` ref with a 40- or 64-digit hexadecimal
revision. Relative paths, mutable branches and tags, other remote ref forms,
and an explicit empty or whitespace-only output attribute after `#` on a local
or remote ref are refused before upload or activation. A completely empty
`provision_flake` skips provisioning. Local paths are canonicalized before the
flake tree is collected.

VPS and machine0 sandboxes pin their SSH host key on first contact with
`accept-new` in a per-instance file under `$XDG_STATE_HOME/thegn/vps/known_hosts.d/`, moved once
from `~/.thegn/vps` (the VPS and Fly machine ledger lives beside it).
`thegn env show` warns about risky sandbox mounts such as the runtime dir or
profile trees. Thegn creates that directory with owner-only
permissions before managed SSH connections, refuses a symlinked or
non-private directory, requires the same key on later connections, and
removes the pin when it destroys a VPS or machine0 sandbox. Creating a machine0
VM also clears a stale pin left by an earlier VM with the same name.

If local parity fails during provider provisioning, autonomous launches on
that worktree are refused until a later provision applies parity cleanly;
interactive panes can still open. Until the copy succeeds, `thegn env status`
and the worktree's row in the Environments panel say
"local changes were not copied", also after a restart. The next open of the
provisioned sandbox retries the copy once, and only if its checkout has no
changes and is still on the commit and branch provisioning left it on.
A changed sandbox is never overwritten: thegn warns, keeps the state visible
and does not retry again, so copy the work out yourself and re-create the
sandbox. If the sandbox cannot be checked, the retry is kept for a later open.
Parity capture checks HEAD, tracked diff
bytes, untracked paths, bytes and archive-relevant file modes, and Git status
before publishing; a changing worktree is retried once, then reported as a
failure. Captured artifacts are uploaded into a fresh operation-scoped sandbox
directory through the provider's private-write request, then read back for size
and digest verification before replay.
When provisioning has a repository transport (an origin clone or a
bundle seed), a worktree with no commits yet carries its staged and untracked
files into that checkout. An originless worktree has no repository checkout to
receive parity and does not schedule a parity replay. Each parity artifact
(commit bundle, tracked patch, untracked-file tar) is capped at 256 MiB to fit
the provider file-write limit; a larger one is refused before upload and the
warning names it, so commit, push, ignore or remove the large files and re-open
the worktree.
Host-parity closure pushes use a per-installation signing key and are
skipped with a warning rather than sent unsigned when signing is unavailable.
The iroh call-home reach is available only in builds with the `iroh` feature;
`thegn doctor` reports whether it is built in.

For remote and provider worktrees, thegn reads `.gitmodules` from the remote
commit and rechecks approved submodules before initializing them. It validates
the remote worktree sync plan before uploading anything. A provider sandbox's
network policy is applied and read back before its first command; a mismatch
stops provisioning. If an existing sandbox's policy cannot be verified, thegn
refuses to provision it and leaves it in place.
For provider sandboxes, network allow and block entries are trimmed,
lowercased, stripped of a trailing dot, and deduplicated before the provider
policy request; non-ASCII entries (use `xn--` punycode), IP literals, and
malformed domain patterns are refused with the entry named in the error. Any
allow entry keeps the final deny-everything-else rule, even when blocks shadow
all allow entries.
For Vercel, the read-back is the provider's reported policy; when Vercel
reports only the policy mode, thegn compares the mode and logs that the policy
was applied but not verified.
A provider launch using `sealed-tunnel` with a VPN configured is refused before
provisioning; if a refused launch created its provider sandbox, thegn destroys
that sandbox.

With `data = "sync"`, closing the worktree copies sandbox changes back by
comparing each file with what the upload sent: a file the sandbox did not
change never overwrites a local edit. A file changed in both places (or deleted
locally and changed in the sandbox) stops the sync with a list of files; nothing
is written locally and the sandbox is kept. Make each listed file match one
copy and close again. Files and directories excluded by `.gitignore`, `.ignore`,
`.git/info/exclude` or your global git excludes file are not compared or copied
back (the upload skips them too), so build output never blocks the sync. Files
deleted in the sandbox are not deleted locally.

An SSH `sync` projection pulls the remote tree on its initial mount and pushes
local changes on refresh and close. A later mount refuses to pull into an
existing working copy because the projection has no durable baseline to tell
unchanged cached files from local edits, and an open pane could save during a
transfer. The error lists the local paths it found, bounded and with terminal
controls neutralized, and leaves both trees untouched. Keep the working copy
and resolve or copy its files manually before retrying. A refresh or close push
also refuses a working copy that is missing, a symlink, or not owned by you.

SSHFS mount and unmount, and the rsync transfers used by `data = "sync"`, reject
a destination that is not a `[user@]host` name, or whose user or host begins
with `-` or contains whitespace, control characters, path or operand
separators, before any mountpoint or manifest side effect; valid IPv6 literals
are accepted bare or bracketed. They have deadlines and bounded,
terminal-control-neutralized error output. A transport is refused on platforms
where thegn cannot terminate its whole process tree safely.

SSHFS and sync projections use separate local working copies for differently
named environments, even when those environments target the same SSH host and
remote directory. The projection key does not yet include the local worktree,
so two worktrees using the same environment and SSH target can still share a
projection; avoid running those launches concurrently until worktree-scoped
projection ownership is added.
