# Recover a sprite across thegn instances without a manual adopt

## Why

Stable and dev keep separate ledgers. A sprite one instance created for a
worktree was refused by the other on reattach until the user ran
`thegn env adopt`.

## What changes

- thegn stamps a creation marker (`/workspace/.thegn/sprite-owner`) on a sprite
  it creates or reattaches, naming the sprite, the account fingerprint, the
  controller id and a 30 minute lease.
- When a listed sprite has no ledger record, reattach, checkpoint and restore
  read the marker and adopt the sprite automatically if it names this sprite and
  account and its lease belongs to this controller or has lapsed. A live lease
  held by another controller still refuses with the `thegn env adopt` line.
- The ledger never rewrites an existing record, so a sprite recorded by
  another controller, account or provider is never taken.
- An automatic adoption counts only once the new owner's marker is on the
  sprite. Until then the record proves nothing and a retry resumes it.
- An adoption leaves the previous owner's ledger record behind, so destroy,
  reattach, restore and lease renewal read the marker first. A sprite another
  controller took over is neither deleted nor restamped, and the stale record
  becomes `disowned`.
- Only recorded evidence of a handover (`thegn env adopt`, or our own checkpoint
  restore) makes a foreign marker ours, never a comparison of timestamps from
  two clocks. The evidence is a tag in the ledger record's existing `intent_id`.

## Impact

Sprites provider reattach, renewal, restore and destroy. No config key or schema change. Help: environments.
