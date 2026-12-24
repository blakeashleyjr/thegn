---
id: sandbox-backends
title: Sandbox backends and enforcement
parent: sandboxing
order: 1
---

# Sandbox backends and enforcement

Part of [[sandboxing]]. Which backend runs a worktree, what each one enforces, and the isolation floor.

## Backends

`[sandbox] backend = "auto"` walks the chain until one works:
`podman-rootless` → `podman-rootful` → `docker` → `apple` → `bwrap` →
`jobobject` (Windows). There is no host fallback: with no usable backend, a
sandboxed launch is refused under the default floor. Pin one to skip the
probing — `podman-rootless`, `podman-rootful`, `docker`, `bwrap`, `systemd`,
`apple`, `jobobject`, `none`. Reserved (accepted by config, never selected):
`smol`, `wsl`, `appcontainer`; a reserved value warns and resolves through
`backend_chain`, and `thegn config validate` rejects it.

The outer `bwrap` and `systemd-run` launchers are resolved to absolute paths
from thegn's own `PATH`. If either is missing there, launch is refused rather
than resolving it from the pane environment. Loader variables such as `LD_*`
and `DYLD_*` are withheld from the outer launcher. Under `bwrap` they are set
again inside the sandbox; a `systemd-run` launch without `bwrap` drops them.

If the systemd backend cannot create a pane's protected environment file, the
pane still starts without those host-sourced secrets. The launch warning names
each omitted secret key, never its value; secrets are not put on the command
line. A remote placement uses the same rule: ssh and Kubernetes OCI creates
carry the env-file over stdin, while a placement with no confidential carrier
(provider, or remote bwrap/systemd) omits the key with the same keys-only
warning rather than inlining it. A host-matching sandbox environment value is
treated as a secret, so it never rides `--setenv`, `-e` or the remote `sh -lc`
command string.

For local rootless Podman, the first thegn command is the `version` liveness
probe, before container creation or the events client. The `podman events`
client runs in its own process group, which thegn kills at shutdown and on
stream end, reaping it when it exits within the shutdown deadline.
A surviving `pause` process belongs to rootless Podman's user namespace and
may outlive thegn by design.

One chain serves every OS: each OS-native entry is probed only on its own OS.

> **NixOS tip:** set `backend = "bwrap"` to skip the podman probes and get
> instant panes.

> **macOS note:** `podman-rootful` (`sudo -n podman`) is not offered on a Mac:
> podman runs rootless inside its own Linux VM there, so the default chain skips
> it without probing, and pinning it reports it unavailable on macOS. It is
> Linux-only, so BSD and other hosts do not offer it either. Use
> `podman machine set --rootful` with the `podman-rootless` backend instead.
>
> **macOS tip:** `apple` is Apple's `container` CLI. Each container gets its
> own Linux VM, which is stronger isolation on paper than a shared-kernel
> container, but the backend is unverified on a device and has no automated
> runtime coverage. Without `apple`, podman, or docker, a Mac has no backend meeting the default
> floor, so sandboxed panes are refused. Opt out with
> `isolation_floor = "off"`, `backend = "none"`, `enabled = false`, or run on
> host; `bwrap`/`systemd` are Linux-only.
>
> apple: both `network = "host"` and `network = "none"` are refused with
> `network-unexpressible`. Apple's `container` CLI has no host network at all;
> use `nat`. `none` (and therefore `sealed`) is refused because Apple can
> create an internal network, but it is expected to still reach services bound
> on your Mac (not yet verified on a device), so it is not known to be
> offline. Use podman or docker for offline or sealed worktrees on a Mac.

> **Platform status:** the public alpha supports Linux on x86_64, where
> `bwrap`, `systemd`, podman and docker are the backends to use. macOS on Apple
> silicon is supported, with a best-effort sandbox: install Apple `container`,
> podman or docker first, and use podman or docker if you want `sealed`. The
> `apple` backend has no runtime tests; the Windows `jobobject` and `wsl` entries
> are not supported in this alpha.

