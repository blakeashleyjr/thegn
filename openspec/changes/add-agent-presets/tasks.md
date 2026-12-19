# Tasks

One task maps to each WS11 P1 and P2 item in this change. These are contract tasks; implementation remains
with the owning programme items. Tick each item when its implementation merges.

## P1: preset contract and launch foundations

- [ ] WS11-P1-02: Define the schema and parser contract for data-only agent presets.
- [ ] WS11-P1-03: Define preset field evidence and report-only behavior for unverified fields.
- [ ] WS11-P1-04: Define preset layering and replacement semantics for shipped, user-file, and inline data.
- [ ] WS11-P1-05: Define repository preset prohibitions and per-key repository clamp classes.
- [ ] WS11-P1-06a: Define the writable agent state and read-only executable configuration split.
- [ ] WS11-P1-06b: Define host-created placeholders and private per-worktree shadows for executable config.
- [ ] WS11-P1-06c: Define Landlock grants and `ExecConfigUnprotectable` refusal behavior.
- [ ] WS11-P1-07: Define the shared `plan_agent_launch` nesting rule and verified outer-boundary condition.
- [ ] WS11-P1-08: Add the `agent-presets.md` help page and its registry/documentation contract.

## P2: preset launch behavior and evidence

- [ ] WS11-P2-01: Apply presets only to `[[agents]]` and `[[tools]]` launches.
- [ ] WS11-P2-02: Drive provider login sync critical files from preset data.
- [ ] WS11-P2-03: Apply preset environment and credential bindings without repository-defined presets.
- [ ] WS11-P2-04: Report launch exposure within backend manifest and truth-word evidence.
- [ ] WS11-P2-05: Define supported preset credential modes and their evidence requirements.
- [ ] WS11-P2-06: Disable an agent's own sandbox only behind an enforced, verified outer boundary.
- [ ] WS11-P2-07: Record preset verification evidence and report-only status.
- [ ] WS11-P2-08: Specify private or reviewed read-only cache treatment and separate shared writable grants.

## Validation

- [ ] Run `openspec validate --all --strict` when the implementation lane's validation environment permits it.
