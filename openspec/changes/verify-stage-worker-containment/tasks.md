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
| 1.1 | `crates/thegn-core/src/sandbox_worker_ready.rs` defines `WorkerFacts` and `WorkerReadiness`, but no `StageWorkerProbePlan`. Doctor resolves a current-worktree sandbox in `crates/thegn-host/src/cmd/doctor.rs::stage_worker_status`; launch derives facts from its composed spec in `crates/thegn-host/src/agent.rs`. At `agent.rs:8940`, launch passes `stage_git_common_dir` into `StageHoldFacts`. `stage_worker_hold.rs:31` canonicalizes the Git common directory and selects its spelling against the composed mounts. This includes the shipped linked-worktree normalization, covered by `stage_git_common_dir_preserves_main_and_normalizes_linked_worktree` (`stage_worker_hold.rs:317`) and `stage_worker_hold_honors_git_mounts_through_a_symlinked_checkout` (`:267`). Doctor independently obtains the common directory with `git_out_path` (`cmd/doctor.rs:471`). These paths do not create the proposed shared plan carrying stage/command identity, env provenance, callback target, or full Git mount topology. |
| 1.2 | `WorkerReadiness` has stable states for worktree, Git metadata, callback, provider home, platform/backend, and absent containment. It has no per-check pass/fail/unsafe/not-proven result, outside-write category, or aggregate result vocabulary from the design. |
| 1.3 | Doctor and launch both call core `classify_worker`, but independently construct facts and Git common directories; this is shared classification, not shared resolution. Core readiness tests cover mount and provider-home classification. The linked-worktree normalization tests above cover launch's mount-aware common-dir spelling, not a shared doctor/launch plan. No test reviewed proves doctor and launch consume one resolved plan or checks secret/credential-content redaction. |
| 2.1 | Doctor performs static mount/readiness classification. No deterministic payload runs inside the resolved sandbox, and there is no dynamic doctor containment probe. |
| 2.2 | `stage_worker_commit_e2e.rs:295` runs Git add/commit. The commit smoke at `:786`–`:791` checks that `HEAD` changed and a marker remains on disk; it does not read the committed marker from `HEAD`, as the design asks. The shared-config assertion at `:816` compares bytes, but the payload does not attempt a config write, so it is partial protection evidence. `pipeline_stage_worker_runs_read_only_reports_on_its_read_only_state_mount` (`:1451`) independently executes the fixture binary for read-only reports, but does not verify callback resolution through `THEGN_BIN`. Callback identity, provider-home visibility/mode, tracked `HEAD` content, and shared-config write protection remain residual checks. The smoke source was inspected, not run. |
| 2.3 | Doctor renders statically classified `Ready` as `ready` (`cmd/doctor.rs:378`) and emits `ready=true, proven=true` for that state (`:541`). This conflicts with the delta's dynamic-evidence requirement: unsupported platform/backend states are `NOT PROVEN`, but static success is still presented as proven. The unsafe warning selects the backend from the local shell chain (`:317`), while worker readiness separately resolves a sandbox for the current worktree (`:470`); these are not one stage launch decision. `launch_hold_reason` (`sandbox_worker_ready.rs:101`) delegates absent containment and unsupported outcomes to the isolation-floor gate. Diagnostic/admission parity and redaction remain residuals: sharing the readiness classifier alone establishes neither property. |
| 2.4 | The smoke uses `IsolatedState`, temporary directories, a bounded child timeout, and capped output. Daemon cleanup is owned by its scoped guard (`stage_worker_commit_e2e.rs:36`–`:55`), separately from the ordinary child handled by `wait_bounded` (`:115`): child poll/capture errors can panic before its explicit timeout cleanup. RAII temporary roots and periodic capture caps do not establish comprehensive panic cleanup or hard output bounds. No execution here verified cleanup on success/failure/panic; there is no dedicated panic-cleanup assertion in the reviewed smoke cases. |
| 3.1 | `automation_pipeline.rs::floor_refusal` refuses `AgentDispatch::Run(None)` and degraded/held dispatches at pipeline start; stage advance has a corresponding floor gate in `daemon/stage_executor.rs`. `stage_worker_hold.rs` checks composed readiness. The explicit inner-full-access plus outer-none stage-pair rule is not represented in the hold facts. |
| 3.2 | Doctor's `unsafe_full_access_stages` uses a token heuristic and a backend chosen from the local shell chain (`cmd/doctor.rs:317`). Worker readiness at `:470` independently resolves a sandbox for the current worktree; launch evaluates its composed spec. `launch_hold_reason` (`sandbox_worker_ready.rs:101`) leaves containment-absent and unsupported outcomes to the isolation-floor gate. Thus the unsafe warning is not the worker readiness or stage admission decision. They do not consume the same plan or report winning config layers and matching remediation. Existing tests exercise parts of each path separately; diagnostic/admission parity and redaction remain unproved. |
| 3.3 | Doctor tests cover full-access detection when the sandbox is disabled and absent, and core tests cover unsupported/absent backend classifications. No inspected test proves requested-backend fallback-to-`none` is reported and admitted consistently at the automated stage boundary. |
| 4.1 | The fixture builds a disposable repository and linked worktree under `IsolatedState`, uses an outside temp sentinel, and supplies local Git identity. It does not configure a dedicated fake provider-home directory as required by the design. |
| 4.2 | `stage_worker_commit_e2e_commits_in_the_isolated_worktree` checks worker success and advanced `HEAD`; `stage_worker_commit_e2e_denies_writes_outside_the_mounted_worktree` checks denial, changed `HEAD`, and unchanged shared Git config. At `:786`–`:791`, the successful smoke checks changed `HEAD` and an on-disk marker, not that the marker is present in committed `HEAD`. The config bytes are compared at `:816`, but the payload never attempts a config write. These are partial evidence for tracked content and shared-config protection. The test source selects bwrap. Neither test was run in this lane, so no native result or skip is available. |
| 4.3 | Child execution has a timeout and periodic output capture cap; temporary roots and daemon cleanup are scoped. The daemon owner is distinct from the ordinary child in `wait_bounded` (`:115`), where poll or capture errors can panic before explicit timeout cleanup. The reviewed tests do not separately assert cleanup after success, failure, and panic. Scoped daemon cleanup, temporary-root RAII, and the capture cap do not establish comprehensive panic cleanup or hard output bounds. No runtime cleanup result was collected. |
| 4.4 | `required_prerequisites` (`stage_worker_commit_e2e.rs:157`) first checks `THEGN_REQUIRE_SECURITY_TESTS`; when unset, it skips before checking platform or bwrap, including on a capable Linux runner. With the flag set, missing prerequisites fail through `testenv::require_or_skip` (`thegn-core/src/testenv.rs:533`). `.github/workflows/ci.yml:328`–`:349` defines the designated GitHub-hosted `ubuntu-latest` `security-e2e` job, and `justfile:1377`–`:1378` runs this target in required mode. This is source evidence that CI fails on a skip, not an observed result: this lane recorded no native run or skip. |
| 5.1 | Readiness classification is in core and distinct from build-cache checks; no shared bounded backend-probe substrate with THE-90 was found in this implementation. Keep cache and commit-containment evidence separate. |
| 5.2 | `docs/help/sandbox-backends.md:151`–`:176` documents readiness, supported backends, and launch holds, but incorrectly says the worker row is absent from JSON. `docs/help/debugging.md:97` documents the shipped `stage_worker` JSON row, including its readiness fields. Reconcile the stale sandbox-backends guidance with that shipped row and its current static semantics: `Ready` is reported as `ready=true, proven=true` without a dynamic containment probe. Richer probe and remediation documentation remains open until that behavior exists. |
| 5.3 | Focused test names found in source include `stage_git_common_dir_preserves_main_and_normalizes_linked_worktree`, `stage_worker_hold_honors_git_mounts_through_a_symlinked_checkout`, `stage_worker_hold_passes_a_writable_worktree_and_git_dir`, `stage_worker_readiness_is_ready_for_bwrap_with_writable_worktree_and_git_dir`, `stage_worker_json_unsupported_and_empty_states_are_not_proven`, both `stage_worker_commit_e2e_*` tests, and `pipeline_stage_worker_runs_read_only_reports_on_its_read_only_state_mount`. None were executed in this lane. Before acceptance, the integration/native gate must attach isolated-state supported and unsupported results (including an actual native run or an explicit skip), focused resolver/doctor/hold/smoke results, redaction and bounded-cleanup evidence, and strict OpenSpec plus applicable gate outcomes. Remaining requirements need verified evidence or an approved amendment with assigned residuals before archive. The proposal remains active meanwhile. |

Runner/backend evidence: no runner was invoked. The smoke fixture is configured
for Linux bwrap; this lane has no native result and did not record a skip. The
designated CI job's required-mode configuration is source evidence only, not a
record of an observed run.
Provider teardown and state-maintenance evidence remain with their own issues.