Container backends (podman, docker) are declined on native Windows for local
placements only; an ssh, connector or provider placement can still use them.

`thegn doctor` reports which backends this machine actually has.

Systemd mount paths are checked when the final sandbox plan is admitted. Paths
with whitespace, quotes, backslashes, `:`, or `%` cannot be represented safely
as systemd properties, so the launch is refused before provider sync or a
projection mount is acquired.

### Ubuntu and AppArmor

On Ubuntu 24.04, AppArmor can block unprivileged user namespaces even when
`bwrap` is installed. thegn runs a bounded bwrap namespace probe before it
selects the backend, so a blocked bwrap is reported unavailable instead of
failing every pane. `thegn doctor` reports uid-map and permission failures as
user-namespace restrictions, and recommends rootless Podman when those
restrictions prevent bwrap from running. It names the probed bwrap executable
and, when the extra profile is installed but not loaded, recommends:

```sh
sudo install -m644 /usr/share/apparmor/extra-profiles/bwrap-userns-restrict /etc/apparmor.d/ && sudo systemctl reload apparmor
```

Rootless Podman is another option. If neither backend is suitable, lower
`isolation_floor` only if running with a weaker boundary is acceptable.

The `systemd` backend also requires a working systemd user session. An installed
`systemd-run` without a user manager is treated as unavailable; start the user
manager or choose bwrap or rootless Podman.

## Enforcement matrix

`thegn doctor` renders one **enforcement matrix** for this host: per backend,
what it actually enforces —

| Cell      | What it means                                                                                                                                                                                                                       |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `fs`      | filesystem isolation: a separate root, unit-level protection, or the host fs                                                                                                                                                        |
| `net`     | `netns; rules advisory` (OCI and Linux bwrap sealed request an own namespace; runtime effects are not yet attested; allow/block lists are advisory), `only when network=none`, `none (host net)`, or `unverified (no none)` (apple) |
| `ceiling` | resource cap strength: hard cgroup/VM, soft `nice`, deferred, or none                                                                                                                                                               |
| `scoping` | process-tree scoping: engine lifecycle, pid namespace, unit, job object, pgid                                                                                                                                                       |
| `class`   | the honest isolation class (below) — what would have to fail for an escape                                                                                                                                                          |

Every cell is **derived** from the same predicates the resolver uses, so the
matrix can never disagree with what actually launches. The ceiling cell reflects
what is _measured_ on this host — a machine without cgroup cpu delegation shows a
soft ceiling for the host-toolchain backends, not a hard one. Backends thegn's
verbs were never checked against a real install are flagged `(unverified)`.
The `network = "none"` OCI cells describe the engine flags thegn emits; this
suite does not yet attest their effect from inside each Podman or Docker runtime.
The Linux bwrap sealed audit runs in `security-e2e`; its runtime effect is not
claimed here until that audit passes.
When `systemd-run` and cgroup CPU delegation are available but no systemd user
manager is reachable, the ceiling uses soft `nice` or no cap if `nice` is
unavailable. With a CPU cap configured, `thegn doctor` prints a `cpu cap note`;
`thegn doctor --json` includes the same text as `cpu_scope_note`.
When the soft ceiling is in use, its label names missing hard-cap prerequisites:
`systemd-run not found`, `no cgroup v2 cpu delegation`, and/or `no reachable
systemd user manager`. `thegn doctor --json` reports the same reason as
`cpu_soft_reason` (null when no soft cap applies).

`thegn doctor` also lists sandbox execution routes such as worktree panes,
queue agents, tests and gates, hooks, language services, and host extensions,
with each route's admission status. `handle` means the launch carries sandbox
admission; `admitted-no-handle` means admission passes without carrying the
handle, and `partial` means only some spawns carry it. `own-gate` means a
separate floor or sealed gate; `host-capped` means host execution under the
shared resource ceiling; and `host-trust` means host execution on user trust.
`thegn doctor --json` includes the table as `sandbox.admission_routes`, with
`id`, `route`, `status`, and `path` fields.

