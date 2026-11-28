# Design — break-glass release retirement

The `retire-release` workflow is the only automated path that removes a GitHub
Release. It runs only on `main` and uses the dedicated `release-retirement`
environment as the policy approval boundary. It shares the release workflow's
tag-scoped concurrency group, so retirement cannot overlap a producer or
publication run for that tag. The operator must type the exact tag-specific
confirmation. The tested script resolves the release by tag,
checks its ID and tag name, refuses a draft, and deletes the release through
the release-ID API without deleting the Git tag.

The release build workflow remains unable to invoke this script. It preserves
its create-if-absent behavior and refuses published releases. Repository setup
must configure required reviewers on `release-retirement`; workflow YAML alone
cannot enforce that setting.

## Scope review

Compared with `origin/main` at `86ead72ccd74ae50124a2a7a691bc1df3b2befed`,
`.github/workflows/release.yml` and `packaging/release.py` already contain
digest-checked no-replacement uploads, generation binding, exact manifest
verification, and a per-run cross-target saga artifact. The prior handoff's
remaining retirement requirement was absent. Saga reconciliation is still not
implemented: the ledger exposes partial/unknown outcomes but does not query
remote tips and deterministically roll forward or persist a cross-run recovery
record. Existing receipt artifacts are retained for 90 days.
