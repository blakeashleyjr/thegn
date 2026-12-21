---
id: sandbox-profiles
title: Worktree isolation profiles
parent: sandboxing
actions: [sandbox-profile, zone-assign]
---

# Worktree isolation profiles

`standard` is an accident guard. It hides well-known credential files and the
repositories beside the worktree, but it is not a boundary against a hostile
agent: the rest of home is readable, network is direct by default, and the
kernel is shared. Atuin history remains writable, while its key, session, and
metadata database are hidden so sync credentials stay with the host.
`sealed` is the hardened tier. See [[sandbox-security-model]] for the full
posture.

Each worktree can inherit the configured profile or pin an override. The default
is **standard**. A pin applies to new panes, agents, and queue or pipeline runs
for that worktree. Open panes keep their current profile until restarted.

| Profile    | What it means                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `standard` | Files outside the worktree are read-only. Well-known credential files (`~/.ssh` private keys, cloud CLI logins, the `gh` token, `~/.gnupg`, `~/.keychain`, and similar) and the repositories beside the worktree are hidden; the rest of home, including the agent's own login and active thegn and Claude profiles, stays readable. Other thegn and Claude profiles are hidden. Agent settings in `~/.claude` and `~/.codex` are read-only; only their runtime state is writable. Network and VPN attachments work. The root is read-only, new privileges are blocked (not on Apple `container`), and the process limit is 512 on podman, docker and systemd only. Agent hooks, settings, commands and plugins are read-only, so an agent cannot edit its own hooks or settings from a sandbox (edit them from a host shell). Runtime capabilities remain at their defaults. |
| `sealed`   | Home is replaced by a private empty home with a small shell/git config allowlist. Credentials, `~/.ssh`, agent logins, and thegn state are hidden. There is no network or VPN attachment and every Linux capability is dropped. The root is read-only, new privileges are blocked (not on Apple `container`), and the process limit is 256 on podman, docker and systemd only. Local tools work; package caches are the host's own, shared read-only (hook and compiler caches are private to the sandbox); API-backed agent CLIs and `git fetch`/`push` do not. SSH needs a remote container runtime; SSH without one, provider environments, `backend = "none"`, and run-on-host are refused. A launch that cannot be sealed is refused.                                                                                                                                    |

The sealed profile requests these restrictions from Linux bwrap, Podman, and
Docker. Runtime effects have not yet been attested for these backends; the
Linux bwrap audit runs in `security-e2e`. See [[sandbox-backends]].

In the Alt+w new-worktree wizard, focus **Isolation** and cycle between
standard and sealed. The wizard explains the selected profile. Headless
creation can use `thegn wt new --isolation standard` or `--isolation sealed`.

Use `thegn sandbox profile show`, `set <standard|sealed>`, or `clear` to inspect,
change, or remove a worktree override. The command defaults to the current
worktree; use `--worktree <path>` for another one. The command palette action
**Isolation profile for this worktree…** (`sandbox-profile`) opens the same
choice menu.

A `sealed` worktree on a host-backed container does not receive host `$HOME`
personal layers. The `[sandbox.home]` atuin key and session and the dotfiles are
not copied into the container, and thegn logs one warning per provisioning run
when it drops them.

Remote sandboxes never receive Atuin history databases. On Atuin versions whose
login state is not represented by the copied key and session files, run
`atuin login` inside a trusted remote environment before using sync there.

A local sealed pane has a private writable Atuin store under thegn state for
that worktree. Automatic sync is disabled, and host history is not mounted.

Compose-backed sandboxes refuse launch when the selected profile or sandbox
settings require controls Compose does not apply, including capability changes,
port mappings, GPU access, or `[sandbox] volumes`. Compose remains an explicit
lower-trust option only when the resolved spec requests none of those controls.

A sealed container provisioned by an older thegn is scrubbed once on its next
open: the stale atuin key and session, and any carried dotfile that still
matches the host file, are removed. A mount point or a symlink target is never
touched, and a failed scrub is retried on the next open.

Profile precedence is worktree pin, `[env.<name>]` sandbox profile, repository
and workspace configuration, global `[sandbox] profile`, then the built-in
standard default. A repository `.thegn.toml` can only tighten its profile; a
worktree pin is user-owned and takes precedence. Zone floors can raise the
effective profile for locally resolved launches.

## Zones

A zone groups workspaces under one egress ceiling, sandbox floor and credential
sub-vault. Zones only tighten: egress is intersected down and the sandbox floor
only rises. On launch paths that apply the zone clamp and use a backend that
supports its deny-all policy, if none of a member's allowed rules is covered by
the zone ceiling, the effective policy blocks all egress (`*`) instead of
leaving an unrestricted allow list. `thegn env provision` does not currently
apply the zone clamp. Create zones with `thegn zone create <name>`. When any
zone is configured and thegn cannot read a worktree's zone membership from its
state database, the launch is refused rather than run without the zone's
limits; without `[zone.*]` policy, membership does not affect launch.
`thegn doctor` checks the database.

The command palette action **Assign workspace to zone…** (`zone-assign`) lists
the zones for the active repository workspace. The current zone is marked
`current`, and `(none)` appears only when the workspace is already in a zone.
The picker shows at most 20 zones; for the rest, use `thegn zone assign`.

Joining a zone from no zone can only narrow, so the confirm reads "Zone `<z>`'s
egress ceiling, sandbox floor and credential sub-vault apply to new panes" and
defaults to **confirm**. Removing a workspace from its zone, or moving it to
another zone, may widen what new panes get. That confirm names the zone whose
ceilings are removed or replaced, and its cursor starts on **cancel**, so Enter
alone changes nothing. Picking the zone the workspace is already in only shows
`already in zone <z>`.

The change applies to new panes; open panes keep their current limits until
restarted. A zone deleted after the picker opened is refused with
`zone <z> no longer exists`. The home directory and plain-folder workspaces
cannot join a zone. The CLI equivalent is `thegn zone assign <zone> [<repo>]`,
with `none` to unassign.

Standalone terminal tabs and the global `[sandbox] profile` setting are not
worktree-scoped. The pin is stored in local thegn state, so it is not a security
boundary against someone who can already edit that state. See [[sandboxing]] for
the sandbox backends and containment details.
