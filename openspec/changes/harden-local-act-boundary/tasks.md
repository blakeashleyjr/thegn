# Tasks

- [x] Mask implicit `.secrets` discovery and constrain credential admission.
- [x] Bind runner image overrides to the repository's digest pin.
- [x] Refuse retained containers and explicit action-cache reuse.
- [x] Cover dirty workflow and untracked local-action credential refusals.
- [x] Verify anonymous admission with missing, blank, and populated `.secrets`
      files, and reject credentialed runs with a modified tracked composite action
      (`missing-blank-and-populated-secrets-files-remain-anonymous`,
      `credential-modified-local-action-refused` in `test/act_guard.py`).
- [x] Document local-CI trust and isolation limits.
- [ ] Bind credentialed execution to an independently approved workflow and
      local-action revision; clean HEAD alone is not an approval identity.
- [ ] Integrate the shared THE-413 digest admission/update mechanism for this
      runner image; the current repository-local `.actrc` digest is self-admitted.
- [ ] Add cross-revision cache poisoning and failed/interrupted-run quarantine
      coverage. `--reuse` and action caches are refused, but there is no separate
      quarantine step for interrupted act runs.
- [ ] Define and verify the actual GitHub token permission class; the guard limits
      the secret name but cannot introspect scopes from a bearer token.
