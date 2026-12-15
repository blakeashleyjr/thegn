# Tasks

- [ ] Add explicit per-scope reuse and compression policy to resolved config.
- [ ] Integrate exact reuse with verified caller identity, effective route and
      wire request; record origin and zero upstream charge on hits.
- [ ] Add derived-entry storage bound to source transcript and authorization
      scope, with purge/revocation fencing across in-flight completions.
- [ ] Integrate compression at dispatch with complete-context token bounds,
      ceiling handling, tool pairing, and opaque-byte preservation.
- [ ] Add gateway fixtures for tenant isolation, permission/config/model
      changes, mutable tools, invalidation races, and context ceilings.
- [ ] Add authorized reversal availability and UI reasons, then record saved
      token evidence and unsupported cases in the issue handoff.
