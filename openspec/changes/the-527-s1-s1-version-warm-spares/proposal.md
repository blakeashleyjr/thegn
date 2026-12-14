# Version durable warm-spare ownership rows

## Why

Legacy name-only writers can replace or remove a row that now records provider
ownership. Attempt identifiers also need to remain unique after their rows are
deleted so stale work cannot match a later provisioning attempt.

## What Changes

- Add versioned, generation-fenced ownership identity to warm-spare rows while
  preserving migrated legacy rows without ownership authority.
- Require the canonical three-part `provider:owner:resource` scope encoding.
- Retain attempt identifiers durably and authorize owned deletion only through
  the exact identity and row version.

## Impact

- Affected spec: `state-db`.
- Migration uses `migrate_vNEXT` / `verify_vNEXT_schema`; the integrator assigns
  the schema number when the batch folds. Restart the daemon after upgrading.