When `[[pipeline.stages]]` are configured, the text sandbox report ends with
a `worker` row for the current worktree (or says there is nothing to probe
outside a Git worktree). `ready` means static readiness classification finds
that the resolved sandbox lets stage workers write the worktree and Git
metadata and reach the current `thegn` binary; it is not a dynamic containment
probe.
`NOT READY` names the first failed prerequisite, such as a missing backend,
unwritable mount or replaced binary. `NOT PROVEN` means the platform or
backend is unsupported by this check; it is not a pass. `doctor --json` also
includes the row as `stage_worker`, with `state`, `ready`, `proven`, `backend`,
`reason`, `provider_home` and `unsafe_full_access` fields. A statically classified
`Ready` state currently reports `ready=true` and `proven=true`; dynamic
containment evidence is not collected. The report describes the current
worktree's sandbox composition, not a live agent run. The check supports
bwrap, podman and docker.
A stage whose agent relocates its credential home (for example `CODEX_HOME`) is also checked: a missing home directory reports
`provider-home-unavailable`.

Queue agents (merge-conflict, gate-failure and PR-queue handoffs) run through
the same check at dispatch time: when the composed sandbox cannot write the
worktree or Git common directory, the agent is not started, the queue entry is
held rather than counted as a failed attempt, and the hold reason names the
readiness class (`cannot-write-worktree` or `cannot-write-git-metadata`) and
the backend.

Agent pipeline runs make the same check after composing the sandbox. If it
cannot write the worktree, the Git common directory or the agent's relocated
credential home, or if the `thegn` binary was replaced since launch, the stage
does not start and the run is refused with the readiness class
(`cannot-write-worktree`, `cannot-write-git-metadata`, `provider-home-unavailable`
or `callback-unavailable`) and backend. The `worker` row in `thegn doctor` is
the same check.

The honest **isolation class**, weakest to strongest:

| Class              | Escape needs…                               | Backends                                                            |
| ------------------ | ------------------------------------------- | ------------------------------------------------------------------- |
| `host-process`     | nothing — no boundary                       | `none`, and the Windows Job Object (scoping only)                   |
| `shared-kernel`    | a host-kernel exploit in an allowed syscall | podman/docker/bwrap/systemd                                         |
| `userspace-kernel` | a gVisor Sentry bug (`oci_runtime="runsc"`) | podman/podman-rootful/docker + runsc                                |
| `guest-kernel`     | a VMM/KVM bug                               | `apple`, podman/podman-rootful/docker + krun, macOS VM-mediated OCI |

`oci_runtime` applies to podman, podman-rootful and docker only; other
backends ignore it and say so.

A Windows Job Object is process-tree lifetime + resource scoping with **no**
filesystem or network boundary, so it is honestly `host-process`, never a
container — it satisfies no floor at `shared-kernel` or above.

## Remote and macOS runtimes

Only a local placement on a Linux host probes the runtime binary and
`/dev/kvm`. A remote placement (ssh, a provider sandbox) or a macOS host keeps
the runtime you requested, because the local machine cannot tell whether it
exists there. On a local Linux host, `oci_runtime = "krun"` needs `/dev/kvm`
to open read-write; otherwise it degrades and `thegn doctor` reports the
resulting isolation class. When an unprobed engine still rejects the runtime at
create, the failure names the runtime and the placement instead of a generic
container error.

## Agents dying on ssh disconnect

On the first connect to an ssh host, thegn checks `loginctl show-user $USER -p
Linger`. If systemd lingering is off, it shows a one-time notice, because
systemd may kill the host's processes (your agents) when the session ends, for
example when the laptop sleeps. Fix it on the host with
`sudo loginctl enable-linger $USER`. Hosts without systemd, or where the probe
fails or times out, show nothing and never block the connect.

## Isolation floor

`backend_chain` expresses a _preference_; the isolation floor is a _demand_.

```toml
[sandbox]
isolation_floor = "guest-kernel"   # off | shared-kernel | userspace-kernel | guest-kernel; unset = default
on_floor_miss   = "fail"           # degrade | fail; applies only to an explicit floor
```

