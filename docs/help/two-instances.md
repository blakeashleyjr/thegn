---
id: two-instances
title: Running two instances
order: 51
---

# Running two instances

You can run a **stable** thegn for your daily work and a **dev** thegn built
from a checkout, side by side, as one user on one machine. The dev instance
can be rebuilt and restarted freely without touching the stable one.

| Item        | stable                                            | dev                                                                             |
| ----------- | ------------------------------------------------- | ------------------------------------------------------------------------------- |
| Binary      | `~/.local/lib/thegn/thegn` (`just update stable`) | `~/.thegn-devel/bin/thegn` (`just live`) or `target/debug/thegn` (`just devel`) |
| Launch      | `thegn` or the app launcher                       | `thegn-dev` or `just live` or `just devel`                                      |
| Config dir  | `~/.config/thegn`                                 | `~/.config/thegn-dev` (`THEGN_CONFIG_DIR`)                                      |
| State       | the default state dir                             | `~/.thegn-devel/state` (`XDG_STATE_HOME`)                                       |
| Runtime     | the login runtime dir (not overridden)            | the login runtime dir (not overridden)                                          |
| `THEGN_DIR` | `~/.thegn`                                        | `~/.thegn-devel/home`                                                           |
| Channel     | stable, unless `channel` is set in its config     | dev (`THEGN_CHANNEL=dev`)                                                       |

Each instance has its own daemon, database, worktrees and config.

`thegn` on `PATH` always means stable. `thegn-dev` (short form `tg-dev`) means
the dev instance, with or without a command: `thegn-dev`, `thegn-dev doctor`.

The instance selector also sets `THEGN_STATE_DIR` to the instance's state root.
It outranks `XDG_STATE_HOME`, so a shell that re-exports `XDG_STATE_HOME` cannot point the dev instance at the stable database or crash directory.
The dev instance also sets `THEGN_CACHE_DIR` and `THEGN_DATA_DIR` under `~/.thegn-devel`, which outrank `XDG_CACHE_HOME` and `XDG_DATA_HOME` for thegn's own cache and data.

`just start` and `just start-dev` remain throwaway instances with their own state but the shared config. `just start` has its own home, config and state under `~/.thegn-<name>` and never reads the stable config.

## Set it up

1. Run `just live`. It builds if the source changed, installs the binary to
   `~/.thegn-devel/bin/thegn`, writes the `thegn-dev` and `tg-dev` launchers to
   `~/.local/bin` (a file there that it did not write is kept) and starts the
   dev instance. On the first launch, with no
   `~/.config/thegn-dev/overlay.toml`, it writes that overlay once with the dev
   serve and model-proxy ports only. Everything else comes from the shared
   `~/.config/thegn/config.toml`. It never overwrites an existing overlay.
2. `just live-plan` shows what `just live` would do without building or
   starting anything.
3. The dev daemon is kept across `just live` by default. Pass
   `--restart-daemon` to end the running dev daemon and start a fresh one
   (this ends only the dev instance's daemon, never stable's).
4. Pass `--here` to build and run from the current checkout or worktree rather
   than the default source.
5. Register the thegn repo in the dev instance only, so you edit thegn from
   there.

`just live` never touches the stable installation. Its old flags
`--relink-launchers`, `--install-dir`, `--yes` and `--no-scope` are refused with
a message pointing at `just update stable`: stable is the binary at
`~/.local/lib/thegn/thegn`, installed from a verified release.

## Debug builds

A debug build (`target/debug/thegn`) refuses to open an installed instance's
state: it exits with an error and writes nothing. The installers mark those
state roots with a `thegn.instance` file beside the `thegn` directory:
`just live` and `just update dev` mark dev, `just update stable` and the Home
Manager module mark stable. Do not delete the file.

- `thegn-debug`, in the repo's dev shell, runs the checkout's debug build with
  throwaway state and config under `target/thegn-debug`. `just run` and
  `just host` do the same.
- `just devel` runs the debug build with the dev config but its own state,
  `~/.thegn-devel-debug`.

## Updating an instance

