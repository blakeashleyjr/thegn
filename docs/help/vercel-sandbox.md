---
id: vercel-sandbox
title: Vercel sandboxes
parent: sandboxing
---

# Vercel sandboxes

> **Stable since alpha.132.** Vercel Sandbox environments are opt-in and require
> a Vercel access token plus team and project IDs. See [[release-channels]].
> For the stable remote-offload overview and readiness checks, see
> [[remote-offload]].

An environment with `provider = "vercel"` runs a worktree in a Vercel Sandbox
microVM. thegn drives it through Vercel's HTTP API and a hidden `thegn
vercel-exec` bridge; there is no SSH. The alpha.144 release proofs pass live
on Linux and macOS.

## Setup

```toml
[env.cloud]
placement = "provider"

[env.cloud.provider]
provider = "vercel"
team_id = "team_abc123"
project_id = "prj_abc123"
api_key_env = "env:VERCEL_TOKEN"
size = "2"
```

- `api_key_env` is a secret reference (keyring, file or env). It is resolved at
  call time and sent only to Vercel's API. It never reaches the VM.
- `team_id` and `project_id` are required and are not secrets.
- `placement = "provider"` is required. A `provider` with any other
  `placement` is ignored, and `thegn config validate` warns about it.
- When a terminal pane opens, thegn writes the admitted interactive host (and the
  `/health` host, or a refused host) once to stderr and at `info` in the log.
  Only the host is written, never the URL query or the ticket.
- Network egress is **denied by default**: a new sandbox cannot reach any
  host. `egress = "registries"` allows only package registries and git hosts;
  `egress = "allow-all"` opens it. See **Network egress** below.
- `max_instances` defaults to 2; `max_lifetime_secs` defaults to 24 hours.
- `max_instances` counts the union of relevant ledger records and
  controller-tagged sandboxes in the account inventory. Stopped sandboxes and
  tagged orphans both occupy slots. Job sandboxes (`tg-job-*`) count against
  the same cap as worktree and terminal sandboxes, so with the default of 2,
  one worktree sandbox and one job attempt fill it. A full local ledger or
  incomplete provider listing can refuse creation. Set a higher value in
  `[env.<name>.provider]` to raise the cap; `0` selects the default of 2. This
  is an instance limit, not a spend cap.

## What works

- Terminal panes (an interactive PTY) and headless agent lanes.
- The repo is copied in as a git bundle, or as a boundary-aware Git pack when
  the local checkout is shallow. Nothing is cloned from an origin inside the VM.
- A stopped sandbox resumes when you open a pane. The alpha.144 live proof
  confirms Vercel reports it running after resume; filesystem persistence
  across resume has not been verified live.

## What does not

- SSH, mosh and `connect = "ssh"`.
- `host_cache` and reverse tunnels.
- Checkpoints.
- Credentials by default: API keys, agent configs, dotfiles and git tokens are
  never sent to the VM. See "Model credentials" below for the one opt-in.

If the interactive PTY is refused, panes fall back to a stream mode without
resize or full-screen programs.

## What a live run needs

- A Vercel access token scoped to the team, kept as a keyring or 0600 file
  SecretRef, never in config.
- The team id.
- The project id. Sandboxes bill to it; Hobby caps sessions at 45 minutes and
  4 vCPU, so Pro is preferred.
- An explicit spend authorization.

## Cost

Vercel bills usage. A stopped sandbox costs no compute or memory, but its
snapshot storage still bills. `thegn fleet cost` estimates snapshot storage
for the current session; it does not estimate data transfer. A session is
created with a 30 minute timeout and is extended only while a thegn bridge is
running, never at idle. Cost shown in thegn is an upper-bound estimate.

## Teardown and results

At the configured `max_lifetime_secs` ceiling, the background Vercel reaper
stops a billing sandbox so compute drops to zero, then deletes the sandbox and
its snapshots after a seven-day grace period. Cleanup happens on an eligible
background pass while a thegn client is active; the reaper does not resume
sandboxes. A recorded sandbox whose owner is proven gone can be deleted before
the ceiling. Unknown provider age prevents deletion.

If configured Vercel environments share credentials and lifetime settings but
use different team or project scopes, the automatic reaper pauses and warns.
The lifetime ceiling is unenforced until the scopes are made unambiguous.

Pull work back before deletion:

```sh
thegn env pull
```

`thegn env down --stop` parks the sandbox without deleting it. A stop and the
lifetime ceiling both run before terminal resume.

## Stop, resume and expired snapshots

- A one-shot command that Vercel refused because the session had stopped is
  retried once after the sandbox is resumed, and only when waking is allowed.
  The same single retry applies to streamed commands, interactive shells and
  file transfers (uploads, downloads and the login upload). It happens only
  when Vercel refused the request before starting anything, so nothing runs or
  is written twice; a second refusal is reported as the error.
- A stopped sandbox past the configured lifetime ceiling is refused for
  terminal resume. An explicit `thegn env pull` can still wake it. If a resume
  fails because Vercel has expired its snapshot, thegn leaves the sandbox in
  place at that time; the background reaper can still delete it under its own
  rules.
- If `createdAt` is absent or nonpositive, the sandbox age is unknown. Terminal
  resume is allowed, and the lifetime reaper skips enforcement because it
  cannot establish the sandbox's age.
- Stopping a session that is already stopped counts as success.

This fetches the bundle into `refs/thegn/pull/<worktree>`; only the lane's own
branch fast-forwards. See [[sandboxing]].

## Destroy proof, exec ceiling and live shape checks

- **Destroy keeps the record until proven gone.** After the DELETE returns
  2xx, thegn polls `GET` (never resuming the sandbox) every poll interval for
  up to 30 s. A 404 removes the ledger record and deletes the snapshots. A
  sandbox that is still present keeps the record and returns an error, which
  matches the 60 s listing proof `env down` already requires.
- **A create with an unknown outcome keeps its record.** After a timeout or a
  server error, a sandbox that thegn cannot see yet may still appear. Its
  pending record holds a `max_instances` slot until the background reaper
  checks it, at least 10 minutes later, and deletes the sandbox or drops the
  record. A create that Vercel refused outright leaves no record.
- **A snapshot listing that did not finish** deletes what it listed, reports
  an error and keeps the record. Run the destroy again to continue.
- **Exec ceiling.** One exec request may run for up to 31 minutes; the
  facade's outer deadline governs. A stream that ends with no command exit is
  an error: "vercel: run command ended without an exit status".
- **Exec keep-alive.** While a provisioning command runs, the exec checks the
  session every 5 minutes (`EXTEND_CHECK_SECS`) and extends it when it is due.
  It also checks at the start when under 10 minutes remain or the expiry is
  unknown. The expiry comes from the session's start time and timeout when
  Vercel reports both. A background git or file read never checks or extends
  the session, however slow it is. This way a long provisioning command is not
  cut off by the 30 minute session timeout. The lifetime ceiling still bounds
  it. A failed or timed-out check is logged at debug level and does not fail
  the exec. If the extend reports
  the session gone (HTTP 404 or 410), the exec ends with that error, because
  the command can no longer finish. Other 4xx extend responses stop extending
  and produce one warning.
- **Live sentinels.** `test/vercel-live.sh` step `3s` checks that the
  `fleet list --json` response shapes parse, and `7s` does the same for
  `fleet cost --json`. Step `4b` checks the exec exit code. Both sentinels
  WARN rather than fail when a field is missing.
  Steps `8s` and `8r` prove that a stop and a resume reached Vercel.
- **Fixtures.** `crates/thegn-svc/tests/fixtures/vercel/README.md` records
  that those JSON files are the shapes thegn parses, not captured bodies. A
  captured body (with secrets removed) would make a parse change fail CI
  instead of waiting for the next paid run. The alpha.144 live proof covers
  destruction in step 9 and the resulting fleet state in step 9c.

## Model credentials

One key, per environment, default `none`. On Vercel, an omitted setting sends
no login file; upload happens only when your own config explicitly opts in:

```toml
[env.cloud.provider]
model_credentials = "none"   # "none" | "upload" | "proxy" | "inject"
```

Only your own config file can set it. The env wizard never writes a value other
than `none`, `env create` has no flag for it, and a repo-local overlay cannot
set it. On Vercel it defaults to `none`. Sprites accepts the same `none` and
`upload` values; leaving it unset there asks once per project whether to
forward, and a headless launch withholds with a hint instead of asking (see
[[environments]]). Every other provider accepts only `none`, which withholds host
model API keys and agent logins; leaving it unset there keeps uploading agent
logins through `[sandbox.home] agents`.

| Mode     | What leaves the machine                                                                           |
| -------- | ------------------------------------------------------------------------------------------------- |
| `none`   | nothing: no model credential is sent; model-backed agents cannot log in                           |
| `upload` | copies your login file(s) into sandbox memory (tmpfs) at each terminal open                       |
| `proxy`  | refused: not implemented                                                                          |
| `inject` | refused: would hand the model key to Vercel's firewall (the key is stored by Vercel); not offered |

`thegn doctor` prints the mode in effect and what leaves the machine; the env wizard only notes the default `none`.

`thegn agent run` refuses, before it provisions anything, when the agent would
start logged out: any known agent while `model_credentials` is omitted, and any
agent other than claude and codex under `upload`. Two things lift the refusal: a
model API key the agent can use in the `env` of an active `[bundle.<name>]`
(that key enters the sandbox), or an explicit `model_credentials = "none"`,
which launches without credentials.

### Upload

- Only claude and codex. claude: the host `.credentials.json` plus a
  synthesized `.claude.json` holding only `{"hasCompletedOnboarding":true}`.
  codex: `auth.json` only. Nothing else is sent: no account trees, settings,
  hooks, MCP config, git tokens, ssh keys or dotfiles.
- Files go to `/dev/shm/thegn-login-<nonce>/<agent>/` (dir 0700, files 0600,
  checked with `stat`). If `/dev/shm` is not tmpfs, thegn refuses; there is no
  disk fallback. Agents find it through `CLAUDE_CONFIG_DIR` or `CODEX_HOME`.
- The bridge removes its login directory when the terminal session ends.
  `thegn env down` stops or deletes the sandbox, which destroys its tmpfs too.
  Every terminal open re-uploads if the directory is missing (unverified that
  the persistent auto snapshot excludes it; see Unverified).
- Only in a terminal pane or a headless session, which are explicit user
  actions. Never in capture mode, the reaper, provisioning, doctor, fleet or
  any read.
- Before the first byte is written, the sandbox egress policy is narrowed to
  the model hosts plus `[env.<name>.sandbox] network_allow` domains, falling
  back to `[sandbox] network_allow` (plus
  `registry.npmjs.org` when agents are installed). Allow entries are read in
  the [[sandbox-network]] host-pattern grammar (`x.com` is the apex and its
  subdomains, `=x.com` that host only); `*` and entries with a port suffix are
  left out. `network_block` applies as in **Egress policy** below: a blocked
  host is never reopened, and a block inside an allowed `x.com` leaves only
  `x.com` itself. The upload is refused when a block inside `*.x.com` cannot be
  expressed, or when the blocks (such as `*`) leave the agent no model host. If
  the policy cannot be applied, nothing is uploaded. An allow-all policy is
  replaced in upload mode.
- The env is resolved from the sandbox's owner worktree and its bound env; if
  that fails and exactly one vercel env exists, that one is used; otherwise
  `vercel-exec` refuses to open the session and names the configured Vercel
  envs, so bind the worktree with `thegn env set <name> --worktree <path>`.

## Network egress

A Vercel sandbox gets **no network access by default**: `curl example.com`
fails inside it. thegn sends the policy when it creates the sandbox and sends it
again every time it resumes a stopped sandbox, so a resumed sandbox never runs on
a stale policy. If the policy cannot be applied on resume, the sandbox is not
handed out. A sandbox that is already running keeps its policy: a background read
never replaces it.

```toml
[env.cloud.provider]
egress = "registries"            # deny (default) | registries | allow-all
egress_allow = ["example.com"]   # extra hosts for deny and registries
```

| `egress`     | Reachable from the sandbox                                                                                                                                                                                 |
| ------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `deny`       | Nothing, plus any `egress_allow` hosts. The default.                                                                                                                                                       |
| `registries` | `crates.io`, `static.crates.io`, `index.crates.io`, `registry.npmjs.org`, `pypi.org`, `files.pythonhosted.org`, `github.com`, `codeload.github.com`, `objects.githubusercontent.com`, plus `egress_allow`. |
| `allow-all`  | Everything. Code in the sandbox can reach any host. An explicit choice.                                                                                                                                    |

`egress_allow` uses the host-pattern grammar from [[sandbox-network]]: `x.com`
is the apex and every subdomain, `*.x.com` subdomains only, `=x.com` exactly
that host. `*` and port suffixes are refused; choose `allow-all` to open
egress. Set it at creation with `thegn env create <name> --provider vercel
--egress registries`, or pick it in the new-environment wizard under
**network**. Only your own config can set these keys; a repo `.thegn.toml`
cannot. Changes take effect on the next create or resume.

### Egress policy

The model-login narrowing is a separate, tighter step. Every other time, thegn
sends one policy: the provider's `egress` and `egress_allow`, plus
`[env.<name>.sandbox] network_allow` (falling back to `[sandbox] network_allow`),
minus `network_block`. In `network_allow`, `*` means allow everything; in
`network_block`, `*` means allow nothing. thegn remembers the lists per sandbox,
so a resume sends them again.

Vercel only has allow lists. Blocking a host inside an allowed `x.com` keeps
`x.com` itself and drops its other subdomains. A block inside `*.x.com` or
`allow-all` cannot be expressed, so opening the sandbox fails and says so.

The lists are added together, so `network_allow` does not narrow
`egress = "allow-all"`: the sandbox can still reach every host. To limit it to
`network_allow`, use `egress = "deny"`.

If Vercel reports only that a custom policy is set, without its hosts, thegn
cannot recognise a model-login policy set by another process. Opening the
existing sandbox then sends the full policy again, which can cut a running agent
off from its model hosts until the next login upload.

An egress change is applied to the sandbox and to its running or starting
session, and a failed session update is an error.

### Recipe: a dedicated login

The shipped default stays `none`. To use a login that is not your daily one,
change only config (your own config file):

```toml
[env.cloud.provider]
model_credentials = "upload"
login_homes = { claude = "~/.thegn-logins/claude", codex = "~/.thegn-logins/codex" }
```

`login_homes` makes `upload` read those directories instead of the live host
login, so a hostile sandbox can only spend the dedicated account. Like
`model_credentials` it cannot come from a repo overlay.

### Threat model

A hostile process inside the sandbox can:

- Read the files (same VM, root is available) and use the login for model
  calls, spending your subscription or API budget while the sandbox runs.
- Exfiltrate it to any allowed host. With the narrowed policy that is the
  model hosts and your own allowed domains; domain fronting through an
  allowlisted SNI is possible where the CDN accepts it.
- Use the OAuth refresh token to mint new access tokens after the sandbox is
  gone, until you revoke it (`claude /logout` on the host, or the provider
  console). If the in-VM agent refreshes first, the host's rotating refresh
  token may be invalidated.

It cannot reach the Vercel token, git tokens or any other host secret: none are
uploaded. Recommended: use a dedicated account for Vercel lanes.

### Why proxy and inject are refused

`proxy` is not a small addition to tgproxy. Missing: a public HTTPS endpoint
(tgproxy binds plain HTTP); Vercel OIDC verification (no JWT/JWKS code exists);
an "OIDC instead of virtual key" auth mode; per-sandbox scoping to this host's
ledger; revocation on teardown; and subscription logins cannot be fronted, so
it would work only with an API key. It is queued as its own batch. `inject`
would store your model key with Vercel's firewall, which contradicts the rule
that no key leaves your machine; it works only for API keys and stays refused
unless the owner overrides.

## Connection and limits

- **Host pin.** The interactive WebSocket ticket host (and the health host)
  must equal a suffix or end in `.<suffix>`. The key
  `interactive_host_suffixes` in `[env.<name>.provider]` (default empty, which
  means the built-in `vercel.run`, `vercel.sh`, `vercel.com`) overrides it.
  `vercel.app` is never a default: any Vercel user can deploy there. A refusal
  degrades to the stream mode and never breaks the lane.
- **OIDC has no refresh.** thegn reads the token's `exp` locally without
  verifying it. `thegn doctor` shows the remaining time; under one minute is
  shown as "OIDC, expires in under 1m". With under 5 minutes left, requests
  are refused: use a Vercel access token instead.
- **429.** A `Retry-After` of 20 s or less is honoured on retried operations;
  longer waits are refused with "rate limited by Vercel; retry after Ns".
  Create and run-wait are never retried after a 429.
- **Delete** sends `deleteOrphanSnapshots=true` and also removes each snapshot
  itself, after the ownership proof.

## Reaping orphans

```sh
thegn env reap --provider vercel               # dry run: names, ages, tags, estimate
thegn env reap --provider vercel --apply       # typed yes on a tty
thegn env reap --provider vercel --apply --yes # skip the prompt
```

This manual command handles orphaned sandboxes that Vercel lists with this
controller's tag but the local ledger does not record. Each delete rechecks the
tag; any ledger record keeps that sandbox off the orphan list. A partial or
unknown listing refuses `--apply`, and a non-terminal run needs `--yes`. This
orphan cleanup never runs automatically. The separate background lifetime
reaper handles recorded sandboxes at their configured age. Sprites use a
different ledger and reaping policy; see [[sprites]]. Applying the dry run
deletes tag-proven orphans and their snapshots directly, without pulling Git
commits or checking for dirty worktrees. Inspect the dry run and recover needed
work before `--apply`.

## Unpulled results

When a terminal session opens, and again when it ends, thegn writes a marker under
`$XDG_STATE_HOME/thegn/vercel/unpulled/<name>`. The Environments panel row and `thegn doctor` (a count) show it. Press `p` on the row (or run
`thegn env pull <worktree>`) to pull; a successful pull clears the marker.
Confirmed sandbox deletion through `thegn env down`, `thegn wt rm`, or
`thegn env reap --provider vercel --apply` also clears it.

Only regular files with valid sandbox names count as markers; directories and
symlinks in that directory are ignored.
`p` is an explicit key, so it may resume the sandbox. There is no background
resume and no timer.

## Cost estimate

`thegn fleet cost` has a Vercel section for the current session only: active
CPU time, memory and run time, plus snapshot sizes, priced at Pro iad1 rates
($0.128 per vCPU-hour active CPU, $0.0212 per GB-hour memory, $0.08 per
GB-month snapshots). It is an estimate. Earlier sessions are not included.

Active CPU time is already summed across vCPUs. Vercel bills memory in
one-minute minimum increments; the estimate does not round up to them.

A report built from a snapshot listing that did not finish is marked
incomplete. Snapshots left behind by a sandbox that is gone are priced too.

## Selected build and test Jobs

A project can select a Vercel team and project as a runner for pinned build and
test Jobs (runner alias `vercel-<project>`). Only the closed `cargo build` and
`cargo test` recipes run, for the deadline the route forwards. The agent, its
model login and the Vercel token stay on your machine.

The default Vercel Sandbox image has no Rust toolchain. When `cargo` is not on
the sandbox `PATH`, the launcher installs a minimal rustup toolchain (stable)
into the attempt's own home before the recipe starts, so the first run pays the
download. If the image cannot fetch one (no `curl`, or no network), the attempt
stops with a `thegn-job-launch-failed` message on stderr naming the missing
toolchain and reports as indeterminate rather than exit 127.

Rust links through a C compiler, and the default image ships none. When `cc` is
missing the launcher installs one before the recipe starts, with the image's
package manager (`apt-get`: `gcc libc6-dev`; `dnf`/`microdnf`: `gcc`; `apk`:
`gcc musl-dev`), using `sudo -n` when it is not root. Sandbox network policy may allow only
HTTPS, so for `apt-get` the launcher first rewrites `http://` to `https://` in
`/etc/apt/sources.list` and `/etc/apt/sources.list.d/*.sources|*.list`. If the
install still fails on x86_64 and `Cargo.lock` lists no `cc`, `cmake`,
`pkg-config` or `bindgen` crate, the launcher falls back to a self-contained
link: it adds the `x86_64-unknown-linux-musl` target with rustup and builds with
`rust-lld` (`-C link-self-contained=yes`). Otherwise the attempt
stops with `thegn-job-launch-failed: no C linker (...)`. Both installs run in
every attempt's fresh sandbox, so each attempt pays the download and install
time (typically under a minute) before the recipe's own clock matters.