With `[sandbox] enabled = true` and no explicit floor, the floor is
`shared-kernel` and a miss always refuses. `enabled = false`,
`backend = "none"`, and the run-on-host pin bypass only that default floor.
An explicit floor from any layer always wins, even over those settings. A
`backend_chain` that lists `host` is not a host opt-out.

The floor is compared over the **honest class** of what the launch actually
enters, after backend selection and any `oci_runtime` degrade — so a `krun` that
fell back to the daemon default counts as `shared-kernel`, and a macOS local OCI
container counts as `guest-kernel`. On a miss, `degrade` launches with the
worktree marked degraded and a warning; `fail` refuses to launch and names the
floor, available class, and how to satisfy it. The refusal names the opt-outs:
`isolation_floor = "off"`; with no explicit floor, `enabled = false`,
`backend = "none"`, or `run on host` also opts out; for an explicit floor,
`on_floor_miss = "degrade"` opts out of refusal.
`thegn doctor` prints the effective floor, miss policy, and source, for example
`floor         shared-kernel (on miss: fail; default)`, or the reason the
default floor was not applied. It also prints `containment` and `file access`
lines, including a line such as
`requested <scope> — NOT ENFORCED on <backend>: <note>` when file access is not
enforced. It prints separate `requested`, `resolved`, and `enforced`
isolation lines, and `thegn doctor --json` includes the same layers in an
`isolation` object. The floor also applies to standalone terminal tabs. If a
terminal requests a backend with no runtime, it is refused under the default
floor or an explicit `fail` floor with a sandbox-halt modal naming the requested
backend and available install/start fixes; an explicit floor with `degrade`
launches it labelled degraded. Explicit `host`/`none`/empty backend choices and
ssh/mosh terminals are unchanged. A managed provider
placement is out of scope (reported `provider-managed`, never counted as a
tier). A repo-root `.thegn.toml` may only **raise** the floor, never lower it.
Queue agents (merge and PR fixers, CI autofix, headless review and review
tasks) and issue-autopilot workers use one autonomous profile: sealed HOME,
network `none`, worktree-only writes, no user mounts/caches/devshell setup, and
fail-closed admission at least at `shared-kernel`. Their environment is a
small locale/terminal/PATH allowlist; HOME, XDG/DBus runtime locators,
SSH/GPG/keychain sockets, cloud/Docker/Kubernetes credential paths, proxy
tokens, Git global/system config and inherited `THEGN_*` values are absent.
Git is explicitly pointed at `/dev/null` global/system config with credential
helpers disabled. This is a hostile-input boundary: filenames, source, test or
CI output, PR text/reviews, and issue prompts are data, not trusted policy.
The checked-out worktree remains the only writable task surface; commit,
push, merge, and queue operations remain host-side guarded actions.

`agent_sandbox = false`, `[sandbox] isolation_floor = "off"`, or a deliberate
host choice is an explicit trusted-operator opt-out. It keeps the runner's
credential-free environment but loses the filesystem/network boundary and is
audited as a degraded path. A missing or unusable sandbox under the defaults is
held as infrastructure; it never silently falls back to the host. Interactive
panes are unchanged.

### Git write policy

