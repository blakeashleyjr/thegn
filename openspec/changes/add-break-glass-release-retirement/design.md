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
remaining retirement requirement was absent. The per-run artifact does not
query remote tips or deterministically roll forward after a partial publish;
the durable ledger added below preserves intents and observed outcomes for
cross-run recovery. Receipt artifacts are still retained for 90 days.

## Durable external publication ledger

The two publication brokers CAS-update a dedicated repository branch under
`refs/heads/release-publication-ledger/`, keyed by a hash of the release tag.
The JSON record pins one manifest generation and immutable Homebrew/AUR
old-tip and candidate-tip intents. Each broker waits until both target intents
are present before pushing. Outcome writes use the same CAS branch and record
the observed tip; a new workflow can read the ref without downloading a prior
run's artifacts. Configure a repository ruleset for
`release-publication-ledger/*` that restricts updates to the workflow's
GitHub Actions identity. Both publisher jobs need `contents: write` for this
ledger ref; their deploy keys remain target-scoped.

The workflow source cannot create or verify repository rulesets. Without that
ruleset, the ref is not protected against other repository writers.
