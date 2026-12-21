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
The JSON record pins one manifest generation, each exact destination repository
and full branch ref, immutable old and candidate tips, candidate Git bundles,
and an append-only observation history. Each broker validates candidate bytes
before making the intent eligible and waits until both target intents are
present before pushing. Outcome writes use the same CAS branch; a new workflow
can recover candidate objects and observations without a prior Actions run.

The publication jobs require a dedicated ledger writer token and verify the
active `release-publication-ledger/*` ruleset before publishing. The ruleset
must require create, update, delete and non-fast-forward restrictions, with
bypass limited to the configured writer actor. The token's repository-wide
contents permission is not ref-scoped by GitHub, so the ruleset setup must also
prevent that actor from writing any other source ref. The external deploy keys
remain scoped to their respective package repositories. Repository setup is
still a prerequisite; an absent or mismatched ruleset makes both brokers fail
closed.
