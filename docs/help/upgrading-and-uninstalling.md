---
id: upgrading-and-uninstalling
title: Upgrading and uninstalling
order: 41
---

# Upgrading and uninstalling

This page covers how to install, upgrade and remove thegn for each channel:
Homebrew (macOS), the Linux release archive, Nix, and a source checkout. Your
configuration, state database, and worktrees are kept when you upgrade or
uninstall the binary.

## Install

Pick one channel. Only `git` is required at runtime. The default sandbox needs
a backend: on Linux, `bwrap`, podman or docker; on macOS, Apple `container`
(Apple silicon with macOS 26 or later), podman with a running machine, or
Docker Desktop. For Apple `container`, run
`brew install container && container system start`; for podman, run
`brew install podman && podman machine init && podman machine start`; after
installing Docker Desktop, open it. Without a backend the default
`shared-kernel` floor refuses launches. To deliberately
run without a sandbox, set `[sandbox] enabled = false` or select
`[sandbox] backend = "none"`. See [[sandboxing]] and [[getting-started]].

- **macOS (Apple silicon):** `brew install blakeashleyjr/thegn/thegn`.
  Homebrew installs `thegn`, `thegn-musl`, and `tg` (a symlink to `thegn`) in
  its `bin` directory. `thegn-musl` is the executable Linux x86_64 musl
  resident bridge helper for supported remote sandboxes such as Sprites; it
  cannot run on macOS itself. Vercel uses `vercel-exec` instead of a resident
  bridge.
- **Linux x86_64 release archive:** download the GNU or musl archive, verify it,
  and put `thegn` and `thegn-musl` together on your `PATH`. The commands are
  under **Release archive** below. Use the musl archive on older
  distributions.
- **Nix:** `nix profile install github:blakeashleyjr/thegn`, or
  `nix run github:blakeashleyjr/thegn` to try it with nothing installed.
- **Source checkout:** `./install.sh` (needs Rust). It is not in the release
  archive.

`nix run github:blakeashleyjr/thegn` builds the stable host from the flake and
starts it without writing to a Nix profile, so it is the quickest check that
thegn runs on your machine. It runs the same wrapped binary an installed
package gives you, and the first run compiles the workspace instead of
downloading it. Add `#dev` for the dev channel, or a `v<version>` tag after the
repository to pin a published release.

The macOS release tarball also works, but it is not signed or notarized. Copies
downloaded in a browser are quarantined by Gatekeeper; run
`xattr -d com.apple.quarantine ./thegn ./thegn-musl` once before the first
launch. Keep both binaries side by side. Homebrew downloads are not quarantined.

Windows has no published binary. Native Windows is under development and is
not a supported install path; its opt-in CI candidate is not a release asset.
On Windows, install the Linux archive inside WSL2 instead; [[wsl2]] has the
steps. Run `thegn doctor` after installing to check your setup.

`thegn doctor` also shows the last update check result: whether an applicable
release was found, no applicable release was found, or the request failed. When
that release is newer than the running version, doctor reports the available
upgrade separately. Startup checks run in the background and are disabled with
`[update] check = false`.

## Before you start

Quit thegn, then run:

```sh
thegn daemon stop
```

It checks the pane-daemon listeners it knows about and reports any it cannot
check or stop. It prints that no pane daemon is running only after checking all
listeners.

Native Windows support is under development. On Linux and macOS, config is under
`$XDG_CONFIG_HOME/thegn` (usually `~/.config/thegn`); run `thegn config path`
to print the config file path. State is under `$XDG_STATE_HOME/thegn` (usually
`~/.local/state/thegn`) and includes `thegn.db`, `client-prefs.json` (your
sidebar, panel, keymap, palette-usage and yank-register choices), logs, and crash reports.
Worktrees are under the configured `worktrees_dir`, which defaults to
`~/.thegn/worktrees`. Upgrading or removing the binary does not remove your
repositories or worktrees.

## One state database, forward-only schema

