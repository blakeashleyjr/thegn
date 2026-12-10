# Design

## Identity model

Represent tracker issues with a typed canonical identity containing the
canonical provider/account identity and the provider's canonical issue key.
Provider adapters own alias resolution, including accepted case and alias
forms. Prefix spelling is input metadata, not part of identity. Two identities
from different providers or accounts remain distinct even when their visible
keys match. Preserve the caller's original spelling and a stable display form
for diagnostics and UI; neither is an authorization or equality key.

Represent worktrees with a typed registered-worktree identity issued by the
worktree registration ledger. The durable id denotes a registration instance,
not its current path. The ledger maintains current location and any validated
path aliases, so relative, redundant-component, separator, platform
case-equivalent, and symlink spellings can resolve to that same id under the
platform's path semantics. A move updates the registration's location without
changing its id. Re-registration may retain an id only when continuity is
explicitly established; path coincidence alone cannot merge registrations.
Remote registrations resolve through their durable registration metadata and
do not require local filesystem access.

## Admission and persistence

Every mutation boundary first resolves both typed identities through the
tracker and registration authorities. The resolver returns either a canonical
identity or a structured refusal/compatibility result; it never falls back to
raw string equality. The resolved ids and relevant registration generation
are passed into the same atomic transaction that checks duplicate work,
concurrency, leases, and scope siblings and writes the roster row. Downstream
launch code consumes that admitted identity rather than resolving the original
input again.

Persist canonical identities in roster rows. Keep the original issue spelling
and submitted/resolved path as display and audit metadata only. Reads and
filters use canonical ids. If registration can be rebound, record enough
generation/provenance to reject stale authority rather than silently following
a different checkout.

## Legacy migration and compatibility

Migrate issue aliases only when the configured tracker/account evidence gives
one unambiguous canonical identity. Keep ambiguous aliases in an explicit
compatibility state, report the colliding row ids and candidate identities,
and exclude them from new admission and authority decisions until resolved.
Do not infer a provider from a prefix-stripped key alone.

Resolve a legacy worktree path through the durable registration ledger and its
recorded aliases. Migrate only when exactly one registration matches. Preserve
unregistered, vanished-without-ledger, remote-without-registration, and
multi-match rows as explicitly quarantined or compatibility-marked records;
report each collision and never merge rows based only on filesystem
canonicalization. Migration preserves row ids, status, sessions, lease fences,
and existing artifact paths. An operator resolution must be auditable and
must choose or register the intended identities before the row becomes
authoritative.

## Consumers and artifact identity

Duplicate-work detection, concurrency and chunk-scope sibling selection,
worker authority and leases, sidebar lane keys, stage badges, attention,
automation enrichment, dispatch-for-worktree lookups, exit attribution, and API
filters all compare typed canonical ids. A consumer must not fall back to a
display string when the canonical id is absent; it reports or omits an
unresolved compatibility row according to that surface's contract.

New artifact directory names are a deterministic, collision-free encoding of
the complete canonical issue identity, including provider and account. The
same identity type is used for admission and artifact derivation; a separate
prefix-stripping helper is removed. Existing rows retain their recorded paths
and remain readable. Exact session/row attribution takes precedence for
exits. An identity-less legacy exit may resolve only when the canonical
identity and registration mapping identify one row; otherwise it is reported
as ambiguous and changes no row.

## Slice plan

The tasks are ordered so each slice has a narrow merge boundary and its own
acceptance evidence. Each implementation slice should remain a few hundred
lines where practical; schema and cross-surface wiring may require a small
follow-up within the same slice, but must not be bundled with unrelated UI or
migration work.
