---
id: atuin
title: Atuin shell history
parent: sandboxing
order: 6
---

# Atuin shell history

thegn leaves shell history to Atuin. Install and initialize Atuin in each
environment where you use a shell, then let Atuin sync the histories you want
to share.

## Interactive panes

A pane starts your interactive login shell, so the Atuin initialization in
your shell startup file runs as it does in a regular terminal. For example,
add the appropriate command to your shell's rc file:

```sh
eval "$(atuin init zsh)"   # ~/.zshrc
eval "$(atuin init bash)"  # ~/.bashrc
```

Use the matching command for your shell. Bash login shells read the first
available `~/.bash_profile`, `~/.bash_login`, or `~/.profile`; they do not read
`~/.bashrc` automatically. If you initialize Atuin in `~/.bashrc`, make the
login profile Bash reads source it, or put the initialization in that profile.
For example, add this to `~/.bash_profile` when that is your login profile:

```sh
if [ -f ~/.bashrc ]; then . ~/.bashrc; fi
```

If a login shell hangs or fails during startup, the startup watchdog can open a
clean fallback shell that skips all user rc and profile files; Atuin will not
be initialized in that fallback.

## Local sandbox panes

With a local `standard` sandbox, the home directory is generally read-only.
thegn makes the existing `$XDG_DATA_HOME/atuin` directory writable
(`~/.local/share/atuin` when `XDG_DATA_HOME` is unset). The
`~/.config/atuin` configuration remains visible read-only with the rest of
home. The data directory must already exist when the sandbox is planned.

A fresh Atuin 18.26 install uses `~/.atuin/data` by default. Both that new
directory and the legacy `~/.local/share/atuin` location remain visible through
the pane's home view, even when read-only; a host sync key left in either
location can still be read by code running in the pane. For a separate,
unsynced Atuin instance in a standard pane, create a directory inside the
existing writable carve-out on the host before planning the sandbox:

```sh
mkdir -p "${XDG_DATA_HOME:-$HOME/.local/share}/atuin/pane"
```

Then set this in the pane shell's rc file:

```sh
export ATUIN_HOME="${XDG_DATA_HOME:-$HOME/.local/share}/atuin/pane"
```

Atuin stores this instance's config, data, and key under that directory. Keep
this instance signed out so its history and key stay separate from synced host
history. See Atuin's [configuration reference](https://docs.atuin.sh/latest/configuration/config/)
for `ATUIN_HOME`. The [[sandbox-profiles|sandbox profiles]] page explains the
stronger `sealed` profile.

`sealed` deliberately hides the host home directory and excludes host Atuin
history and credentials. It does not join the host's Atuin database.

## Remote environments

For SSH, mosh, machine0, and Sprites targets, install Atuin on the target and
initialize it in the target shell's rc file. Treat each target as its own
Atuin environment and database. Use Atuin's sync service to share history
between environments when desired; do not copy database files between hosts.

Atuin sync needs both the account's authentication state and its encryption
key. Carry those credentials only to hosts you trust with access to that
history. For Sprites, carrying the host Atuin configuration and sync credentials
is opt-in:

```toml
[sandbox.home]
atuin = true
```

Sprites provisioning currently reads the legacy `~/.config/atuin` and
`~/.local/share/atuin` paths. A fresh Atuin 18.26 install stores its key under
`~/.atuin`, so setting `atuin = true` alone will not carry that install's
credentials. Set up sync on a trusted target with Atuin's supported flow,
including its authentication and encryption key, using the
[sync reference](https://docs.atuin.sh/latest/reference/sync/). For legacy
installs, this option carries configuration and credentials, not history
databases; Atuin sync reconciles history. Leave it off for untrusted Sprites.

## Agents and verification

Agent commands are not captured as interactive shell history by design. Atuin
initialization applies to your interactive pane shell, not commands an agent
runs on your behalf.

Run `atuin doctor` in the target environment, then open a pane and press
`Ctrl-R` to check that Atuin search is available and shows the expected
environment's history.
