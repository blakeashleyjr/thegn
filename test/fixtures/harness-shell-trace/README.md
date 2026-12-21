# Stock-harness shell entry-point trace (THE-2333)

The fixture uses a disposable checkout and a harmless stub delegate. The delegate never executes
commands, scrubs its environment, deduplicates by harness tool-use ID, serializes receipt writes,
and refuses recursion. Both Claude launchers require Claude Code 2.1.346 and use the generated
`PreToolUse` profile with `onFailure: "block"` and `--setting-sources user`.

The launcher creates a fresh private trace directory below `OUT` (or a temporary parent). Keep
raw logs private. The published verification summary redacts command inputs.

    ./run-claude.sh builtin|absolute|pipeline|alternate|subagent|edit|canary|failure
    ./run-claude-interactive.sh
    ./check-fail-closed.sh
    ./check-delegate.sh

Use `HOOK_MODE=observe` only for control runs; it does not make a routing claim. Failure-injection
regressions use `HOOK_FAIL_AT=event|delegate|receipt` through `check-fail-closed.sh`. Scenario
`canary` targets only `login-canary.txt` in the disposable checkout, never a real credential path.
It does not establish filesystem isolation for a same-user delegate. Successful native
authentication and native login protection require separate authorized verification.

The compatibility matrix, exact profile, known gaps, and required integration follow-up are in
`openspec/changes/add-command-authority/harness-compat.md`. Evidence is unqualified until the
authorized harness runs and sanitized summaries are saved in the THE-2333 integration handoff.