`just update stable` and `just update dev` replace the binary, then restart that
instance's daemon: a newer database schema refuses to migrate while a process
still uses the old one (`refusing database schema migration ... another thegn
process is still using the old schema`). The command asks first ("This closes N
open panes"); `--yes` skips the question and `--no-launch` skips reopening
thegn. Run non-interactively without `--yes` it restarts nothing and prints the
commands. Re-running it also repairs an instance whose daemon still runs a
replaced binary, and `just update` (status) lists such daemons. Only processes of
that instance (same state dir and binary) are stopped. See `docs/just-recipes.md`.

Release archives that pass checksum and, unless `--no-attest` is used,
provenance verification are cached in
`~/.cache/thegn/update-artifacts` by release tag and SHA-256. Updating stable
and dev to the same release reuses the cached archive. If a download fails, save
the complete archive and its `.sha256` sidecar, then pass the archive path with
`--from-file` to `just update stable TAG` or `just update dev release=TAG`.
Downloads use a per-read timeout, so a transfer can continue beyond 600 seconds
while it makes progress, and report the bytes received when they fail.

## Launching the dev instance from a desktop entry

`just devel-desktop` prints a `.desktop` entry to stdout and writes nothing. Install it yourself:

```
just devel-desktop > ~/.local/share/applications/thegn-dev.desktop
```

The entry and `just devel` both go through `scripts/devel-launch.sh`, the single
source of the dev environment. The entry runs `~/.thegn-devel/bin/thegn`.

The dev instance does **not** override `XDG_RUNTIME_DIR`: sandbox masks follow the runtime directory in the
environment, so a private one would leave the dev daemon's socket unmasked or
hide the stable one. The dev daemon's socket lives under the login runtime dir,
`/run/user/<uid>/thegn/<hash of the dev state dir>/daemon.sock`, beside the
stable one, and both instances mask it. `~/.thegn-devel/run` remains only the
launcher's pidfile dir. Because the runtime dir is the login one, rootless
podman shares the login runroot, as it does for the stable instance.

The launcher also puts the dev binary's directory (`~/.thegn-devel/bin`) first
on `PATH` for the dev TUI, the dev daemon and `--print-env`, so a pane in the dev
instance finds the dev `thegn`. `thegn` remains the stable command outside the
dev instance; use `thegn-dev` there. Login files can reset `PATH` and
`XDG_STATE_HOME`, so launched panes receive the selected instance's cleaned
environment and a local shell restores it after its rc files run. Remote and
sandboxed launchers receive the cleaned environment without instance paths.
`thegn doctor` names a remaining mismatch ("`thegn` on PATH is X, not this binary
(Y)") and a pane that belongs to the other instance.
Local `thegn api call` commands also verify the daemon's channel before making
the request, and include the daemon's channel and state-scope identity in their
JSON reply.

The live scripts and the first-run net trace no longer override
`XDG_RUNTIME_DIR` either. Daemon sockets are hashed per state dir, so a fresh
state dir cannot collide with the real daemon. The e2e prelude and `demo.sh`
keep their override, with a comment saying why it is safe.

The launcher also scrubs pane identity from its environment before it execs the
dev binary, so a dev instance started from inside a thegn pane does not inherit
that pane's session. It removes `THEGN_SESSION_ID`, `THEGN_CONTROL_SOCKET`,
`THEGN_WORKTREE`, `THEGN_BRANCH`, `THEGN_WORKSPACE`, `THEGN_REPO_ROOT`,
`THEGN_SANDBOX`, `THEGN_SANDBOX_NETWORK`, `THEGN_SANDBOX_ENABLED`,
`THEGN_FORKED_FROM`, `THEGN_FORK_SCROLLBACK`, `THEGN_ROUTE_TOKEN`,
`THEGN_ROUTE_ORIGIN`, `THEGN_PROMPT`, `THEGN_EVENT` and `THEGN_BIN`;
`just devel-env` prints `unset` lines for them.

`scripts/devel-launch.sh --daemon` starts the dev daemon detached from that
scrubbed environment. It replaces the hand-run `setsid nohup <bin> daemon`.

## Splitting one instance into two

To move projects you already have into the dev instance, give the dev instance
a copy of the stable database, then remove from each copy the projects that
belong to the other. `thegn repo forget` does the removal. It deletes database
rows only: files on disk, git worktrees and branches are never touched.

1. Quit both instances and stop their daemons (`thegn daemon stop`, and
   `thegn-dev daemon stop`). `repo forget` refuses while the instance
   it targets is running, because a running instance would write the rows back.
2. With `thegn-dev`, seed the dev instance's empty state dir from the stable
   database and keep only the projects it owns. `--copy-from` replaces the old
   `sqlite3 .backup` step: it copies through SQLite's own backup (verified),
   then forgets. It refuses when the dev instance already has a `thegn.db`,
   when the schema versions differ, or when source and destination are the same
   file, and it never writes the source. Run it once without `--apply` to see
   what would go:

   ```
   thegn-dev repo forget --copy-from ~/.local/state/thegn/thegn.db --keep ~/code/thegn
   thegn-dev repo forget --copy-from ~/.local/state/thegn/thegn.db --keep ~/code/thegn --apply
   ```

3. (Already done by step 2.)

4. In a plain shell (the stable instance), forget those same projects:

   ```
   thegn repo forget ~/code/thegn
   thegn repo forget ~/code/thegn --apply
   ```

The dry run lists every project it would forget and keep, with what goes for
each: worktree rows, tab groups, pins, queue entries and similar. `--apply`
first writes a backup to `forget-backup-<UTC time>/thegn.db` in the state dir
(owner-private `0600` file inside a `0700` directory) and prints its path; copy
it back over `thegn.db` (instance stopped) to undo.
Unfinished agent dispatches and autopilot runs are marked abandoned or stopped
rather than deleted, so their history stays. Repo trust decisions are kept, so
they follow the repo to whichever instance opens it. A `--keep` path that
matches no registered project is refused, because it would forget everything.
`--json` prints `{ "applied", "backup", "forgotten", "kept" }`.

## Worktrees and branches

Both instances may open the same repo. Each worktree records the instance that
created it, in the worktree's Git admin directory, and an instance leaves the
other's alone:

- `thegn wt prune` skips it and reports `owned by dev (state ...)`.
- `wt rm`, the sidebar's delete and merge-queue cleanup refuse it. Its branch is
  kept too.
- Discovery does not add it to the sidebar, and `wt reopen` refuses it.

Profiles have their own database, so each profile counts as its own instance.
A worktree with no recorded owner (made by plain Git, or by an older thegn)
behaves as before. Record owners for existing worktrees once per instance:

```
thegn wt claim            # every unowned local worktree in this instance's database
thegn wt claim <path>...  # these worktrees, even when another instance owns them
```

If both databases list the same worktree, the first instance to run `wt claim`
gets it. Use `wt claim <path>` in the other instance to hand it over, and after
moving an instance's state directory, which is what identifies the owner.

The instances must not share a worktree store. The dev instance refuses to load
a config whose `worktrees_dir` is stable's (from `~/.config/thegn/config.toml`,
or `~/.thegn/worktrees` when unset); any other instance refuses dev's default
store. Remove `worktrees_dir` from the dev config to use `THEGN_DIR/worktrees`.
Seeding the dev config leaves out stable's `worktrees_dir` and `branch_prefix`.
With `THEGN_CHANNEL=dev`, `branch_prefix` defaults to `tgd/` instead of `tg/`,
and `sandbox.git.push_refs` also allows `refs/heads/tgd/*`.

## Config and secrets

The dev instance reads the shared `~/.config/thegn/config.toml` as its base and
layers `~/.config/thegn-dev/overlay.toml` over it. The launcher writes the
`[serve]` and `[model_proxy]` ports and, on migration, `worktrees_dir`. You can
add any other key: every key in the overlay wins over the shared file. Theme
and keybindings are workspace keys and come from the shared file.

Writes made from the dev instance (`config set`, the env wizard, onboarding)
go to the overlay, never to the shared file, so they stay dev-only.
`thegn config explain` and the theme loader follow the same rule. Once
`overlay.toml` exists, a `config.toml` in the dev config dir is not read.

If an older dev `config.toml` exists, the first `just live` or `just devel`
migrates it: the file is kept as `config.toml.pre-overlay`, the new overlay
carries `[serve] bind`, `[model_proxy] listen` and any top-level
`worktrees_dir` from it, and the launcher prints every other key it dropped,
marking those whose value differs from the shared config.

The keyring service follows the instance, not the channel: an instance whose
`THEGN_CONFIG_DIR` is not the shared config dir (the dev instance) stores
secrets under `thegn-dev`; the default instance uses `thegn`, even when it is
opened with `THEGN_CHANNEL=dev`. A dev secret write never touches a stable
entry, and secrets you want in dev must be stored again there.

## What is shared

These are not separated, and you should know it:

- The systemd user slice `thegn.slice` has one CPU and memory cap. The last
  instance to write it wins.
- The workspace config `~/.config/thegn/config.toml` is read by both instances,
  so a key added there reaches dev without a copy. See "Config and secrets"
  above.
- `thegn serve` (127.0.0.1:5380) and the model proxy (127.0.0.1:8383) use fixed
  default ports when enabled. Only one instance can bind each. The dev
  instance's own live in `~/.config/thegn-dev/overlay.toml`:
  `[serve] bind = "127.0.0.1:5381"` and `[model_proxy] listen = "127.0.0.1:8384"`
  (the first launch writes this for you).
- A repo's `.thegn.toml` overlay is read by whichever instance opens the repo.

## Which instance is this?

The masthead shows the instance after the brand. When `THEGN_CONFIG_DIR` moves
the config dir away from `<XDG_CONFIG_HOME>/thegn`, it shows `[<basename of the
config dir>]`, so the dev instance shows `[thegn-dev]`. Nothing shows for the
default instance, under the e2e freeze or in tests.

`thegn doctor` prints an instance block: run it in a pane to see the
binary, config dir, state dir, `THEGN_DIR`, channel and daemon socket that pane belongs to.
The block also prints the runtime dir, the sandbox controller id (sandboxes this
instance created carry it), the addresses `thegn serve` and the model proxy
would bind, what is shared with other instances (the `thegn.slice` cap and the
keyring service), a "runtime exposure" row, a "share teardowns pending" row
(both read-only), and a note when `WAYLAND_DISPLAY` is relative and not under
`XDG_RUNTIME_DIR`, which breaks `wl-copy` and `wl-paste`; start the instance
with `just devel`.

## CLI calls across instances

From a dev pane, run `thegn --instance stable api call issues.list` to use the
stable config and daemon. Put `--instance` before other arguments.
`thegn instance env stable --unset` prints the environment cleanup and exports
for scripts. For hooks, `thegn instance exec stable -- git push` runs the
command directly and keeps the clean environment scoped to it.

For the dev instance, run `thegn-dev` from any shell. `just devel-env` prints the
dev instance's `export` lines for scripts and changes nothing; it sets
`THEGN_BIN` to the dev binary and leaves `PATH` alone. See also
[[release-channels]] and [[upgrading-and-uninstalling]].
