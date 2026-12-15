# Design — usage export and alternate issuers

## Event and trust contract

`thegn-core::proxy::usage_export` owns only deterministic event data, signing
fixture helpers, and receiver-side trust checks. The current v1 fixture uses a
domain-separated HMAC tag to exercise issuer separation without adding a crypto
dependency or claiming production key custody. Production public-key choice,
key distribution, rotation and revocation remain transport/security decisions.

The receiver supplies the expected audience and tenant on every validation.
Each trust entry grants one issuer key for one exact audience and tenant; an
issuer's signature under a grant for one scope does not authorize another.
Empty trust denies all events, and the bundle does not implement `Debug` so
fixture key bytes cannot leak through diagnostics. The event schema has no
admin-grant field and rejects unknown fields. The executable fixture documents
the v1 bytes: `thegn-usage-event-v1:` followed by compact UTF-8 JSON in struct
field order (`serde_json::to_vec`), signed with HMAC-SHA-256 and encoded as
lowercase hex. Standard JSON escaping applies to quotes, backslashes and
control characters; non-ASCII scalar values are UTF-8. The fixture keys are
test values and do not define production key custody.

## Queue and receipt policy

The pure profile state starts with sync disabled and is serializable as one
unit containing its queue, checkpoint and applied event/receipt IDs. It advances
the checkpoint only when a correctly signed, receiver-confirmed event matches
the profile and the queue head. Corrections must refer to a receipt already
applied in that same profile scope and must use new event and receipt IDs.
Disabling sync prevents delivery and retains queued event IDs locally. This
pass still has no durable store, sender or receiver transport; serializability
defines the state boundary but does not prove restart recovery.

## Optional provider seam

Explicit model selection continues through the model proxy's existing route
chain: the selected `model-proxy/<route>` name resolves a `RouteEntry`, each
backend names a `ProviderEntry`, and `build_route` calls `expand_backend` to
create protocol lanes from `ModelProviderKind`. Provider `SecretRef`s are
resolved only in the proxy process by `resolve_keys` and `resolve_ref`; they
are not copied into host-side config or logged. A future `thegn-cloud` entry
must be an explicit provider/profile choice and remain reserved or absent from
routing until its adapter and credential policy are implemented. It receives
no default route and startup performs no hosted discovery or credential lookup.
The disabled and local/BYOK-only zero-hosted-call behavior and configured BYOK
request path remain required clean-start evidence; they have not been executed
in this no-build lane. Account service, pricing and payments remain outside
this decision.
