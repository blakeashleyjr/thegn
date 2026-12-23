Verdict: partial

## Changes

- `crates/thegn-host/src/cmd/api.rs`: Added the six available ratchet counts to `dogfooding_ratchets` in API coverage JSON. Counts come from embedded ratchet files and ignore comment and blank lines. Added `coverage_json_reports_dogfooding_ratchet_counts` to check keys and current counts.
- `openspec/specs/capability-catalog/spec.md`: Documented JSON coverage counts and added a scenario for their presence.
- `docs/cli.md`: Mentioned dogfooding counts in the JSON coverage output.

## Tests added

- `coverage_json_reports_dogfooding_ratchet_counts`: checks that each available ratchet name has a JSON count and pins the current six values (295, 201, 153, 12, 3, 1).

No build or test command was run, per lane instructions.

## Uncertainty

- `crates/thegn-host/src/cmd/api.rs`: The `include_str!` paths resolve from `crates/thegn-host/src/cmd` to the six root `test/*.txt` inputs by four parent components. This was checked against the directory layout but could not be compiler-verified because builds are prohibited.
- The issue's `remote-zones` and `policy-const` inputs are not present in the worktree: no matching ratchet file or named source was found. Their counts therefore could not be added without inventing a data source.
- No release notes generator exists in this checkout. `scripts/release-alpha.py` only watches a workflow; `.github/workflows/release.yml` creates an empty draft and `RELEASING.md` directs maintainers to write the notes manually. Automatic release note quoting could not be implemented in the specified scope.

## Deliberately omitted

- `remote-zones` and `policy-const` counts: their source ratchets are absent.
- Release notes generator integration: there is no generator in this checkout to extend. Creating a new release notes generator would exceed the issue's scoped one-line change.
- The requested ratchet command completed and printed `ratchets-done`, but emitted many `ERROR` lines for unrelated existing stale entries and violations, including `api-bypass`, `frontend-db`, `frontend-git`, `cli-direct-connect`, `gui-direct-io` and `gui-route-literal`. These were not rewritten because they are unrelated shrink-only allowlists. No lint ratchet pass is claimed.
