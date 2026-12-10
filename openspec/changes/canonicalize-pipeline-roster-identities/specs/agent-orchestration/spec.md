## ADDED Requirements

### Requirement: Pipeline roster rows use canonical issue and registered-worktree identities

This requirement extends the existing `Pipeline issue aliases have one safe
artifact identity` requirement in `openspec/specs/agent-orchestration/spec.md`.
That requirement remains in force for provider-qualified artifact paths,
legacy issue alias migration, and exact-session exit attribution; this delta
adds account identity, durable worktree registration, authority, and
case-insensitive-filesystem safety.

Every pipeline roster mutation SHALL resolve a typed canonical tracker issue
identity and a durable registered-worktree identity before admission or
persistence. The issue identity SHALL include its canonical provider/account
and provider-canonical key; accepted prefixed, unprefixed, case, or provider
alias forms for that same issue SHALL resolve to one identity, while distinct
providers or accounts SHALL remain distinct. Worktree paths SHALL be aliases
for a registration-ledger identity, not durable identity themselves. CLI,
HTTP/gRPC, MCP, and plugin mutation surfaces SHALL share this resolution
contract, and the atomic admission transaction SHALL use the resolved ids for
duplicate checks, concurrency, scope siblings, leases, and worker authority.
Original spellings and paths MAY be retained for display and audit, but MUST
NOT be used as equality or authority keys.

#### Scenario: Issue spelling aliases converge before admission

- **WHEN** equivalent prefixed/unprefixed or provider-supported case/alias
  forms for one issue are submitted through roster mutation surfaces
- **THEN** each resolves to the same typed issue identity before duplicate
  admission and persistence

#### Scenario: Different providers and accounts remain distinct

- **WHEN** two providers or accounts accept the same visible issue key
- **THEN** their typed issue identities remain distinct and one cannot block,
  authorize, or overwrite the other's roster row

#### Scenario: Registered local path aliases converge

- **WHEN** relative, redundant-component, separator, platform case-equivalent,
  or symlink paths identify one registered local worktree
- **THEN** they resolve according to platform path semantics to its one durable
  registration id before admission

#### Scenario: Moved and remote worktrees resolve without filesystem identity

- **WHEN** a registered worktree moves or a remote/vanished worktree is
  addressed through its registration metadata
- **THEN** the ledger resolves its durable registration id without relying on
  current filesystem canonicalization

#### Scenario: Unregistered or ambiguous worktree identity is refused

- **WHEN** a path matches no registration or matches multiple registrations
- **THEN** mutation fails closed with an auditable unresolved/ambiguous result
  and creates no authoritative roster row

### Requirement: Legacy pipeline identities migrate without silent merging

Roster migration SHALL map legacy issue aliases and worktree paths only when
the available provider/account and registration-ledger evidence identifies
exactly one canonical identity. It SHALL preserve row ids, status, sessions,
lease fences, and recorded artifact paths. Ambiguous, vanished without a
durable registration, remote-unregistered, or otherwise unresolved rows MUST
remain explicitly compatibility-marked or quarantined and MUST be reported
with their row ids and candidate identities. Such rows MUST NOT grant worker
authority or participate in new admission until an auditable resolution is
recorded. Migration SHALL NOT merge rows based only on string or filesystem
canonicalization.

#### Scenario: An unambiguous legacy row is migrated

- **WHEN** one legacy issue alias and path each resolve to exactly one
  provider/account issue and registration id
- **THEN** migration stores those canonical identities and preserves the row's
  other data and existing artifact path

#### Scenario: A colliding legacy row is reported and retained safely

- **WHEN** a legacy issue alias or worktree path resolves to multiple possible
  identities
- **THEN** migration reports the row and candidates, leaves it
  compatibility-marked or quarantined, and does not merge it with another row

### Requirement: Pipeline identity consumers share canonical keys

Duplicate detection, concurrency and scope-sibling selection, leases, worker
authority, sidebar lanes, stage badges, attention, automation enrichment,
dispatch-for-worktree lookup, exit attribution, and API filters SHALL consume
the canonical issue and registered-worktree identities. New artifact
directories SHALL be a deterministic collision-free encoding of the complete
canonical provider/account/key identity used at admission; a separate
prefix-stripping identity path MUST NOT be used. Existing artifact paths SHALL
remain readable. Exit attribution SHALL prefer exact row/session identity; an
identity-less compatibility lookup MUST change no row unless exactly one row
matches and MUST report ambiguous matches.

#### Scenario: Canonical identities prevent a duplicate or scope conflict

- **WHEN** two rows use aliases for the same issue and registered worktree
  and their work is duplicate or their chunk scopes conflict
- **THEN** admission detects the duplicate or collision before a second worker
  gains authority

#### Scenario: Artifact identity follows admitted issue identity

- **WHEN** a row is admitted for a provider-qualified issue
- **THEN** its new artifact directory encodes that same canonical identity and
  cannot collide with a distinct accepted provider/account identity

#### Scenario: Artifact identities remain distinct on case-insensitive filesystems

- **WHEN** two admitted issue identities differ only by ASCII letter case
- **THEN** their encoded directory components remain distinct after
  case-folding, while already-recorded artifact paths remain verifiable

#### Scenario: Exit attribution cannot cross rows through an alias

- **WHEN** a stage session exits while rows contain issue or worktree aliases
- **THEN** attribution updates the exact row/session match, or reports an
  ambiguous identity-less legacy match without changing any row

#### Scenario: API filters match registered identity

- **WHEN** a caller filters pipeline rows by any accepted alias of a
  registered worktree
- **THEN** the filter returns rows for that canonical registration and does
  not include rows belonging to a different registration