A job sandbox is created with your env's egress list plus these hosts, so a
deny-by-default env still works for cargo recipes: `sh.rustup.rs`,
`static.rust-lang.org`, `index.crates.io`, `static.crates.io`, `crates.io`, and
the OS mirrors `archive.ubuntu.com`, `security.ubuntu.com`, `ports.ubuntu.com`,
`deb.debian.org`, `security.debian.org`, `cdn.amazonlinux.com` and
`dl-cdn.alpinelinux.org`. Add any other host through `egress_allow`; an
`allow-all` env stays allow-all. Interactive sandboxes are not widened.

Each attempt takes one slot of the env's `max_instances`, the same cap worktree
and terminal sandboxes use. There is no separate job cap. An attempt is refused
before anything is created when the cap is full. An attempt whose cleanup is
`pending` keeps its slot until the job ledger's reconcile confirms the delete;
the thegn daemon runs that pass when it starts. `thegn env down` does not free
the slot. To run jobs next to worktree sandboxes, raise `max_instances` in
`[env.<name>.provider]`.

Each attempt gets its own fresh sandbox, so a fresh sandbox is enough to
finish. The steps, in order:

- The provider's team and project must equal the binding's. A mismatch is
  refused before the ledger is written or any request is sent. The ledger
  directory is pinned to the first team and project it served, and recovery and
  cancel check the recorded pair again before touching a sandbox.