The state database is shared by thegn processes using that state directory.
Schema migrations move forward; they cannot be reversed. With the default
`[database] migration_authority = "controller"`, a long-lived controller
(such as the host or pane daemon) can migrate the database on startup, while an
ordinary worktree CLI command cannot. Stop the old host and daemon, rebuild,
then start the pinned controller to upgrade. See [[configuration]] for the
migration authority settings.

An older binary refuses to use a database written by a newer build. The error
includes these lines (with the schema versions filled in):

> database schema v{on_disk} was written by a newer thegn than this build
> (v{build}).

> Refusing to run: this build cannot see the columns the newer one writes, so
> it would mis-read live state (a pipeline roster, a merge queue) and act on
> the gap.

A running host shows a persistent `DB REFUSED` banner. The environment variable
`THEGN_ALLOW_SCHEMA_DOWNGRADE=1` is a read-only debugging override; it is not a
downgrade path, and data written by the newer build remains invisible to the
older one.

## Upgrade by install channel

### Homebrew (macOS)

```sh
brew update
brew upgrade thegn
```

Then follow **Finish the upgrade**.

### Release archive

Download the GNU or musl archive for Linux x86_64 and its `.sha256` sidecar
with `curl -LO`, using the published tag and matching asset names. Replace
the tag placeholder with the release tag shown on the releases page:

```sh
TAG=vREPLACE_WITH_RELEASE_TAG
TARGET=x86_64-unknown-linux-gnu
ARCHIVE="thegn-${TAG}-${TARGET}.tar.gz"
CHECKSUM="thegn-${TAG}-${TARGET}.sha256"
curl -LO "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${ARCHIVE}"
curl -LO "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${CHECKSUM}"
sha256sum -c "$CHECKSUM"
tar -xzf "$ARCHIVE" thegn thegn-musl
mkdir -p "$HOME/.local/bin"
if [ -x "$HOME/.local/bin/thegn" ]; then
  cp "$HOME/.local/bin/thegn" "$HOME/.local/bin/thegn.prev"
fi
if [ -x "$HOME/.local/bin/thegn-musl" ]; then
  cp "$HOME/.local/bin/thegn-musl" "$HOME/.local/bin/thegn-musl.prev"
fi
install -m 755 thegn "$HOME/.local/bin/thegn"
install -m 755 thegn-musl "$HOME/.local/bin/thegn-musl"
```

On macOS, use `TARGET=aarch64-apple-darwin` and verify with
`shasum -a 256 -c "$CHECKSUM"`. Keep the installed binaries together.

The archive also contains `README.md` and licence files. Keep `thegn-musl`
beside `thegn`; the host looks for that sibling when starting the resident
bridge in supported remote Linux sandboxes such as Sprites. Vercel uses
`vercel-exec` instead of a resident bridge. The commands above keep a copy of
the previous binaries when they exist. Optionally, verify build provenance
with `gh attestation verify` (requires GitHub CLI authentication).

### Nix

