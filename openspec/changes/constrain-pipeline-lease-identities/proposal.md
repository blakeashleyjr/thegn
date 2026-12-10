# Constrain persisted pipeline lease identities

The lease API admits bounded printable ASCII names and owners, but the shared
SQLite table can still contain malformed legacy values. Add database checks
that match API admission and preserve rejected legacy identity bytes in a
quarantine table during migration. Construct lease names from canonical
repository authority and issue or run scope so equivalent identities share one
claim.

The change also fails closed while a live pre-canonical lease key remains, so
an upgrade cannot grant a second canonical claim alongside a legacy claim.
Alias resolution requires one provider and account; absent or ambiguous roster
evidence requires a qualified issue id. A hard table row cap and generation
fencing for renew/release remain tracked acceptance work.