- The attempt number and spend cap are written to
  `$XDG_STATE_HOME/thegn/vercel-jobs/<project>/` first. An attempt that would
  exceed the spend envelope is refused.
- The sandbox name is written before the create request, so an ambiguous
  create can be found by name. The sandbox uses the configured `size` as its
  vCPU ceiling and lives for the transfer budget plus the deadline plus five
  minutes. It is never extended. An attempt whose lifetime does not fit the
  smaller of the env's `max_lifetime_secs` and the plan's session maximum (five
  hours by default; the Hobby plan allows 45 minutes) is refused before
  anything is created.
- Every claim re-reads the sandbox and checks this controller's tag and the
  vCPU ceiling. Protected files (`.git`, `.thegn`, credential trees, `.env*`,
  agent homes) are never part of the snapshot.
- The snapshot, including tracked edits, untracked inputs and executable bits,
  is uploaded as tar archives into a per-attempt checkout. One command hashes
  every file in the sandbox; the file set, sizes and hashes must match the
  snapshot, and the root directory digest must equal the pinned source digest.
  A deleted file is absent because the checkout starts empty.
- The command starts detached, under `env -i`, with no environment in the
  request. The sandbox id, session and command id are written to the ledger
  before a result is trusted; if that write fails the attempt is
  indeterminate, never a success.
