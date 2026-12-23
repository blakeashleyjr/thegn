Verdict: implementation-ready

Changed:

- `openspec/specs/agent-orchestration/spec.md`: removed the legacy pipeline policy normalization requirement and its two scenarios. They described lowering pipeline stages and policy into the removed reserved workflow.
- `crates/thegn-core/src/config.rs`: updated the `Config::pipeline` field documentation to say the configured stage chart is empty by default, without claiming an automatic workflow projection or shipped chart.
- `.lane/commit-msg.txt`: replaced the stale message with a fix-up message for this THE-3968 pass.

Tests added: none. This pass changes only specification and documentation text; the prior implementation's tests were not changed.

Uncertainty: none about the edited wording or references. No build or test command was run, as required.

Ratchets: ran the requested script. It emitted many `ERROR` lines unrelated to these edits, including tracked files matching committed ignore rules, ignored-result and db-open violations in other files, and stale entries in API bypass, frontend-git, and CLI direct-connect ratchets. The script ended with `ratchets-done`; no ratchet allowlists or unrelated files were changed.

Deliberately not done: no tests or runtime code changes were made because this fix pass only removes obsolete workflow-projection claims from the spec and field documentation. Unrelated ratchet failures were left untouched.
