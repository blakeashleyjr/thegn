## ADDED Requirements

### Requirement: Derived reuse and compression require scoped fidelity policy

Exact response reuse and context compression SHALL remain disabled unless an
explicit policy enables them for the verified caller scope. Reuse identity
SHALL include the tenant/worktree trust domain, effective authorization and
configuration generation, immutable provider/model revision, wire operation,
ordered effective request representation, generation settings, tools, policy,
and transform version. Unknown, mutable, external, or stateful tools and
requests without qualified deterministic behavior SHALL bypass reuse. A hit
SHALL avoid provider dispatch, record zero upstream charge, and identify the
source response in its receipt.

Derived response content SHALL be stored only under that explicit policy and
bound to its source transcript and live authorization scope. Transcript purge
or scope revocation SHALL invalidate derived entries. Lookup and publication
SHALL be fenced against invalidation, including completions already in flight.
Reversal SHALL be offered only when the original remains retained and currently
authorized; otherwise the UI SHALL give the reason that reversal is
unavailable. The metadata-only audit contract remains in force when the policy
is disabled.

Compression SHALL run at the scoped provider dispatch boundary and publish a
disclosure with before/after model-aware token counts (or a defensible bound on
the complete request context), affected segments, and the context-ceiling
decision. A context that remains over the selected provider's ceiling SHALL be
rejected or routed through the existing explicit fallback policy; it SHALL NOT
be silently sent over the ceiling. Tool-call/result identifiers and ordering
and opaque or signed blocks SHALL be preserved byte-for-byte. Read collapse
SHALL require matching provenance and unchanged content, and SHALL only occur
when it reduces the dispatched representation.

#### Scenario: Invalidated work cannot republish a derived response

- **WHEN** a transcript is purged or its authorization scope is revoked while
  an eligible provider request is in flight
- **THEN** the completion cannot publish a reusable entry under the invalidated
  scope, and later lookup misses

#### Scenario: Compression cannot hide a context-ceiling failure

- **WHEN** a transformed complete request still exceeds the selected
  provider's context ceiling
- **THEN** the disclosure reports the measured bound and the gateway follows
  its explicit rejection or fallback policy without dispatching that request