- An unclear start (a timeout or a server error) is never sent again. The
  attempt reads back as indeterminate with its sandbox deleted or pending.
- At the deadline the command is killed, the session is stopped and the sandbox
  is deleted. The attempt reports a timeout and its outputs are not read.

Cleanup is reported `done` only when the sandbox delete is confirmed.
Otherwise it stays `pending` with the sandbox name in the record. The job
ledger's reconcile settles it when the daemon starts (see below). An unfinished
row is touched only past its deadline, transfer budget and a safety margin, and
a row that changed in the meantime is left alone. The env reaper does not delete
job sandboxes early: it stops them at `max_lifetime_secs` and deletes them seven
days later. Spend is an estimate from elapsed time at a configured rate, also
for an attempt rejected after its sandbox was created; an attempt whose sandbox
may still exist, or an unpriced one, keeps its whole cap committed.

`thegn job run` uses this executor when the selected runner names an
`[env.<name>]` whose `[env.<name>.provider]` has `provider = "vercel"`. The
runner is `--runner`, else `[project.<slug>.jobs] runner`, else
`[jobs] runner`. The same provider table needs `team_id` and `project_id`;
without one of them the run is refused and the missing field is named. The run
and its receipt show the alias `vercel-<project>`.
`thegn job route` shows the chosen env and why it was chosen. See [[cli]].

