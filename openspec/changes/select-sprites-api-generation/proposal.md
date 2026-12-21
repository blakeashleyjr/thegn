# Select Sprites API generation per environment

Sprites 2 uses a versioned API contract on the shared `/v1` base, has a longer
startup contract, a streaming HTTP exec API, and lacks several Sprites 1
operations. Add an opt-in per-environment selector while preserving Sprites 1
defaults and request behavior. Make unsupported operations and API reachability
clear at the provider and doctor boundaries.

## Scope

- Select Sprites 1 or Sprites 2 from environment provider config.
- Implement Sprites 2 create, paged list, delete, one-shot exec, file write,
  and bounded file reads and directory listings over exec.
- Preserve retry delays and fail before unsupported endpoint requests.
- Report selected generation and bounded token reachability in doctor.
- Document and test the contract.

## Out of scope

- Migrating Sprites 1 sprites or tokens.
- Replacing Sprites 1 filesystem, proxy, or service signaling operations.
- Sprites 2 pricing changes and broader pane/session transport redesign.
