# Canonicalize pipeline roster identities

## Why

Pipeline rows still rely on strings whose spelling or path can vary. Issue
aliases can bypass duplicate admission or share an artifact directory, while
path aliases and moved worktrees can split one checkout across roster queries.
The existing issue-alias contract does not bind rows to the durable registered
worktree instance or define safe behavior for ambiguous legacy rows.

## Scope

Define and implement one canonical issue identity and one durable registered
worktree identity at the roster boundary. Resolve aliases before every roster
mutation, persist canonical identities alongside display and compatibility
metadata, migrate legacy rows without silently merging ambiguous identities,
and carry the identities through admission, artifact storage, attribution, and
all roster consumers. The contract covers CLI, HTTP/gRPC, MCP, and plugin
surfaces that can mutate or query pipeline rows.

This change does not make an arbitrary path a durable identity. A local path is
an alias for a registered worktree instance; filesystem canonicalization may
help resolve a live alias but cannot replace the registration ledger for a
vanished or remote worktree. Unresolved and ambiguous data remains explicitly
quarantined or compatibility-marked until an operator resolves it.

## Expected impact

Equivalent accepted issue and registered-worktree aliases converge before the
atomic admission transaction. Distinct provider/account identities remain
distinct. Duplicate checks, chunk scope, leases, UI grouping, automation,
filters, badges, and exit attribution consume canonical keys. New artifact
directories derive from the canonical issue identity, while existing artifact
paths remain readable during migration.
