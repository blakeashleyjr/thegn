# Tasks

- [x] Mask implicit `.secrets` discovery and constrain credential admission.
- [x] Bind runner image overrides to the repository's digest pin.
- [x] Refuse retained containers and explicit action-cache reuse.
- [x] Cover dirty workflow and untracked local-action credential refusals.
- [x] Document local-CI trust and isolation limits.
- [ ] Bind credentialed execution to an approved workflow and local-action revision.
- [ ] Integrate the THE-413 digest admission/update mechanism for this runner image.
- [ ] Add cross-revision cache poisoning and failed/interrupted-run quarantine coverage.
- [ ] Define and verify the actual GitHub token permission class; the guard limits
      the secret name but cannot introspect scopes from a bearer token.
