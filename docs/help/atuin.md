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

Use the matching command for your shell. If a login shell hangs or fails during
startup, the startup watchdog can open a clean fallback shell that skips all
user rc and profile files; Atuin will not be initialized in that fallback.

## Local sandbox panes

With a local `standard` sandbox, the home directory is generally read-only.
thegn makes the existing `$XDG_DATA_HOME/atuin` directory writable
(`~/.local/share/atuin` when `XDG_DATA_HOME` is unset). The
`~/.config/atuin` configuration remains visible read-only with the rest of
home. The data directory must already exist when the sandbox is planned.

A fresh Atuin 18.26 install uses `~/.atuin/data` by default; the standard
sandbox carveout does not make that path writable. Check Atuin's [data
directory settings](https://docs.atuin.sh/reference/config/general/) and the
thegn sandbox guidance before choosing a data path for sandbox panes. In
particular, do not expose an Atuin sync key to a pane unless you trust the code
that can run there. The [sandbox profiles](sandbox-profiles) page explains the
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

This carries configuration and credentials, not the history databases; Atuin
sync reconciles history. Leave the option off for untrusted Sprites.

## Agents and verification

Agent commands are not captured as interactive shell history by design. Atuin
initialization applies to your interactive pane shell, not commands an agent
runs on your behalf.

Run `atuin doctor` in the target environment, then open a pane and press
`Ctrl-R` to check that Atuin search is available and shows the expected
environment's history.
