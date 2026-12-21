# Tracker issue creation

## Why

THE-2974 adds account-bound Linear issue creation for agent follow-ups.

## What Changes

- Extend the shared issue draft with parent and label fields.
- Resolve the selected Linear team, assignable team labels, and parent before mutation.
- Expose single and bounded parent-and-children creation with dry-run output.
- Add the `issues.create` control route and MCP tool behind the tracker-write grant.
- Add `issue tracker close`, which marks Done before posting an optional comment.
- Sanitize untrusted title and body text and cap body-file reads before allocation.