`[sandbox.git] mode` describes what a sandboxed pane may write in the
repository's git directory: `read-only`, `commit-only` (the default: the
object store, the worktree's own metadata and the lane branch's ref directory
such as `refs/heads/tg/`, with `main`, tags, hooks and config kept
read-only), `push-lane` or `full`. `push_refs` and `deny_refs` take ref globs
with a trailing `/*` (one level) or `/**` (any depth); the rest of a glob
must be a valid git ref prefix (no spaces, `~^:?[\`, `@{`, or `.`-leading or
`.lock` components). A ref pattern without a wildcard also cannot end in `.`;
a wildcard may follow a component ending in `.`, as in
`refs/heads/release./*`. Otherwise `config validate` reports the glob. The merge target
and default branch are always denied, and a matching `deny_refs` entry is denied.
When the repository sets `core.ignorecase` (case-insensitive filesystems such as
default macOS APFS), those comparisons ignore ASCII case, since `MAIN` and
`main` are then the same ref file. `push_refs` keeps its exact matching rules. Only
`refs/heads/` branches are accepted back from a sandbox. Set it globally or per `[env.<name>.sandbox.git]`; a
repository's `.thegn.toml` cannot set it. `mode = "full"` still lets a sandbox
move refs.

In every mode, in the `mode = "full"` fallback (main checkout, top-level or
detached branch) and for remote placements, the git control files are read-only
inside the sandbox on bwrap, OCI and systemd: `hooks/`, `config`, `info/`, the
worktree's `.git` file, and its `commondir`, `gitdir` and `config.worktree`.
Where the shared git directory is otherwise writable (the `full` fallback and
remote placements), other worktrees' admin dirs (`worktrees/`) and submodule git
dirs (`modules/`) are read-only too, with only the current worktree's admin dir
writable. This protects the shared `<common>/worktrees` and `<common>/modules`
trees; the current linked worktree's own `<admin>/modules/` remains writable.
On systemd a repository outside `$HOME` gets a read-only git directory with
only the write policy's carve-outs writable. For profile `standard` and above, a local
worktree's `.claude/`, `.mcp.json`, `.envrc` and `.vscode/tasks.json`
are read-only too, because the host later runs them. A missing `.claude/` is
created empty and pinned. The `tasks.json` pin is
included only when `.vscode` is a real directory; it is omitted when `.vscode`
is a symlink, even if the target contains `tasks.json`. A symlinked entry whose
target is inside the worktree has its target pinned read-only on `standard`; a
target outside the worktree is only warned about. On `sealed` and `sealed-tunnel`
any symlinked entry makes the whole worktree read-only. The empty `.claude/`
placeholder is not removed afterwards; git ignores empty directories.
`standard` is an accident
guard, not a boundary against a hostile agent: fresh `.mcp.json`, `.envrc` and
`tasks.json` files the sandbox creates are not pinned, and Landlock-only cannot pin.

`objects/info/alternates` and `objects/info/http-alternates` are always
read-only inside the sandbox (created empty when missing), so a sandbox cannot
redirect object lookups to a planted directory. A repository whose object store
already borrows objects from elsewhere (a non-empty `alternates` file, a symlink
under `objects/`, or a `commondir` outside the common dir) is judged at launch:
`sealed` and `sealed-tunnel` refuse with "use a private copy", and other
profiles warn and launch.

Sandboxed and remote agents get no forge token by default: credentials stay
with thegn. With the default `credential = "none"`, `GH_TOKEN` and
`GITHUB_TOKEN` are not passed into sandboxes or provider provisioning even
though the default `[sandbox] env_passthrough` lists them (nor are
`GH_ENTERPRISE_TOKEN`, `GITHUB_ENTERPRISE_TOKEN`, `GITLAB_TOKEN`,
`GITLAB_ACCESS_TOKEN`, `OAUTH_TOKEN`, `CI_JOB_TOKEN` (glab's GitLab CI
auto-login credential) and `GL_TOKEN`), and provisioning does not install a
git token credential helper. Only `mode = "full"` with
`credential = "repo-token"` or `"user-token"` passes the host token through.
`ANTHROPIC_API_KEY` and other agent credentials are unaffected.
`credential = "deploy-key"` with `deploy_key = "~/.ssh/deploy"` (local
placements only) binds that key read-only into the sandbox and sets
`GIT_SSH_COMMAND` to use it; the key must be a regular file you own that is
not group or world readable, otherwise the sandbox gets no credential and a
warning is logged. A `GIT_SSH_COMMAND` you pass through wins. `github-app`
is not implemented yet. Only
environment variables are filtered: a `gh` or `glab` config (with its stored
token) that reaches the sandbox through `[sandbox.home]` dotfiles is not.
