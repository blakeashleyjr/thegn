# Pairing device metadata in the current schema

## Problem

Pairing rows have nowhere to store a device kind, its policy JSON or a bound
peer. Device-policy enforcement needs those values to travel through the same
row used for token authentication.

## Scope in this slice

- Schema v136 adds nullable `device_kind`, `device_policy` and `bound_peer`
  columns to `pairings`. Existing v130 rows read back as NULL in all three.
- THE-3141 (`d5508b40bc`) is the shared storage prerequisite; v136 is the
  canonical trial integration of that work. Pair-list changes remain tracked
  separately.
- `PairingRow` carries the three values through pairing reads, writes, code
  redemption and live-token lookup.
- The supported device kind is `phone`; policy JSON is stored verbatim.
- `ControlStore::bind_pairing_peer` sets `bound_peer` once on an unrevoked
  token row and never overwrites it.

## Non-goals

- Minting device tokens, assigning policies or binding peers during issuance,
  redemption or request authentication.
- Device-policy enforcement at HTTP routes.
- Pair-list presentation changes.

## Compatibility

Opening a v130 database adds the nullable columns without changing existing
pairing rows. Fresh databases use the same schema.
