# SMOKE-TRIAL gate report

No `cargo`, `just`, `nix`, `rustc`, build, or test command was run on this machine, per the lane restriction.

## Clippy

The supplied central-gate output contains no clippy diagnostics. There is no clippy error to attribute or fix.

## Nextest

- `thegn-host::bin/thegn hydrate::tests::local_repo_presence_recognizes_nested_worktrees_and_plain_directories` failed at `assert!(!local_repo_presence(&nested))`. Neither `crates/thegn-host/src/hydrate.rs` nor `crates/thegn-host/src/hydrate_tests.rs` is changed by this lane, and `tg/lanes-trial` has the same test and implementation. The probe walks from the fixture directory through every ancestor looking for `.git`; the observed `true` means the temporary fixture was created beneath a directory containing a `.git` marker (likely because of the VM's temp-directory placement). This is outside the lane diff, so it was left unchanged. The exact temp path from the failed VM run is unavailable, so that placement explanation is an inference from the implementation and assertion.
- `thegn-svc::sprites_lifecycle sprites_lifecycle_second_reattach_reuses_sprite` failed at the `ExecFrame::Exit(0)` assertion. Neither the test, its fake server, nor the provider implementation is changed by this lane; `tg/lanes-trial` has the same test and fake. The fake's reattach path sends stdout and a JSON exit control frame, while the provider's existing frame decoder handles JSON exit controls. The gate output does not identify which loop iteration failed or capture its frames, so the precise failure cause cannot be established from the supplied evidence. This is unrelated to the lane diff and was left unchanged.

## Smoke failures in the supplied release log

The smoke log reports the pre-fix behavior. The lane contains the following fixes; no check was removed or weakened.

- **Public refusal messages were hidden by generic error redaction (code was wrong):** the PR queue disabled message; public-share guard; invalid `--reach`; session/attach/list/wait/split/open/close daemon refusals; dispatch status, wait, stage-artifact, completion-evidence and chunk-scope refusals; and session stage/resume preflight refusals. These paths now use typed public refusals or fixed safe messages with validated row/chunk identifiers. Arbitrary errors still use the generic message, preserving redaction of paths and internal details. `daemon refuses a symlinked socket parent` had the same cause; the code now emits a fixed refusal derived from socket-parent metadata.
- **Landing and sweep cascade (fixture was wrong):** `drain advanced the target`, the landed-row/grace-period checks, sweep and Docker ownership checks, manual-land bookkeeping checks, and closed-stdout land/drain checks all depended on successful landings. The smoke fixture now configures an executable `true` gate for those successful paths, exercising landing and sweep after the current gate policy. The Docker and sweep failures were downstream of the absent landed row.
- **Default-config integrate expectation (expectation was wrong):** `default-config integrate lands without a gate command` and `default-config integrate advanced the target` expected an untrusted landing. The smoke check now expects the fail-closed refusal without a gate or matching trusted attestation and verifies that the target remains unchanged.
- **Stable-channel expectations (expectation was wrong):** `stable channel refuses an experimental verb (host)`, `the refusal names the dev channel`, and the old doctor feature report assumed host inventory and safe-loopback transport were still dev-only. Smoke now checks graduated host support, the dev-only Lead refusal, and stable remote support.
- **Stage-worker gate expectations (expectation was wrong):** `stage worker's artifact is tracked and its report verifies` treated a worker's own gate claim as a trusted attestation. Smoke now checks the artifact and report, then expects verification to reject completion without a trusted attestation. The corresponding unforced `done` check still requires the trusted gate.

The named failure groups above account for the smoke failures in the supplied log. The VM smoke run could not be repeated here; the verifier still needs to confirm the updated fixtures and expectations.

## Open questions

- Capture the VM's temp directory and received frames if either unrelated nextest failure needs follow-up on `tg/lanes-trial`.
- No central gate was rerun locally, as instructed.
