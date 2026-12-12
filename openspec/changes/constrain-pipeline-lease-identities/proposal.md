# Constrain persisted pipeline lease identities

The lease API admits bounded printable ASCII names and owners, but the shared
SQLite table can still contain malformed legacy values. Add database checks
that match API admission and preserve rejected legacy identity bytes in a
quarantine table during migration.

This change covers persisted identity validity. Canonical repository and issue
scope construction and a hard cap on live unique names remain separate work.
