# Tasks

## 1. Shared resolution and result model

- [ ] 1.1 Extract a redacted `StageWorkerProbePlan` from the production
      stage-worker resolver, covering stage agent/command identity, env provenance,
      provider homes, callback binary, inner isolation, outer backend, worktree, and
      Git mount topology.
- [ ] 1.2 Define typed pass/fail/unsafe/not-proven subresults and stable failure
      categories for worktree, Git metadata, callback, provider home, containment,
      and platform/backend support.
- [ ] 1.3 Add unit tests proving doctor and launch consume the same resolved plan
      and that secrets/credential contents are redacted.

## 2. Doctor probe

- [ ] 2.1 Add a non-billable deterministic payload that exercises the resolved
      containment without launching an agent/provider or making network calls.
- [ ] 2.2 Verify worktree writes, Git add/commit/HEAD, callback executability,
      provider-home visibility/mode, shared-config protection, and denial of one
      purpose-created outside path.
- [ ] 2.3 Render each failure category and remediation separately in doctor;
      host-only/static evidence and unsupported platforms must read `not proven`,
      never healthy.
- [ ] 2.4 Bound probe runtime/output, use isolated Git identity and temp roots,
      and clean up on every exit path.

## 3. Unsafe-pair enforcement

- [ ] 3.1 Detect an inner full-access harness paired with resolved outer backend
      `none`/uncontained during automated stage admission.
- [ ] 3.2 Put that stage on an infrastructure hold before launch and make doctor
      report the same decision, winning config layers, and remediation.
- [ ] 3.3 Add precedence/fallback tests so a requested backend that degrades to
      `none` cannot be reported or admitted as contained.

## 4. Linux/bwrap end-to-end smoke

- [ ] 4.1 Build a disposable repo plus linked worktree fixture with isolated
      fake home/provider home, explicit Git identity, and a narrow outside sentinel.
- [ ] 4.2 Run the real bwrap composer and prove `git add`, `git commit`, and
      tracked `HEAD` state succeed while the sentinel write fails.
- [ ] 4.3 Prove temp paths and probe processes are cleaned after success, failure,
      and panic; never derive destructive targets from a user home or repository.
- [ ] 4.4 Make unsupported local runs explicit skips/not-proven while the
      designated Linux containment CI lane fails if bwrap proof cannot execute.

## 5. Integration and evidence

- [ ] 5.1 Reuse bounded backend-probe plumbing with THE-90 where practical, but
      keep compiler-cache and commit-containment results independent.
- [ ] 5.2 Document doctor output, unsafe admission behavior, supported platforms,
      and remediation without exposing credential material.
- [ ] 5.3 Run focused core/host doctor, stage-resolution, sandbox, and smoke tests;
      strict OpenSpec validation; and the normal repository gate under isolated
      state/runtime directories.

## Qualification evidence (THE-2457)

Source review only; no Rust tests, smoke tests, builds, or repository gate were
run in this lane. The implementation names below are the landed interfaces,
not the proposal's planned `StageWorkerProbePlan` or typed probe-result model.
Keep the tasks open until the residuals are resolved and runtime evidence is
recorded.

