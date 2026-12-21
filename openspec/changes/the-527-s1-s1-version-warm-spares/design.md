# Design

Warm-spare ownership remains in `thegn-core` and SQLite. The migration keeps
legacy rows readable with NULL identity columns. New scopes encode exactly one
provider, owner, and resource segment separated by colons. SQLite records every
attempt ID in durable history so deletion cannot make an old attempt reusable.

Replacement is refused at the insert boundary. Owned deletes transition with
the expected attempt, resource generation, and row version, then install a
transaction-local-in-practice authorization record in the same database
transaction; the delete trigger requires that exact authorization and clears
it when the row is removed. Name-only legacy deletion returns an error when it
encounters an owned row and remains idempotent for an absent row.

The migration is named `migrate_vNEXT` / `verify_vNEXT_schema`; the integrator
assigns the schema number at fold. Restart the daemon after upgrading.
