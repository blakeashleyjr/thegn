# Pairing device columns

Linear: THE-3141 (programme M-POL-2)

## Problem

A pairing row has nowhere to record that a token belongs to a device, which
policy limits that device, or which iroh endpoint the token is bound to. Later
device-policy work needs all three on the row it already authenticates.

## Scope in this slice

- Schema v125 adds nullable `device_kind`, `device_policy` and `bound_peer`
  columns to `pairings`. Existing rows read back NULL in all three.
- `PairingRow` carries the three fields; every pairing read and write path
  round-trips them.
- `ControlStore::bind_pairing_peer` sets `bound_peer` once on an unrevoked
  token row and never overwrites it.
- `thegn pair list` shows a device column; `--json` adds the three fields,
  with the policy as parsed JSON.

## Non-goals

- Minting device tokens, writing a policy, or calling `bind_pairing_peer` from
  redeem or request auth. Later M-POL slices wire those.

## Operational note

A daemon still running the v124 binary refuses a v125 database. Restart
running daemons after upgrading.
