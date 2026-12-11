# Tasks

**Active snapshot: 0/7.** This change is a design rewrite only. The implementation
tasks remain blocked until the model-proxy request contract and harness delivery
contract are accepted.

## 1. Accept current boundaries

- [ ] 1.1 Specify `Harness::skill_layout()` as the current native file-delivery
      seam and name any future managed request/injection boundary in the accepted
      harness and proxy contracts; keep skill injection out of the proxy absent
      that contract and prohibit any second interception path.

## 2. Package catalog and pins (thegn-core, thegn-host)

- [ ] 2.1 Choose the remote catalog transport, source trust policy, metadata
      schema, and size limits; add validation for path-safe names, semver,
      metadata, and content digest with invalid-input tests.
- [ ] 2.2 Define store migration and cache retention, then add explicit
      install/upgrade/uninstall operations with exact `(name, version, digest)`
      pins. Test install-only cache writes, no implicit fetch/cache on listing,
      selection, or launch, and resolution that never floats.

## 3. Deterministic selection and managed delivery

- [ ] 3.1 Implement pure selection over bounded context, resolved scope, pins,
      and policy; test stable `(name, version, digest)` ordering and scope/policy
      exclusions without network or persistence effects; keep embedded skills
      separate from remote install/cache state.
- [ ] 3.2 Implement remote managed delivery as default-off through the single
      accepted seam. Test AI-disabled and passthrough no-op behavior, unchanged
      route forwarding relative to the normal registry-off baseline, stale
      managed-content removal before launch, and that package code is never
      executed.

## 4. Reconcile and verify

- [ ] 4.1 Reconcile the accepted base spec, `docs/help/skills.md`, root `tasks.md`,
      and Linear status; archive this active change only after implementation
      and all acceptance checks complete.
- [ ] 4.2 Run scoped Mac-bridge check, clippy, and targeted tests for every
      changed crate. Do not run local cargo/just/nix builds.
