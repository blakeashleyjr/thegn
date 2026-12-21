# Specify opt-in usage export and issuer interoperability

Linear: THE-2298

## Why

Keep a fully useful local installation while defining a portable usage-event
contract that future receivers can validate without implicit issuer trust.

## What Changes

- Define signed, versioned, metadata-only usage events with a local tenant
  default and zero local billed amount.
- Require explicit issuer trust, audience, tenant, signature and expiry checks.
- Define per-profile sync consent, idempotent checkpoints, append-only receipt
  corrections, and local retention of queued events when sync is disabled.
- Publish offline conformance vectors and sketch the optional cloud model lane
  through the existing provider seam.

## Boundary

This change does not add a hosted control plane, account service, pricing,
payments or live sync transport. Hosted and alternate-issuer support remains
opt-in and is not needed for core BYOK operation.
