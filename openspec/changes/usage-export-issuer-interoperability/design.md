# Design — usage export and alternate issuers

## Event and trust contract

`thegn-core::proxy::usage_export` owns only deterministic event data, signing
fixture helpers, and receiver-side trust checks. The current v1 fixture uses a
domain-separated HMAC tag to exercise issuer separation without adding a crypto
dependency or claiming production key custody. Production public-key choice,
key distribution, rotation and revocation remain transport/security decisions.

The receiver supplies the expected audience and tenant on every validation.
The trust bundle is an explicit map from issuer ID to key; empty trust denies
all events. The event schema has no admin-grant field and rejects unknown
fields. A future signed format can version this contract without changing the
local tenant or zero-local-billed invariants.

## Queue and receipt policy

The pure profile state starts with sync disabled. It advances the checkpoint
only when an event currently in the local queue is acknowledged. Repeated
acknowledgement is a no-op. Disabling sync prevents delivery and retains queued
event IDs locally; it does not erase local accounting. Durable queue storage,
receiver transport, retry backoff and retention deletion are not implemented
in this change.

## Optional provider seam

`thegn-cloud` is a future model-proxy provider kind behind the existing
provider dispatch seam. This change defines its opt-in boundary only; it does
not register an implemented provider or make hosted requests. Account service,
pricing and payments remain outside the decision.