When the daemon starts, it makes one background pass over the job ledgers of
every Sprites and Vercel env, with the configured `[jobs] runner` first. For
each project ledger with an unfinished attempt or a pending cleanup, it builds
the runner and reconciles the rows recorded for that runner's binding, which for
Vercel is the env's team and project. An
env whose config or token no longer resolves is skipped with a log line (target
`thegn::jobs`). Each ledger is handled once per start, by the first env whose
runner can be built; rows it cannot settle wait for a later start. The pass then
reattaches to orphaned Sprites attempts. Vercel has no session to follow, so the
reconcile is its whole recovery. Nothing is dispatched again.

Ctrl-C on a running `thegn job run` cancels the attempt. Before dispatch, the
command is never started. After dispatch, thegn kills the command, stops and
deletes the sandbox, and records the attempt as cancelled with its cleanup
status. A second Ctrl-C leaves at once; the attempt may then keep running until
its deadline, and a later reconcile settles its row.

Still missing for Vercel jobs:

- A usage report for job sandboxes.
- A separate command to reconcile or cancel an attempt by hand.
- Config keys for the job and sandbox budgets (THE-4003).

## Unverified

The alpha.144 live release proof covers sandbox creation, the first command,
stop and resume on Linux and macOS. Remaining live questions:

- Whether the interactive PTY WebSocket works as implemented (hence the stream
  fallback), and the real WebSocket host (the default suffix list may narrow).
