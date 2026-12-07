---
id: sprites
title: Sprites
parent: environments
---

# Sprites

Sprites are persistent remote environments backed by the Sprites API. They are
available on the stable channel. See [[environments]] for shared provider
behavior and [[sandboxing]] for the environment model.

## Setup and token

Create a token in your Sprites account and expose it to thegn as an environment
variable. `SPRITES_TOKEN` is the default variable name:

```sh
export SPRITES_TOKEN='your Sprites token'
thegn env create sprites --provider sprites --token-env SPRITES_TOKEN
thegn env test sprites
thegn env set sprites
```

`env create` writes a reference to the variable in your user config; it does
not copy the token. The token is resolved when the provider is used. You can
choose another variable name with `--token-env NAME`, or configure
`api_key_env = "env:NAME"` under `[env.sprites.provider]`. Keep the token out
of config files and repositories.

The same environment can be created in the **New environment…** wizard. The
provider's REST API is enough for provisioning and lifecycle management; thegn
ships its resident bridge with release archives and Homebrew installations.
You do not need to preinstall the Sprites CLI for the default bridge mode.

## Create and open a sprite

Bind a worktree and open its environment:

```sh
thegn env set sprites --worktree /path/to/worktree
thegn env up --worktree /path/to/worktree
```

`env up` creates the sprite when it does not exist, seeds it from the local
worktree, and runs environment setup. The default `id` pattern gives each
worktree a distinct sprite name. The filesystem persists while the sprite is
asleep; opening it wakes it. Use `thegn env down --worktree PATH` when you want
to pull results back and destroy the sprite. Sprites suspend themselves while
idle.

## Keep data in the sprite or sync it

Provider environments default to `data = "in_env"`: work happens in the
sprite's persistent filesystem. Set `data = "sync"` in `[env.sprites]` to push
the local worktree when a session starts and pull changes back when it closes.
If a pull-back fails, thegn keeps a journal entry and the sprite; it does not
discard the failed result.

Retry retained pull-backs with:

```sh
thegn env sync-retry [--json]
```

The command retries each failed pull-back once and never destroys a sandbox.
The Environments panel also has **Retry failed pull-backs**. Check the result
in its summary; failures remain available for another retry.

## Reattach to an existing sprite

When the same controller and account have a ledger record, `env up` reuses the
recorded sprite. Sprites created by another thegn instance can also be
recognized through their owner marker when its account, name and lease match;
that recovery happens on reattach, snapshot or restore.

For an existing sprite without a usable marker, explicitly adopt it:

```sh
thegn env adopt my-sprite --env sprites
```

On a terminal, type the sprite name to confirm. For a non-interactive run, add
`--yes`. Adoption records ownership for this controller; it does not change
the sprite itself. From then on thegn can destroy it through lifecycle cleanup,
so only adopt a sprite you are willing to put under this controller's
management. Its configured lifetime starts at adoption time.

## Reap and lifetime limits

`thegn env reap --provider sprites` is a dry run. It reports unrecorded sprites,
stale ledger entries, and recorded sprites past their configured lifetime. To
apply safe cleanup:

```sh
thegn env reap --provider sprites --apply
```

On a terminal, type `yes` when prompted; non-interactive runs must add `--yes`.
Apply requires complete provider listings and a readable ownership ledger. It
never deletes unrecorded sprites, and it keeps an over-lifetime sprite while a
registered worktree is bound to it. It removes a stale record when a complete
listing confirms its sprite is gone. `--unrecorded` is a read-only listing and
cannot be combined with `--apply`.

Sprites do not have a lifetime reaper enabled by default. Set
`max_lifetime_secs` and `lifetime_reap = true` in `[env.sprites.provider]` to
opt into background destruction of recorded sprites past that age. The
background reaper never destroys a running sprite. Without the opt-in, the age
is reported by the manual `env reap` command but does not trigger automatic
destruction.

## Capacity and spend visibility

Sprites have a fixed 8 vCPU. `size`, `min_vcpu`, `gpu` and `nvme` do not change
that. `min_ram_gb` sets a memory limit in MiB at creation. Set `max_instances`
to cap the sprites this controller records in its local ledger; `0` (the
default) means unlimited. Creation and adoption both count against the cap.
Sprites from other controllers or without records are not part of that cap.

For example, this caps the account's recorded sprites at three and enables a
one-day background lifetime reaper:

```toml
[env.sprites.provider]
max_instances = 3
max_lifetime_secs = 86400
lifetime_reap = true
```

The instance cap is not a dollar budget. `thegn fleet cost` reads Sprites
usage and shows current estimates; its per-sprite prices require a `sprites`
entry in `[placement.price]`. See [[environments]] for the account-level usage
report and cost details.
