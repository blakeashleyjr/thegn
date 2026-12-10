# THE-2901 build gate report

Fix commit: `ddfce5d78cb11c785f62af5bbde5a5f239732391` (`docs/help/ai-usage.md`).

## Help ratchet failure

- **Cause:** The lane added a relative Markdown link from the embedded AI usage help page to `../usage-source-review.md`. The current integration branch's `help_pages_are_reachable_and_links_resolve` ratchet rejects relative URL targets because the embedded help opener can only follow registered help pages or normalized absolute HTTP(S) URLs.
- **Fix:** Changed the source review link to the canonical HTTPS GitHub page for `docs/usage-source-review.md`. The review remains a repository document, while the embedded opener can now launch its URL.
- **Verification:** Inspected the gate implementation on `tg/lanes-trial` and ran `git diff --check`. No build or test command was run, as requested.

## Clippy

- **Result supplied:** No clippy errors were listed.

## macOS typecheck output

- **Unused workspace dependency warning (`thegn-plugin-sdk`, `Cargo.toml:266`):** No Cargo manifest is changed by this lane, so this warning is outside the lane's diff.
- **`libsqlite3-sys v0.40.0` custom build command failure:** The supplied output contains no build-script stderr or root cause. This lane changes no SQLite dependency or build configuration, so I cannot attribute it to this lane. It remains unresolved from the available evidence.

## Test commands

Not run, per instruction. The failing ratchet test is named above; the test itself was not changed or weakened.
