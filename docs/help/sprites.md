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

```bash
read -rsp 'Sprites token: ' SPRITES_TOKEN; export SPRITES_TOKEN; echo
thegn env create sprites --provider sprites --token-env SPRITES_TOKEN
thegn env test sprites
thegn env set sprites
```

`env create` writes a reference to the variable in your user config; it does
not copy the token. The token is resolved when the provider is used. You can
choose another variable name with `--token-env NAME`, or configure
`api_key_env = "env:NAME"` under `[env.sprites.provider]`. Keep the token out
of config files and repositories. With the environment-variable method, the
variable must reach the process that launches the Sprites worktree. The
**New environment…** wizard can store the token as a secret instead.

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
asleep; opening it wakes it. `thegn env down --worktree PATH` pulls Git commits
back before attempting destruction. Sprites suspend themselves while idle.

## Keep data in the sprite or sync it

Provider environments default to `data = "in_env"`: work happens in the
sprite's persistent filesystem. For sync mode, use a dedicated environment
whose literal provider ID names the target sprite:

```toml
[env.sprite-sync]
placement = "provider"
data = "sync"

[env.sprite-sync.provider]
provider = "sprites"
id = "my-sprite"
api_key_env = "env:SPRITES_TOKEN"
```

The default is Sprites 1. Select Sprites 2 for an environment with
`api_version = 2` under `[env.<name>.provider]`; `api_version = 1` selects
Sprites 1 explicitly. Sprites 2 requires a token for the organization that owns
the Sprites 2 environment. Use that organization's token reference in
`api_key_env`; Sprites 1 sprites and tokens are not migrated automatically.
thegn treats the two versions as separate accounts, even when two environments
name the same token reference: each is listed on its own, and a sprite recorded
under one version is not managed through the other. A record written before thegn
made this distinction does not say which version it is for. Sprites 1 environments
keep using such a record as before. Reusing or destroying the sprite through
Sprites 2 needs proof: the creation marker this controller left on that sprite, or
your word with `thegn env adopt <sprite> --env <env>`. A sprite of the same name is
not proof. With a Sprites 2 environment configured, `thegn sprite-exec` checks the
markers of both versions and refuses to guess when they do not settle it.

Literal provider IDs up to 50 bytes keep their configured name. Longer
token-free IDs resolve to one shared, DNS-safe name derived from the literal.

Bind the worktree to `sprite-sync`. Sync pushes the local worktree when a
session starts and pulls changes back when the worktree closes. The push stops
with an error, naming the path, if part of the worktree cannot be read or a
file name is not valid UTF-8. Thegn does not skip those files without telling
you, and it does not upload them under a changed name. This pull-back
is separate from `env down`, which pulls Git commits before attempting to
destroy the sprite. If a sync pull-back fails, thegn keeps a journal entry and
the sprite; it does not discard the failed result.
Before upload, sync checks that every local path component can be represented
safely by the provider filesystem; an unsupported name fails before any files
are written.

Retry retained pull-backs with:

```sh
thegn env sync-retry
```

The command retries each failed pull-back once and never destroys a sandbox.
A journal file that cannot be read is named and left in place; the other
entries are still retried, and the command exits non-zero until you inspect or
remove that file.
Use `thegn env sync-retry --json` for machine-readable output.
JSON rows preserve the full journal identifiers. Human output neutralizes
terminal-sensitive path characters; teardown hints quote paths with spaces,
and direct paths containing terminal-sensitive characters to the JSON output.
The Environments panel also has **Retry failed pull-backs**. Check the result
in its summary; failures remain available for another retry.

## Reattach to an existing sprite

When the same controller and account have a ledger record, `env up` reuses the
recorded sprite. Marker recovery on reattach, snapshot or restore requires the
marker's sprite name and account to match, and the current controller to own
the lease or the foreign lease to have lapsed.

For an existing sprite without a usable marker, explicitly adopt it:

```sh
thegn env adopt my-sprite --env sprites
```

On a terminal, type the sprite name to confirm. For a non-interactive run, add
`--yes`. Adoption records ownership for this controller; it does not change
the sprite itself. From then on thegn can destroy it through lifecycle cleanup,
so only adopt a sprite you are willing to put under this controller's
management. Its configured lifetime starts at adoption time. For an arbitrary
adopted name, configure the environment ID to that exact name, bind the
worktree, then run `env up`; otherwise `env up` uses the default name derived
for the worktree:

```toml
[env.adopted]
placement = "provider"

[env.adopted.provider]
provider = "sprites"
id = "my-sprite"
api_key_env = "env:SPRITES_TOKEN"
```

```sh
thegn env set adopted --worktree /path/to/worktree
thegn env up --worktree /path/to/worktree
```

## Reap and lifetime limits

`thegn env reap --provider sprites` is a dry run. It reports unrecorded sprites,
stale ledger entries, and recorded sprites past their configured lifetime. To
apply safe cleanup:

```sh
thegn env reap --provider sprites --apply
```

On a terminal, type `yes` when prompted; non-interactive runs must add `--yes`.
Inspect the dry run and recover any needed work before applying: manual reap
can destroy an unbound, over-lifetime sprite even while it is running, without
a Git pull or dirty-worktree check. Apply requires complete provider listings
and a readable ownership ledger. It never deletes unrecorded sprites, and it
keeps an over-lifetime sprite while a registered worktree is bound to it. It
removes a stale record when a complete listing confirms its sprite is gone.
List unrecorded sprites read-only with:

