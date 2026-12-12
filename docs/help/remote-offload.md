---
id: remote-offload
title: Stable remote offload
parent: environments
order: 6
---

# Stable remote offload

Remote offload runs a worktree's shell, agent lane, or job on a remote machine
or managed sandbox while you control it from the local thegn client. On the
stable channel, the environment wizard and `thegn fleet` manage and inventory
only Sprites and Vercel sandboxes. The provider feature itself is stable, so
other provider environments already in config are retained; they are not
removed by the stable-channel config clamp. `thegn doctor` live readiness covers
configured Sprites, Vercel, and SSH environments, not every provider. This is
an offline readiness report, not a live provider API check; use `thegn env test <name>`
for a provider API check. SSH and mosh environments and configured host
placements are also stable. See
[[environments]] for lifecycle details and [[vercel-sandbox]] for
Vercel-specific behavior.

## Enable a provider environment

Add a named environment to your user config. Keep provider tokens in an
environment variable, keyring, or file SecretRef; do not put token values in
TOML. Sprites uses `SPRITES_TOKEN` by default:

```toml
[env.sprites]
placement = "provider"

[env.sprites.provider]
provider = "sprites"
api_key_env = "SPRITES_TOKEN"
```

Vercel requires the team and project IDs as well as a token reference:

```toml
[env.vercel]
placement = "provider"

[env.vercel.provider]
provider = "vercel"
api_key_env = "env:VERCEL_TOKEN"
team_id = "team_abc123"
project_id = "prj_abc123"
```

These are the `[env.<name>]` and `[env.<name>.provider]` tables. `placement =
"provider"`, `provider`, `api_key_env`, `team_id`, and `project_id` are config
fields; Vercel requires both IDs. `api_key_env` accepts a SecretRef and the
token is resolved when the provider is used. Sprites uses its API directly;
Vercel does not require a vendor CLI or SSH. See [[configuration]] for config
locations and secret references.

Validate the config, check provider credentials, and choose the environment
for a worktree with these commands:

```sh
thegn config validate
thegn env test sprites
thegn env set sprites
```

Use the matching environment name in each command. `thegn env test <name>`
makes a provider API check; `thegn env set <name>` selects it for the current
worktree. This does not select a job runner: `thegn job run` requires a runner
from `--runner` or the job config, and a Sprites runner needs a fixed Sprite
name in its provider `id`. See the [[cli]] job instructions for runner setup
and selection. `thegn env up` provisions or starts that worktree's environment.
`thegn env pull` brings commits made in the sandbox back to the local branch.
For Vercel, pulling results is especially important because work is stored in
the remote sandbox until pulled.

## Verify readiness

Run `thegn doctor` and review **Remote live readiness**. It lists the configured
Sprites, Vercel, and SSH environments, whether the token resolves, whether the
controller identity is readable, and the sandbox ledger and warm-pool state
when applicable. `thegn doctor --json` includes these rows under `remote_live`.
Doctor is a readiness report, not a guarantee that a later provider operation
will succeed.

For inventory and cost information, use `thegn fleet list` and
`thegn fleet cost`. `fleet cost` reads provider usage when run; displayed
prices may be estimates or unpriced usage depending on the provider data and
configured rates.

## Limits and costs

Remote environments require network access and provider credentials. Managed
sandboxes are paid services: creation, active compute, storage or snapshots,
and data transfer may be billed by the provider. Check the provider's billing
page and the environment guide before creating one. thegn does not provide a
universal cost cap. Sprites' `max_instances` can cap concurrently managed
instances; Vercel's default `max_instances` is 2. Use `thegn fleet cost` to
inspect available usage and estimates.

Provider features differ. Vercel has no SSH or mosh, checkpoints, or host cache;
worktree sandboxes deny network egress by default. Selected Vercel job sandboxes
add an allowlist for toolchain downloads and package mirrors even when the
environment uses `egress = "deny"`; see [[vercel-sandbox]] for the destinations.
Sprites has fixed 8 vCPU, and
`size`, `min_vcpu`, `gpu`, and `nvme` do not change that. Credentials are not
sent into Vercel by default; model credential upload is opt-in. See
[[vercel-sandbox]] and [[environments]] for provider-specific limits, network
policy, credential handling, and teardown behavior.

Commit remote changes before pulling them back: `thegn env pull` transfers
commits, not uncommitted or untracked files. Pull-back is fast-forward only; if
the local branch has diverged or the local checkout is dirty, the fetched
commits are kept under `refs/thegn/pull/<worktree>` for you to merge or
otherwise resolve. A successful fetch can therefore still leave teardown
refused by `thegn env down`: it also checks that the remote sandbox has no
uncommitted or untracked paths and that its cleanliness could be determined.
Commit those remote changes and retry; if cleanliness was unknown, retry after
checking the remote. If pulled commits were kept in a ref, clean up or stash
local changes, merge that ref into the branch, then retry. Passing `--force` to
`thegn env down` can destroy the sandbox and permanently discard remote work
that was never pulled, or kept commits that you have not merged.

## Common failures

- If `thegn config validate` reports an invalid or incomplete provider table,
  check the spelling and required fields. Vercel needs `team_id` and
  `project_id`, and its `placement` must be `"provider"`.
- If `thegn env test <name>` or doctor says the token does not resolve, check
  that the referenced environment variable, keyring entry, or file exists.
  The token itself should not be written into the config.
- If a provider is configured but unavailable on stable, it may be a
  dev-channel-only provider. Stable managed sandbox support is Sprites and
  Vercel; see [[release-channels]].
- If Vercel commands cannot reach a package registry or git host, check its
  `egress` setting. The default is `"deny"`; `"registries"` allows supported
  package registries and git hosts, and `egress_allow` adds hosts.
- If provisioning or a remote command fails after readiness checks pass, the
  provider can still be unavailable, rate-limited, or out of quota. Check its
  status and billing page, then inspect `thegn doctor` and
  [[troubleshooting]].
