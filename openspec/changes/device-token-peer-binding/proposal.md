# Bind device bearer use to its Iroh endpoint

## Problem

A device token carries a bound Iroh endpoint, but HTTP authentication currently
accepts its bearer from any transport peer. A copied bearer can therefore be
replayed without the paired phone's endpoint key.

## Scope

- Require every authenticated device-token request to arrive from its bound
  Iroh endpoint.
- Refuse unbound device tokens and all non-Iroh or mismatched peers with the
  same unauthorized response used for unknown tokens.
- Audit peer mismatches with the device policy outcome and pairing id.
- Cover HTTP routes, including WebSocket and SSE upgrades, through their shared
  authentication path.
- Document the device-token transport restriction.

## Non-goals

- Changing ordinary bearer-token or implicit local-admin behavior.
- Changing device-token minting, pairing, policy, or gRPC behavior.
- Changing the Iroh client key lifecycle.
