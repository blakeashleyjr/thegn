# Keep Sprites ownership records when the account changes

## Why

The Sprites account fingerprint named the API authority and the credential
reference, but not the API version or the organisation. When the token behind a
reference changed to another organisation, its complete listing held none of the
recorded sprites and the background pass dropped every record. Destroy then
refused, while the sprites lived on. Two environments on API versions 1 and 2
with one reference were merged and listed only through the first.

## What changes

- The account fingerprint names the API version. Version 1 keeps the earlier
  fingerprint, so its records and creation markers are unchanged.
- A record written before this change does not say which version it is for. It
  moves to version 2's account only on the sprite's own creation marker, stamped by
  this controller, or on an explicit `thegn env adopt`. The move is bound to the
  exact row that was checked and never touches a create in flight.
- New records are marked as naming their version, so the background pass can tell
  them from older ones and never drops an older one because a sprite is absent.
- `sprite-exec` selects an environment for an older record on the same evidence, and
  refuses when a second version is configured and the evidence does not settle it.
- When a complete listing holds none of an account's recorded sprites and two or
  more `ready` ones are gone, the background pass keeps the records and warns.

## Impact

Sprites ledger, background reaper, `env reap`, `env adopt`, `sprite-exec` and
creation-marker recovery. No config key or new ledger field: current Sprites records
carry a prefix in the existing optional `intent_id`. Help: sprites.
