---
id: release-channels
title: Release channels
order: 14
---

# Release channels

thegn ships as one binary that runs in one of two **channels**. The
channel decides which subsystems are live — not which code was compiled,
so nothing is missing, it is simply inert and hidden.

- **stable** — the regular alpha shell. The default.
- **dev** — everything, including the experimental subsystems below.

`thegn doctor` prints the channel you are running in and the state of
every gated feature. Set `THEGN_CHANNEL=dev` to switch for one run.
To keep a dev instance beside your stable one, see [[two-instances]].

## What is dev-only

If you read about one of these elsewhere in this help and cannot find it,
this is why:

| Feature   | Covers                                                                         | Config     |
| --------- | ------------------------------------------------------------------------------ | ---------- |
| `lead`    | the Lead meta agent: a hosted agent CLI in a global tab                        | `[lead]`   |

Voice dictation (`[voice]`, [[voice]]) graduated and is **stable**: it is
never clamped, and stays off until you set `[voice] enabled = true` (or run
`thegn voice setup`). Whether a binary can record also depends on the build:
see [[voice]] for which release builds include native dictation.

### Sandbox and remote programme features (not yet implemented)

These nine features are reserved for the sandbox and remote programme. They
are experimental, so they are dev-only, and each one reads "experimental, not
yet implemented" in `thegn doctor` until the work that owns it lands. No config
key turns them on yet; listing them now keeps the feature set stable while the
programme is built.

| Feature            | Covers                                                                   | Config              |
| ------------------ | ------------------------------------------------------------------------ | ------------------- |
| `sandbox_backends` | config-defined, shipped and recipe sandbox backends; live fork           | not yet implemented |
| `linux_confine`    | the Landlock + seccomp confinement helper on bwrap, systemd and Landlock | not yet implemented |
| `egress_proxy`     | `network = "allowlist"`, presets, approvals, brokering, external proxies | not yet implemented |
| `seatbelt`         | the macOS Seatbelt backend                                               | not yet implemented |
| `win_isolation`    | the Windows MXC isolation backend                                        | not yet implemented |
| `plugin_backends`  | sandbox backends supplied by plugins                                     | not yet implemented |
| `agent_presets`    | per-agent presets applied at launch                                      | not yet implemented |
| `private_copy`     | private-copy workspaces (`workspace.mode = "private-copy"`)              | not yet implemented |
| `escalation`       | in-pane escalation requests                                              | not yet implemented |

Remote offload (`remote`, `providers`, `placement`) graduated and is
**stable**: Sprites and Vercel environments, SSH/mosh remotes, Kubernetes and
other `[env.*]` placements, `[host.*]`, and `[placement]` all load on the
stable channel. If a worktree's `[sandbox] default_env` names an env that is
missing, its pane halts by default with a hint; `failover = "ask"` prompts
instead. With `failover = "auto"`, the pane falls back to the host.

Issue trackers including Linear, Jira, Kaneo, and GitHub are available in both
channels. GitHub PR viewing is also stable. See [[review-a-pr]].

## Remote offload is stable

Remote offload ships on the stable channel (the `remote`, `providers` and
`placement` features all read "enabled" in `thegn doctor`):

- Sprites environments (`provider = "sprites"`, see [[environments]]) and
  Vercel Sandbox environments (`provider = "vercel"`, see [[vercel-sandbox]]):
  interactive worktrees, `thegn env` verbs, and `thegn job run` with a Sprites
  or Vercel runner.
- SSH/mosh remote workspaces (`[sandbox.remote]`, `[env.*] placement = "ssh"`)
  and client/server mode: `thegn serve`, `attach`, `pair`, `session` and
  `events` (see [[daemon-and-sessions]] and [[mobile-access]]).
- Host placement (`[placement]`, `thegn host`, `thegn placement`).

The panel's system → environments and hosts sections are shown on both
channels. Real caveats remain: the **New environment…** wizard and `thegn
fleet` (list, cost, inspect) cover Sprites and Vercel only on stable, and
Kubernetes, direct iroh and the Fly / Hetzner / Machine0 / Daytona providers
have no recorded live verification yet (see [[known-limitations]]).

## Stable features that start off or are easy to miss

Plugin app tabs are part of the stable channel; they are listed here because
they look like the dev-only features above.

| Feature       | Covers                   | Config                                                |
| ------------- | ------------------------ | ----------------------------------------------------- |
| `plugin_apps` | resident plugin app tabs | `[apps]` (`default_tab`, `tab_order`), plugin app ids |

Plugin processes run in the plugin sandbox (bwrap on Linux, `sandbox-exec` on macOS) unless marked `trusted_native`. A plugin whose capabilities the sandbox cannot enforce is refused. See [[plugins]] and [[sandboxing]].

## What stable guarantees

