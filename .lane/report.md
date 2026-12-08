# THE-3085 build gate follow-up

## Clippy errors

- `crates/thegn-svc/tests/common/sprites_mock_support.rs`: Removing the trailing
  flush in the lane left the response-body write's error branch with only a
  redundant `return`. Replaced the branch with `let _ = stream.write_all(&resp);`;
  write failures remain ignored and there is no later work to skip.
- `crates/thegn-host/src/update_notice.rs`: The prerelease-label parser used a
  final `else { return None; }` after checking `alpha.`, `beta.`, and `rc.`.
  Rewrote the checks as chained `Option::or_else` calls ending in `?`.

## Failing tests

- None were listed by the gate.

## Verification and open questions

- `git diff --check` passed.
- Builds, clippy, and tests were not run, as instructed. The gate report did not
  include any additional failing tests or panic messages.
- No open questions.
