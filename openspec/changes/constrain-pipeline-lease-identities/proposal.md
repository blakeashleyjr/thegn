# Constrain persisted pipeline lease identities

The lease API admits bounded printable ASCII names and owners, but the shared
SQLite table can still contain malformed legacy values. Add database checks
that match API admission and preserve rejected legacy identity bytes in a
quarantine table during migration. Construct lease names from canonical
repository authority and issue or run scope so equivalent identities share one
claim.

This change covers persisted identity validity and canonical scope construction.
A hard cap on live unique names remains separate work.
