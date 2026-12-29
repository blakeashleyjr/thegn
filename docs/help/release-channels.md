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
every gated feature.

## Which channel an instance runs in

The channel follows the installed instance: the stable instance runs stable
and the dev instance runs dev. To keep a dev instance beside your stable one,
see [[two-instances]]. To opt one instance into the other channel, set the
root key in that instance's own `config.toml` and restart it:

```toml
channel = "dev"
```

The key is read only from that file. Profile overlays, `--config`, `--set` and
a repo's `.thegn.toml` do not change the channel.

An installed instance ignores a `THEGN_CHANNEL` that disagrees with it, logs a
warning and shows a note in `thegn doctor`. A variable inherited from a dev
pane therefore never turns on experimental features over your stable data.
The warning also appears when the variable matches the instance's default but
its `config.toml` selects the other channel. Each instance reads only its own
`config.toml`, so another instance's config directory never changes it, and a
dev build on your stable data still runs stable unless that file opts in.
`THEGN_CHANNEL` still picks the channel for a throwaway instance (an
`XDG_STATE_HOME` that is neither the stable nor the dev state directory). On
Windows installed instances are not recognised, so `THEGN_CHANNEL` always
applies.

## What is dev-only

If you read about one of these elsewhere in this help and cannot find it,
this is why:

| Feature | Covers                                                  | Config   |
| ------- | ------------------------------------------------------- | -------- |
| `lead`  | the Lead meta agent: a hosted agent CLI in a global tab | `[lead]` |

On stable the Lead runs as a preview once the in-app setup (`Alt i`) writes
`[lead] preview = true`; `thegn lead pause|resume|status` are never refused.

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

Remote offload (`remote`, `providers`, `placement`) graduated and is available
on stable: Sprites and Vercel environments, SSH/mosh remotes, Kubernetes and
other `[env.*]` placements, `[host.*]`, and `[placement]` all load on the
stable channel. The remote offload surface remains a **preview** while
the paid live run of Sprites and Vercel against a stable binary is pending;
Kubernetes and other providers still have no recorded live verification. If a
worktree's `[sandbox] default_env` names an env that is missing, its pane halts
by default with a hint; `failover = "ask"` prompts instead.
`failover = "auto"` halts too: it never falls back to the host.

Cloud workers remain experimental and require the dev channel; stable
clamps agent-only environments until the Claude Cloud worker adapter and two
green live release proofs on different days are recorded. These environments
have no shell transport and are not listed by `thegn fleet`; see
[[configuration]] for `[workers]` routing settings.

Issue trackers including Linear, Jira, Kaneo, and GitHub are available in both
channels. GitHub PR viewing is also stable. See [[review-a-pr]].

## Remote offload preview

Remote offload is enabled on the stable channel (the `remote`, `providers` and
`placement` features read "enabled" in `thegn doctor`), and remains a preview
while the paid Sprites and Vercel live run on a stable binary is pending:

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
fleet` (list, cost, inspect) cover Sprites and Vercel only on stable. The paid
Sprites and Vercel stable-binary live run is pending; Kubernetes, stable-channel
direct iroh (`serve --iroh-direct`, `pair direct`) and the Fly / Hetzner /
Machine0 / Daytona providers also have no recorded live verification yet.
Relay mode (`serve --iroh-relay`) requires the dev channel until M-POL-15
graduates it. See [[known-limitations]].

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
[[sandboxing]] backends, issue trackers, plugin app tabs, and stable [[cli]]
verbs are available in the stable channel. Remote offload commands are
available there as a preview; see the verification status above.

## How the gate behaves

Enforcement happens at the edges, never by compiling code out:

- Config toggles for a disallowed feature are **neutralised at load**, so
  a stray dev-only provider block in a stable run is inert rather than an
  error; stable placement settings remain active.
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
  the current one is created from `--from` with `git switch -c`. Reusing the
  current branch requires `--from` to resolve to its current commit.
- `--date YYYY-MM-DD` overrides today's date in the changelog heading.
- `--lock-from <path>` takes `Cargo.lock` from another worktree (a directory or
  a lock file) before bumping.
- `--dry-run` shows the files that would change and writes nothing (it also
  works with `--from <ref>`: the files are read from that ref). `--json`
  prints the result as one JSON object.
- Every rewrite is computed and staged beside the originals before anything
  changes. A refusal or staging error leaves your branch and files untouched,
  including when `--from` points at another commit.
- After staging succeeds, the release branch is created and the files are
  replaced in order. If a replacement fails, the error names the branch, the
  file that could not be replaced, and any files already replaced; inspect the
  worktree before continuing because a late replacement failure can leave a
  partial bump.

Running it twice refuses: the changelog already has the new version's heading.