- Whether filesystem contents persist across a resume.
- Sandbox-name and tag charsets, upload and output size limits, and the token
  scopes required.
- Whether Nix works in the image.
- 429 behaviour in practice, and whether deleting a sandbox also removes its
  snapshots.
- Upload: that claude needs nothing beyond `.credentials.json` and
  `{"hasCompletedOnboarding":true}`; that the tmpfs directory never reaches
  the persistent auto snapshot (live step: stop, resume, assert gone); and the
  model host lists (claude `api.anthropic.com`, `console.anthropic.com`,
  `platform.claude.com`, `statsig.anthropic.com`; codex `api.openai.com`,
  `auth.openai.com`, `chatgpt.com`).
- Whether the host's rotating refresh token is invalidated if the in-VM agent
  refreshes first.
- OIDC token algorithm and `iss` (relevant to the refused `proxy` design).
- Whether session history can be listed per sandbox (so the cost estimate is
  current-session only).

## Builds on small sandboxes

A Hobby sandbox has 4 vCPU and 8 GB. One `rustc` can use about 3 GB, so cargo's
default of one job per CPU can get the compiler OOM-killed (clippy and nextest
fail with `Out of memory: Killed process (rustc)`). For a `cargo` recipe, the
selected-job launcher sets `CARGO_BUILD_JOBS` to floor(MemTotal / 3 GiB), at
least 1 and at most the CPU count (2 on the Hobby size). Set `CARGO_BUILD_JOBS`
in the sandbox environment to override it. In an interactive shell in the
sandbox, export `CARGO_BUILD_JOBS` yourself the same way.

The security suite (`just security-e2e`) needs bwrap user namespaces, which a
Vercel sandbox does not provide. That is expected, not a thegn bug: run it on a
host with user namespaces.

The kind is stable. `thegn doctor` may still report that Vercel's lifecycle has
not been verified on a live account; that verification note does not make the
provider dev-only.

## Unverified

- The live casing of Vercel session statuses.
- The cause of the live exit 127 for the agent CLI in a sandbox.
- Whether Fly and VPS keep their records until the machine is absent.