```sh
thegn env reap --provider sprites --unrecorded
```

This cannot be combined with `--apply`.

Sprites do not have a lifetime reaper enabled by default. Set
`max_lifetime_secs` and `lifetime_reap = true` in `[env.sprites.provider]` to
opt into background destruction. It destroys only over-age `ready` records
whose API status is `cold` or `warm`; it keeps worktree-bound sprites and
sprites with unresolved worktree bindings. For environments sharing one
account, every environment must opt in with a valid positive ceiling, and the
largest configured ceiling applies. Without the opt-in, age does not trigger
automatic destruction. If an environment's provider or ownership scope cannot
be resolved for a pass, that pass skips lifetime destruction across all accounts.

The background pass also drops ledger records whose sprite is gone, with or
without the opt-in. If two or more `ready` sprites are gone and the listing
contains no recorded sprite at all, it keeps the records and warns instead: the
token may now belong to another organisation. Restore the earlier token to
manage those sprites. If they are really gone, remove the records with
`thegn env reap --provider sprites --apply`. The check needs the listing to hold
none of the recorded sprites, so restore the token before you create new sprites
with the changed one.

The pass never drops a record from before the two versions were separate accounts,
because the sprite may be in a version you no longer configure. `env reap` lists
such a record when its sprite is not in the listing; check the other version, then
remove it with `--apply`.

## Hand over Sprites to another controller

N17 sets the cutover: the server creates new sprites from M1 onward, and ws-3
hands its existing sprites over only after M1 acceptance. Use this procedure for
the existing sprites, one mapped sprite at a time.

1. Stop new agent starts on ws-3. Disable its background lifetime reaper and
   quiesce destructive lifecycle activity, including `env reap --apply`,
   `env down`, teardown and any operation already in flight. Keep these
   operations quiesced through old-token revocation.
2. Push every branch from ws-3. Run `thegn env pull` for each sprite and resolve
   any divergence before transfer; do not disown a sprite with unpulled work.
3. Save the complete mapping with `thegn fleet list --all --json`. Check
   `view.partial[]` is empty, account for every configured provider in the
   listing, and record each `view.rows[]` sprite's `id` and `worktree`.
   `thegn env list --json` contains environment configuration only, not this
   mapping.
4. Give the receiving server its own Sprites token. Clone the repository and
   create the corresponding worktrees. For each saved mapping, bind the
   receiving worktree with `thegn env set <sprites-env> --worktree <path>`,
   then reattach it through `thegn env up --worktree <path>`. A foreign
   creation-marker lease can take up to 30 minutes to expire; wait for it or
   explicitly adopt with `thegn env adopt <sprite> --env <sprites-env> --yes`.
   Adoption records ownership but does not bind the worktree, so do both steps.
   Explicitly adopt each mapped sprite on the receiver after binding; a
   successful adoption confirms its ownership record even when reattachment
   already adopted it.
5. On ws-3, run `thegn env disown <sprite>` for each mapped sprite only after
   the receiver has attached it. Disown changes only the old controller's local
   ownership record; it does not stop or delete the sprite.
6. While both tokens still work and old lifecycle operations remain quiesced,
   check every saved mapping against complete inventories from both controllers
   using `thegn fleet list --all --json`. On the receiver, each `id` must map
   to the expected `worktree`; the successful per-sprite adoption in step 4
   confirms receiver ownership. On ws-3, each id must still be present in the
   complete provider inventory, and its successful `env disown` plus omission
   from the ordinary reap report confirms the old controller no longer owns it.
   Confirm the inventories have no partial rows and that no mapped sprite is
   missing or attached to a different worktree. Do not infer ownership from
   ordinary reap entries: healthy recorded sprites below their lifetime limit
   do not appear there. The old controller's `env reap` omits explicitly
   disowned sprites while continuing to report unrelated unrecorded inventory.
   A create whose outcome could not be attributed, or a Sprites 2 create that
   did not confirm the `sprites_2` backend, is kept as an `ambiguous` record:
   `env reap` lists it and `thegn env adopt <name>` upgrades it.
7. Revoke ws-3's Sprites token only after every mapped sprite passes those
   checks. Keep ws-3 lifecycle operations quiesced through revocation.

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

The instance cap is not a dollar budget. Configure fleet burn warnings and a
provisioning gate separately:

```toml
[placement.fleet_budget.sprites]
warn_hourly = 2.0
max_hourly = 5.0
```

`warn_hourly` appears in fleet cost reporting and the masthead. `max_hourly`
gates estimated fleet burn when provisioning a new worktree; reuse bypasses the
gate, and an incomplete or failed inventory, or an unreadable account usage
read, can refuse provisioning while the maximum is set. Without a `sprites`
entry in `[placement.price]`, the burn both limits compare against is the
account usage estimate (recent CPU and memory use at published rates); with
one, it is that per-sprite rate instead. `thegn fleet cost` also reads Sprites
usage; its per-sprite prices require a `sprites` entry in `[placement.price]`. See [[environments]] for the account
usage report and cost details.
