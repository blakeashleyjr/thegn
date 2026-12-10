# THE-2387 gate report

## Reviewer findings

1. **Already resolved in the lane.** The first retention help edit grouped the file sweep as an alternative database action, obscuring pass order. `b99a00590dbf754c3d01fe117207388b1ed2132b` separates the state-file sweep, row retention, and database reclamation action, in the code's order.
2. **Already resolved in the lane.** The earlier wording implied a 500-entry cap regardless of listing completeness and omitted bounded/truncated scan behavior. The lane follow-up documents 500 as a complete-listing target, the shared 256-delete budget and examples (1,024 fresh notes leave 768 then 512), age retention on a truncated scanned subset, the 4,096-entry per-store limit, and one extra truncation probe. OpenSpec has the matching requirement/scenario. The changelog is outside this lane's scope; the integrator still needs to carry this correction to `CHANGELOG.md:1209`.
3. **Already resolved in the lane.** Help had denied TTL-driven cadence for both scanners. The follow-up distinguishes LOC's quarter-TTL backstop with a 60-second floor and due background Git-state rechecks from disk's fixed ten-minute backstop and planner TTL. The config example and Home Manager disk description now agree, and OpenSpec/help describe the actual behavior.
4. **Partially fixed; external handoff write blocked.** This report now gives the actual lane 1 stub (`b092c230f6ca5cfa23d4402ebbd1b6821b70aad4`), the full retention commit (`76abe2ed20f4d7b9e8e452fb89a87aa9855963aa`), and the implementation commit (`7f5767746ad92d5aa4752f673a6c11624f47eae5`). I could not update the per-worktree issue handoff: its required directory under `/home/blake/.local/state/thegn/worktrees/` is read-only in this environment. The existing `self-maintaining-state` delivery entry remains active. The integrator should copy these references into the handoff, attach clean-database and docs gate evidence, and only then consider delivery completion.

## Verification and open items

- No build or test command was run, per request. The supplied findings are reviewer findings; no concrete compiler errors or failing-test output was included in this task.
- `CHANGELOG.md:1209` remains for the integrator to correct because this lane excludes changelog edits.
- The external handoff update and clean-database/docs gate evidence remain pending at integration.