| Task | Current evidence and residual |
| --- | --- |
| 1.1 | `crates/thegn-core/src/sandbox_worker_ready.rs` defines `WorkerFacts` and `WorkerReadiness`, but no `StageWorkerProbePlan`. Doctor resolves a current-worktree sandbox in `crates/thegn-host/src/cmd/doctor.rs::stage_worker_status`; launch derives facts from its composed spec in `crates/thegn-host/src/agent.rs`. There is no shared plan carrying stage/command identity, env provenance, callback target, or the full Git mount topology. |
| 1.2 | `WorkerReadiness` has stable states for worktree, Git metadata, callback, provider home, platform/backend, and absent containment. It has no per-check pass/fail/unsafe/not-proven result, outside-write category, or aggregate result vocabulary from the design. |
| 1.3 | Doctor and launch both call core `classify_worker`, but independently construct facts; this is shared classification, not shared resolution. Core readiness tests cover mount and provider-home classification. No test reviewed proves doctor and launch consume one resolved plan or checks secret/credential-content redaction. |
| 2.1 | Doctor performs static mount/readiness classification. No deterministic payload runs inside the resolved sandbox, and there is no dynamic doctor containment probe. |
| 2.2 | `stage_worker_commit_e2e.rs` contains commit and outside-sentinel smoke cases; the denial case also compares shared `.git/config` before and after. It does not dynamically check callback execution or provider-home visibility/mode. The smoke source was inspected, not run. |
| 2.3 | Doctor has separate text for readiness categories and marks unsupported platform/backend `NOT PROVEN`; JSON has `ready` and `proven` flags and an `unsafe_full_access` list. This is partial: there is no `unsafe` subresult or category-specific bounded remediation model, and the unsafe heuristic does not share stage launch resolution/provenance. |
| 2.4 | The existing smoke uses `IsolatedState`, temporary directories, a bounded child timeout, and capped output. RAII cleanup is present, but no execution here verified cleanup on success/failure/panic; there is no dedicated panic-cleanup assertion in the reviewed smoke cases. |
| 3.1 | `automation_pipeline.rs::floor_refusal` refuses `AgentDispatch::Run(None)` and degraded/held dispatches at pipeline start; stage advance has a corresponding floor gate in `daemon/stage_executor.rs`. `stage_worker_hold.rs` checks composed readiness. The explicit inner-full-access plus outer-none stage-pair rule is not represented in the hold facts. |
| 3.2 | Doctor's `unsafe_full_access_stages` uses a token heuristic and no-resolved-backend condition. Launch readiness and doctor diagnostics do not consume the same plan or report winning config layers and matching remediation. Existing tests exercise parts of each path separately. |
| 3.3 | Doctor tests cover full-access detection when the sandbox is disabled and absent, and core tests cover unsupported/absent backend classifications. No inspected test proves requested-backend fallback-to-`none` is reported and admitted consistently at the automated stage boundary. |
| 4.1 | The fixture builds a disposable repository and linked worktree under `IsolatedState`, uses an outside temp sentinel, and supplies local Git identity. It does not configure a dedicated fake provider-home directory as required by the design. |
| 4.2 | `stage_worker_commit_e2e_commits_in_the_isolated_worktree` checks worker success and advanced `HEAD`; `stage_worker_commit_e2e_denies_writes_outside_the_mounted_worktree` checks denial, committed `HEAD`, and unchanged shared Git config. The source selects bwrap. Neither test was run in this lane, so no native result or skip is available. |
| 4.3 | Child execution has a timeout and output cap; temporary roots and daemon cleanup are scoped. The reviewed tests do not separately assert cleanup after success, failure, and panic. No runtime cleanup result was collected. |
| 4.4 | `required_prerequisites` skips unsupported/non-Linux local runs unless `THEGN_REQUIRE_SECURITY_TESTS=1`, when unavailable prerequisites fail. The designated CI environment and its observed bwrap result were not available to this source-only review. |
| 5.1 | Readiness classification is in core and distinct from build-cache checks; no shared bounded backend-probe substrate with THE-90 was found in this implementation. Keep cache and commit-containment evidence separate. |
| 5.2 | Doctor text/JSON expose readiness and remediation hints in source. No reviewed help/spec update documents the richer proposal behavior, winning config layers, or supported dynamic-probe matrix because that behavior is not implemented. |
| 5.3 | Focused test names found in source include `classify_ready_for_a_linked_worktree_with_rw_worktree_and_git_dir`, `stage_worker_hold_passes_a_writable_worktree_and_git_dir`, `stage_worker_readiness_is_ready_for_bwrap_with_writable_worktree_and_git_dir`, `stage_worker_json_unsupported_and_empty_states_are_not_proven`, and both `stage_worker_commit_e2e_*` tests. None were executed. Strict OpenSpec validation could not start because its executable is missing; the normal repository gate and runtime checks remain unrun under the lane's no-build/no-test constraint. |

Runner/backend evidence: no runner was invoked. The smoke fixture is configured
for Linux bwrap; this lane has no native result and did not record a skip.
Provider teardown and state-maintenance evidence remain with their own issues.