Everything else. The AI-free terminal shell — git, panes, the [[sidebar]], the
[[panel]], [[daemon-and-sessions]], the merge queue and `land`/`integrate`, the
[[sandboxing]] backends, issue trackers, plugin app tabs, and every [[cli]]
verb, remote offload included (Sprites and Vercel environments,
`thegn host`, `thegn placement`, `thegn fleet`, `thegn job run`) — is stable
and is never channel-gated.

## How the gate behaves

Enforcement happens at the edges, never by compiling code out:

- Config toggles for a disallowed feature are **neutralised at load**, so
  a stray `[placement]` block in a stable run is inert rather
  than an error.
- Dev-only verbs and UI surfaces are hidden. Tracker commands remain available
  in both channels when an issue provider is configured.

That means switching channels needs no reinstall and no config
migration — the same config file behaves correctly in both.

See [[configuration]] for the config layers these keys live in.

## Preparing a release

`thegn release prepare --bump <alpha|beta|rc|patch>` does the version bump for
a release in the current worktree, which must be clean. It rewrites four
files: the `[workspace.package]` version in `Cargo.toml`, every workspace entry
in `Cargo.lock`, the status line in `README.md`, and `CHANGELOG.md` (the
`[Unreleased]` body becomes the new dated release section, a fresh empty
`[Unreleased]` goes on top, and the compare links are updated). It does not
commit, tag or push; review the diff and commit it yourself.

- `alpha` takes `-alpha.N` to `-alpha.N+1`. `beta` and `rc` move to the next
  channel (`-beta.1`, `-rc.1`) or count up within it, and refuse to go
  backwards. `patch` turns a pre-release into its stable version, or a stable
  version into the next patch.
- `--from <ref>` (default `HEAD`) and `--branch <name>` (default
  `tg/release-<new version>`) pick where the work happens; a branch other than
  the current one is created from `--from` with `git switch -c`.
- `--date YYYY-MM-DD` overrides today's date in the changelog heading.
- `--lock-from <path>` takes `Cargo.lock` from another worktree (a directory or
  a lock file) before bumping.
- `--dry-run` shows the files that would change and writes nothing (it also
  works with `--from <ref>`: the files are read from that ref). `--json`
  prints the result as one JSON object.
- Every rewrite is computed before anything changes, so a refusal (already
  bumped, a missing marker) leaves your branch and files untouched.

Running it twice refuses: the changelog already has the new version's heading.

## The release train

`thegn release cut --bump alpha [--from main] [--merge REF]... [--notes FILE]`
builds the integration branch (`tg/release-<version>` unless `--branch`) from
`--from`, merges each `--merge` line in order, applies the same rewrites as
`release prepare`, splices `--notes` into the new changelog section when it has
no entries, and commits `chore(release): <version>`. It never tags or pushes.
A merge conflict aborts the merge and removes the half-cut branch.

`thegn release train --bump alpha [--from main] [--merge REF]... [--notes FILE]
[--gate HOST] [--publish] [--tap] [--dry-run]` runs the whole release as
stages: cut, bump, changelog, gate, land, push, tag, build-admission, notes,
publish, verify, tap. Progress is saved after every stage, so if the command
stops (or is killed) `thegn release train --resume [TAG]` continues at the
first unfinished stage. Each stage checks git before acting, so finished work
is never redone.

- **Gate.** The train never gates locally. Run the gate on the build host
  against the tree hash the train prints, then record it with
  `--resume TAG --gate-passed <TREE>`. A tree that does not match the branch is
  refused.
- **Land** fast-forwards `main` to the release branch by compare-and-swap,
  only if the gate passed on the branch's current tree and neither `main` nor
  the branch moved since. Anything else is refused (re-cut or re-gate).
- **Push** runs with every `THEGN_*` variable removed from the environment, so
  pre-push hooks see your stable setup and not a dev instance's overrides. It
  sets an SSH keepalive for long remote hooks, and `--push-hooks-path DIR`
  points `core.hooksPath` at your relay hooks.
- **Tag** creates and pushes an annotated `v<version>` tag. If the tag already
  exists at a different commit, the train stops. It never moves, deletes or
  force-pushes a tag.
- Only alpha tags are allowed unless `--tag-pattern REGEX` allows others.
- Network errors (timeouts, EOF, TLS, "unable to access", connection resets)
  are retried with capped backoff. Any other failure stops at once.
- **Notes** writes the merged changelog sections since the last tagged release,
  grouped by category, next to the state file.
- Build-admission, publish and verify run only with `--publish`; tap runs only
  with `--tap`. Without those flags these stages are skipped. They are not
  automated yet: with the flag set, the train stops at that stage and you
  finish it by hand (see `RELEASING.md`).

`thegn release status [TAG] [--json]` prints the last finished stage and the
next action for a train (the newest one if you leave out the tag). `--json`
prints a stable object with the keys `tag`, `version`, `branch`, `target`,
`stage`, `next`, `next_action`, `completed`, `tree`, `main_at_cut`,
`branch_sha`, `gate`, `publish`, `tap` and `schema`. The state lives in
`$XDG_STATE_HOME/thegn/release-train/<tag>.json`.
