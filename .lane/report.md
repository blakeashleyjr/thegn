# THE-3027 gate follow-up

## Gate findings

The supplied gate output had empty sections for Clippy errors, failing tests,
panic messages, and new smoke failures. No specific gate failure could be
matched to this lane's changes.

## Review fix

- `crates/thegn-core/src/seatbelt_probe.rs`: the
  `probe_contradictory_observation_fails_regardless_of_order` regression test
  only put the successful duplicate before the failed duplicate. It now checks
  both orders for both `Allowed` and `TimedOut`, matching the test name and
  fail-closed verdict behavior. The verdict implementation already rejects
  either ordering.

## Verification and open questions

- No build, lint, or test command was run, as instructed.
- `git diff --check` was used for whitespace validation.
- The central gate diagnostics were not present in the request. If failures
  were omitted from the pasted output, their causes remain unknown.