For a binary installed in a Nix profile, run `nix profile upgrade` for the
thegn entry. To upgrade a Home Manager install, bump the release tag in both thegn inputs
(see the README's Install section) and rebuild your Home Manager configuration. `nix profile rollback` returns a
profile to its previous generation; this is Nix's profile history, not a
thegn rollback command.

`nix run github:blakeashleyjr/thegn` has no installed state to upgrade: each
run builds the ref you name, so running it again after the branch moves builds
the new commit. Pin `github:blakeashleyjr/thegn/v<version>` for a fixed
release.

### Source checkout

From the source checkout used for installation, update it and run the
installer again:

```sh
git pull
./install.sh
```

The installer replaces its installed files and records them in its install
manifest. `install.sh` is not included in the release archive.

### Finish the upgrade

Start thegn once so the controller can migrate the database, then run
`thegn doctor` to see the build and on-disk schema versions. Restart the daemon
from the same build as the CLI: quit the host, run `thegn daemon stop`, then
launch the new build. See [[debugging]] for doctor details.

### "Another thegn process is still using the old schema"

Quitting thegn leaves its background daemon running on purpose, so your panes
survive. After you replace the binary, that old daemon still holds the state
database on the old schema, and the new build refuses to migrate under it. thegn
detects this, explains it, and offers a one-step fix:

- On a terminal, thegn asks "Stop it now?" and runs `thegn daemon stop` if you
  answer `y`. **This ends that instance's panes**; then it reruns your original
  command so the migration and launch can finish.
- In a script or pipe, thegn prints the exact command and changes nothing:
  `thegn daemon stop`; rerun the original command afterward.
- In a running host the banner reads `OLD DAEMON: run thegn daemon stop, then
restart thegn`. The banner command stops the old daemon; rerun the operation
  that reported the migration refusal afterward.

`thegn daemon stop` works even while the migration is blocked.

## Rolling back

A previous binary is safe to use only with a database that the newer build has
not opened. Before upgrading, back up the state database using the procedure
below. To roll back, quit thegn, run `thegn daemon stop`, reinstall the older
binary, and restore that backup.

If you kept `thegn.prev` (see the release archive steps), restore it with
`install -m 755 "$HOME/.local/bin/thegn.prev" "$HOME/.local/bin/thegn"` before
restoring the database backup.

If the newer build has already migrated the database, the older binary refuses
to open it. In that case, continue forward with a compatible build or restore
a backup made before the upgrade. Never edit SQLite's `user_version` by hand.

These steps are for a local install. On a server that restarts automatically,
follow **Servers that restart automatically** below.

## Back up and restore the state database

The database is the SQLite file `$XDG_STATE_HOME/thegn/thegn.db`. It uses WAL
mode; while a process has it open, `thegn.db-wal` and `thegn.db-shm` may also
exist. Git remains the source of truth for worktrees, and the forge remains the
source of truth for pull requests. The database is a cache and resurrection
layer, so losing it can cost saved layout and session state, notes, and cached
data, but not your checked-out code.

The database can contain live bearer credentials. Keep its backup private.

### Back up

1. Quit thegn and run `thegn daemon stop`.
2. Copy `thegn.db` and any `thegn.db-wal` and `thegn.db-shm` files that exist
   together to a private backup directory. Copy all of the existing files as
   one set; copying the main database by itself while a WAL exists can lose
   recent commits.
3. Restrict access to the backup files (`chmod 600`) and keep the directory
   private.

To back up without stopping thegn, let SQLite make the copy (this needs the
`sqlite3` command). Use a new file name in a private directory:

First find the database of the instance you are upgrading. Its state root is
`THEGN_STATE_DIR` when set, else `XDG_STATE_HOME`, else `~/.local/state`. A
shell outside that instance may not have these variables. For any instance but
the default one, set `state` to its own state root (for example
`~/.thegn-devel/state` for the dev instance):

```sh
umask 077
state="${THEGN_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}}"
sqlite3 -readonly "$state/thegn/thegn.db" \
  ".timeout 5000" "BEGIN" "PRAGMA user_version" ".backup 'thegn-backup.db'" &&
  sqlite3 thegn-backup.db "PRAGMA integrity_check"
```

The last command must print `ok`. The copy is one complete file with no
separate WAL. Never use `cp` on `thegn.db` while thegn is running.

### Automatic backup before a migration

Before the first forward migration of an existing database, thegn writes a
verified copy next to it, named
`thegn.db.pre-migrate-<UTC timestamp>-v<old schema>.bak` (for example
`thegn.db.pre-migrate-20261130T120000Z-v82.bak`), mode 0600. Automatic rotation
keeps the just-published copy plus the two newest remaining copies by stamp.
If the copy fails, thegn refuses to migrate and leaves the schema unchanged. The
error names the database and the cause, which is often a full disk. Free space,
then start thegn again. To migrate without a rollback copy, set
`THEGN_MIGRATE_WITHOUT_BACKUP=1` for that one start; thegn then logs a warning
and migrates. Creating a new database needs no backup.

On a server that restarts automatically, first stop it through its supervisor
(see **Servers that restart automatically** below); `thegn daemon stop` is not
enough there.

To roll back to one: quit thegn, run `thegn daemon stop`, delete `thegn.db-wal`
and `thegn.db-shm`, copy the chosen `.bak` over `thegn.db`, then start the
older build that matches the `-v<old schema>` in its name.

### If the database will not open

An open or migration error names the state database and suggests the next step.
If it reports that another process is using the database, quit thegn and run
`thegn daemon stop`, then retry. If the state directory is read-only, restore
write access; if the disk is full, free space before retrying. Do not delete or
replace a database that reports corruption until you have preserved a copy.
For a corrupt database, restore a verified `thegn.db.pre-migrate-*.bak` from
the same directory using the restore steps below. If there is no pre-migration
backup, restore the private copy you made before upgrading. Keep the matching
WAL and shared-memory files together when restoring a manual backup, and never
edit SQLite's `user_version` by hand.

### Restore

On a server that restarts automatically, first stop it through its supervisor
(see **Servers that restart automatically** below). Otherwise it can reopen the
database between these steps.

1. Quit thegn and run `thegn daemon stop`.
2. Remove any existing `thegn.db-wal` and `thegn.db-shm` next to the live
   database, so they cannot be applied to the restored file.
3. Copy the backup's `thegn.db` over the live file. If the backup includes a
   `thegn.db-wal`, copy it beside the restored database too.
4. Start thegn. A database from an older build migrates forward when the
   controller starts; a newer database is refused by an older binary.

### Servers that restart automatically

`thegn daemon stop` is not enough on a server run by a supervisor that always
restarts it, such as a Fly machine with `policy = "always"` or a systemd unit
with `Restart=always`. The supervisor starts the server again, and it reopens
the database while you restore it.

Stop the server through its supervisor first. With systemd, use
`systemctl stop` on the unit. On Fly, replace the server process with an idle
one, restore the matching `pre-migrate` backup, then deploy the old image tag.
The commands for backing up a running server and for the Fly rollback are in
[the server runbook](https://github.com/blakeashleyjr/thegn/blob/main/docs/nix-packages.md#upgrading-the-server)
(`docs/nix-packages.md` in the source tree).

## Uninstall by install channel

### Source checkout

From the source checkout, run `./install.sh --uninstall`. Add `--dry-run` to
preview what it would remove, and pass the same bindir used for installation
if it was not the default `~/.local/bin`:

```sh
./install.sh --uninstall
./install.sh --uninstall --dry-run "$HOME/.local/bin"
```

The installer removes only manifest-recorded files (the `thegn`, `tg` and
`tg-tui` binaries and the desktop entry) whose SHA-256 still matches. It keeps
and reports changed files, never removes your config, and refuses a malformed
or forged manifest. Uninstall cannot be combined with `--batteries`. If any
file is kept, it reports `uninstall incomplete` and exits non-zero. Review that
report and remove any files you want gone yourself.

### Release archive

There is no install manifest for a release archive. Delete the `thegn` and
`thegn-musl` binaries you installed and any `tg` alias you created.

### Homebrew

Run `brew uninstall thegn` to remove `thegn`, `thegn-musl`, and the `tg` alias.
To remove the tap as well, run `brew untap blakeashleyjr/thegn`.

### Nix

Use `nix profile list` to find a profile-installed thegn entry, then remove
that entry with `nix profile remove`. For Home Manager, remove `programs.thegn`
from your configuration and rebuild it.

## What uninstall keeps

Uninstalling the binary does not remove your config, state, or worktrees:

- `~/.config/thegn` — config.
- `~/.local/state/thegn` — state database, logs, and crash reports.
- `~/.thegn` — the default worktrees directory (`~/.thegn/worktrees`) and
  managed tools.

Your config and state may be in different locations if you set the XDG paths.
The worktrees directory contains your branches' checked-out files; inspect it
before deleting it. After stopping the daemon and reviewing the contents, you
can remove any of these directories yourself if you want that data gone. Use
the actual configured XDG paths when they differ from the defaults. Run
`thegn daemon stop` before removing saved state so no pane daemon is left
running.

## Where to get help

Run `thegn doctor` for local diagnostics, or `thegn doctor bundle` to create a
support archive. See [[debugging]]. The Privacy and Troubleshooting help pages
also cover related topics.
