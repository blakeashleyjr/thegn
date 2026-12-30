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
- A record written before this change moves to version 2's account when version 2
  holds the sprite and version 1 is not known to. Otherwise it stays.
- When a complete listing holds none of an account's recorded sprites and two or
  more `ready` ones are gone, the background pass keeps the records and warns.

## Impact

Sprites ledger, background reaper, `env reap` and creation-marker recovery. No
config key or ledger schema change. Help: sprites.
