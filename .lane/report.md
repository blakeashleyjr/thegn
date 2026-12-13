# THE-3138 build gate repair

## Gate failure: `test_shared_token_mode_requires_environment_secret`

**Cause:** The optional `access.shared_token = []` line was below `[limits.client.rx]`. TOML dotted keys are scoped to the current table, so uncommenting the option created `limits.client.rx.access.shared_token`; the test correctly failed when it looked for the root `config["access"]` table.

**Fix:** Moved the documented optional access setting above the first table header, leaving it in the root table context. The existing regression test exercises the uncommented setting and expects the root access table. Commit: `1844ccc37b` (`packaging/iroh-relay/config.toml.tmpl`).

**Verification:** `git diff --check` passed before the fix commit. No build or test command was run, as instructed. The supplied gate output lists no Clippy errors or Rust nextest failures; its sole failure is the packaging test above.

## Uncertainty

None about the reported failure or the TOML scoping fix. The central gate has not been rerun on this machine.
