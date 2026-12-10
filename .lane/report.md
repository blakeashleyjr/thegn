Verdict: source-corrected; build gate not rerun per instruction.

## Gate results

- Clippy: no errors were listed in the supplied gate output.
- `platform_ratchet_tests::hostile_pane_output_corpus_is_ratchet_pinned`: failed because THE-2930 moved `hostile_pane_output_corpus_is_filtered_and_bounded` from `emulator.rs` into `queries.rs`, while the ratchet still searched only `emulator.rs`. The lane removed the old pin, so the allowlist was empty without the required `# RATCHET-EMPTY` marker. Updated the ratchet to locate the test in `queries.rs` and pinned that path in `test/terminal-hostile-corpus-ratchet.txt`; the guard still fails if the regression test is removed or renamed.

## Verification and uncertainty

- `git diff --check` passed.
- Did not run Cargo, just, nix, rustc, builds, or tests, as instructed. The corrected ratchet has not been rerun locally.
- The supplied gate output reports no other errors or failing tests. Current `tg/lanes-trial` source confirms the prior `emulator.rs` location; this lane's merged source moves the test into `queries.rs`.
