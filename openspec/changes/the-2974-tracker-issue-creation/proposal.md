# Tracker issue creation

## Why

THE-2974 adds account-bound Linear issue creation for agent follow-ups.

## What Changes

- Extend the shared issue draft with parent and label fields.
- Resolve Linear labels and parent identifiers before creating an issue.
- Expose single-issue creation through the tracker CLI with a dry-run mode.

## Out of scope

- Multi-issue child batches and partial-batch recovery.
- Control API and MCP issue creation grants.
