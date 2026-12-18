# Distribution

## ADDED Requirements

### Requirement: Package outputs derive from one deterministic release contract

The release renderer SHALL consume `packaging/release.json` as the source of
truth for archive naming/layout, enabled targets, manager templates, and output
paths. It SHALL render Homebrew, AUR, and nfpm deb/rpm metadata deterministically
and reject missing, unexpected, inconsistent, or unsafe artifact inputs.
Windows, Scoop, and winget SHALL remain explicitly disabled until a separate
accepted change enables and verifies their target artifacts.

#### Scenario: The same release inputs render identically

- **WHEN** the renderer receives the same tag, checksums, manifest, and templates
- **THEN** every output is byte-identical and belongs to the declared output set

#### Scenario: An undeclared artifact fails closed

- **WHEN** downloaded assets do not match the enabled target/checksum contract
- **THEN** packaging stops before rendering or publishing manager metadata

### Requirement: Release assets carry checksums and keyless provenance

The tag workflow SHALL upload the contracted archives/packages with checksum
assets and GitHub OIDC build-provenance attestations. Verification MUST NOT
depend on a long-lived artifact-signing private key, and package metadata MUST
resolve only assets produced for the same release contract.

#### Scenario: A release archive is verifiable

- **WHEN** a user verifies an uploaded archive with GitHub attestation tooling
- **THEN** the attestation identifies this repository's release workflow and
  its checksum matches the published checksum asset

### Requirement: Draft producer uploads preserve one immutable workflow generation

Every producer SHALL inspect the current GitHub Release asset inventory before
upload. A missing name MAY be uploaded; an existing name MAY be reused only
when GitHub's SHA-256 asset digest matches the local bytes. Missing or malformed
digest metadata for an existing intended name, duplicate inventory names, or a
digest conflict MUST fail closed. Uploads MUST NOT use replacement semantics;
a same-name race MUST fail without replacing the existing asset.

The release record SHALL bind the draft generation to the admitted tag object,
commit, trusted workflow revision, and workflow run ID. Package and manifest
producers MUST verify that identity before uploading. Re-running jobs in the
same workflow run MAY reuse exact matching assets because the run ID is stable
across attempts. A different workflow run MUST refuse a draft whose release
record names another generation.

#### Scenario: A same-run retry finds exact producer bytes

- **WHEN** a rerun sees an existing intended asset with the exact SHA-256
- **THEN** it skips that upload and uploads only absent names

#### Scenario: A draft contains an asset from a conflicting generation

- **WHEN** an existing intended asset's digest differs, or its release record
  binds another workflow run
- **THEN** the producer stops before replacing that asset or uploading later
  producer outputs

#### Scenario: GitHub reports an unusable asset inventory

- **WHEN** an intended existing asset has no valid SHA-256 metadata or the
  inventory contains duplicate names
- **THEN** the producer refuses to upload

### Requirement: Release publication is workflow-owned and serialized with producers

Build, release-publication, and external-publication runs for the same tag SHALL
share one concurrency group independent of operation and MUST NOT cancel an
active run. The normal transition from draft to published SHALL be performed
only by the protected `publish-release` workflow operation after it downloads
and verifies the exact manifest asset set and rechecks the signed manifest
against the successful release run and live annotated tag identity.

A replay for an already-published release MAY succeed only after the same full
verification and MUST make no release mutation. Missing, extra, mismatched, or
unverifiable assets or identity MUST fail closed. The `publish-release` job
MUST NOT upload, replace, or delete release assets. Manual GitHub UI publication
is break-glass: an owner MUST first stop all workflow runs for the tag and MUST
not resume or dispatch producers against the draft afterward.

GitHub reads on the release publication path SHALL retry recognized transient
API and transport failures with bounded backoff and clean download staging.
Terminal API failures and exhausted retries MUST stop publication. After an
ambiguous draft-to-published edit failure, the workflow SHALL reread the
verified release state before retrying the edit; it MUST treat a confirmed
published release as success and MUST retry the edit only while GitHub confirms
the release remains a draft. External publishers SHALL require a successful
read whose exact `isDraft` value is `false` before downloading release assets.

The checked-in release watcher SHALL poll the same workflow run ID, retry
transient `gh run view` failures, and stop when that completed run has any
conclusion other than `success`.

#### Scenario: Producer and publish operation target the same tag

- **WHEN** a build and `publish-release` are dispatched for the same tag
- **THEN** the shared tag concurrency group prevents them from executing at
  the same time, and a producer that starts after publication refuses the
  non-draft release

#### Scenario: A verified publication is replayed

- **WHEN** `publish-release` sees the exact release already published
- **THEN** it verifies the complete asset set and release identity, then exits
  successfully without changing the release

#### Scenario: Release identity or assets fail verification

- **WHEN** the signed manifest, live tag identity, or exact asset set is
  missing or inconsistent
- **THEN** the workflow refuses to publish

#### Scenario: A transient GitHub read recovers

- **WHEN** a release read fails with a recognized transient transport or API
  error and a later attempt succeeds
- **THEN** the workflow continues with that successful read of the same release
  or workflow run

#### Scenario: A publication edit response is ambiguous

- **WHEN** GitHub may have applied the draft-to-published edit but the client
  loses the response
- **THEN** the workflow rereads release state and succeeds if publication is
  confirmed, without issuing another edit

#### Scenario: A terminal read error or exhausted retry blocks publication

- **WHEN** a GitHub read returns a terminal error, retries are exhausted, or
  the release state is not exactly confirmed as published
- **THEN** the workflow stops before downloading assets or publishing externally

### Requirement: Release downloads have a selected aggregate byte budget

Before downloading release assets, the workflow SHALL validate each selected
asset against its existing per-asset limit and validate the selected total
against a 1 GiB aggregate limit. Pattern-filtered downloads SHALL count only
assets selected by those patterns; an unfiltered manifest download SHALL count
all listed release assets. The aggregate check MUST reject excess before the
download command runs.

#### Scenario: Selected assets exceed the aggregate budget

- **WHEN** each selected release asset is within its per-asset limit but their
  combined size exceeds 1 GiB
- **THEN** the workflow refuses the download before creating the package input
  set

### Requirement: Homebrew and AUR publication is protected and idempotent

Homebrew/AUR publication SHALL run only through the protected publication
environment after validating public-repository and narrowly scoped deploy-key
configuration. Homebrew publication SHALL run automatically after the verified
release publication operation succeeds, and MAY also be rerun through the
protected external-publication operation. The automatic `publish-release` path
SHALL durably approve and verify its Homebrew intent and outcome without
requiring an AUR intent. The paired `publish-external` operation SHALL approve
both target intents before either target is updated. AUR publication MAY remain
a separate manual dispatch. Publication SHALL publish the exact rendered
metadata, regenerate AUR
`.SRCINFO`, avoid exposing credentials through argv/logs/artifacts, and push
only when content differs. SSH endpoints SHALL match committed, reviewed
`known_hosts` keys. Failure MUST NOT alter/retract release assets and a same-tag
rerun MUST be idempotent.

Each successful target publication SHALL upload a credential-free,
machine-readable receipt artifact. The receipt SHALL bind the signed release
manifest digest, admitted tag/source identity, release workflow run and
attempt, publication workflow run and attempt, target, outcome, and exact old,
new, and observed external commit OIDs. It SHALL record each published
repository-relative path and the SHA-256 of its exact blob. Homebrew formula
and AUR PKGBUILD digests SHALL match signed manifest entries. The generated AUR
`.SRCINFO` digest SHALL match a workflow-run-bound sidecar from the exact
immutable artifact ID. Deploy keys MUST be removed before receipt generation,
and only the receipt may be uploaded after workspace cleanup. Receipt artifacts
are retained for 90 days; longer-term archival requires a separate policy.

Before either publisher materializes a deploy key, it SHALL reverify the signed
release manifest against the live approved annotated tag object and peeled
commit, and against the exact successful release workflow run, attempt, and
source commit recorded by the attestation. A mismatch MUST refuse publication.

#### Scenario: Published release identity has changed or cannot be verified

- **WHEN** the manifest signature, live annotated tag identity, or exact
  successful workflow run/attempt/source identity does not match
- **THEN** publication stops before deploy-key materialization and makes no
  package-manager update

#### Scenario: Missing setup blocks publication clearly

- **WHEN** a tap/package repository or deploy credential is absent
- **THEN** the protected job fails with a setup checklist before attempting a
  metadata push

#### Scenario: A rerun has no duplicate update

- **WHEN** published metadata already equals the rendered release output
- **THEN** the job performs no new commit and succeeds without changing assets

#### Scenario: Homebrew follows a verified release automatically

- **WHEN** the protected `publish-release` operation confirms a release is
  published
- **THEN** the protected Homebrew publisher verifies that release and updates
  the tap in the same workflow run without a second external-publication dispatch

#### Scenario: Automatic Homebrew publication records a standalone intent

- **WHEN** the protected Homebrew publisher runs as part of `publish-release`
- **THEN** it records and verifies its Homebrew intent and outcome without
  waiting for an AUR intent, while keeping the manifest identity and candidate
  bundle recoverable in the durable ledger

#### Scenario: A paired publication follows standalone Homebrew publication

- **WHEN** `publish-external` is dispatched after standalone Homebrew
  publication for the same verified release
- **THEN** it preserves the approved Homebrew intent, records the AUR intent,
  and requires both intents before either paired publisher updates a target

### Requirement: External publication outcomes are recorded as one resumable saga

During a `publish-external` operation, after both target publishers finish, the
workflow SHALL write a read-only cross-target ledger from their exact receipt
artifact IDs and explicit job outcomes. The ledger SHALL report `complete` only
when both receipts verify for the same tag, release manifest, source, and
publication workflow run. A
successful publisher receipt from an earlier attempt of the same workflow run
MAY be reused during a failed-job rerun; its original attempt SHALL remain
recorded. A missing receipt when the target was ready SHALL be `unknown` and
require reconciliation, even if the publisher reported a successful push.
Missing receipt MUST NOT be treated as unchanged or as proof that retry is safe.
The ledger SHALL remain credential-free and be retained as a workflow artifact
for 90 days. It MUST NOT modify release assets or automatically retry a target.

#### Scenario: Only Homebrew has a verified receipt

- **WHEN** Homebrew has a valid receipt and AUR has no receipt
- **THEN** the ledger reports partial publication and requires reconciliation

#### Scenario: A receipt is lost after a possible push

- **WHEN** a publisher was ready or reported a push but its receipt artifact is
  absent or unreadable
- **THEN** the ledger reports unknown remote state and does not infer unchanged

#### Scenario: A failed-job rerun reuses the earlier successful target

- **WHEN** Homebrew succeeded on an earlier attempt and AUR succeeds on the
  current retry attempt for the same workflow run
- **THEN** the ledger downloads both exact artifact IDs and records both receipt
  attempts against the same release manifest

#### Scenario: A verified external publication leaves a durable receipt

- **WHEN** Homebrew or AUR publication succeeds after its remote branch is
  verified
- **THEN** the publisher uploads a per-target receipt tied to the signed
  manifest and both workflow run identities, recording the target outcome and
  exact old/new/observed commit OIDs and each published path/blob digest
  without deploy credentials

#### Scenario: An external SSH host identity changes

- **WHEN** a publication endpoint presents an unknown or changed SSH host key
- **THEN** publication fails closed before modifying the external repository

### Requirement: A channel is advertised only after real rehearsal

Installation documentation SHALL advertise a package channel only after a
recorded real-release rehearsal has published (where applicable), installed on
a clean representative system, verified version/checksum/provenance, and tested
relevant upgrade/uninstall behavior. Template/render success alone MUST NOT be
treated as channel support.

#### Scenario: Generated Homebrew metadata is still pending

- **WHEN** the formula renders but the public tap install has not been rehearsed
- **THEN** docs mark the channel pending rather than presenting it as supported

### Requirement: Deferred managers have explicit product decisions

Windows Scoop/winget SHALL be considered only after Windows release artifacts
are enabled and green. Hosted apt/rpm repositories and crates.io publication
SHALL remain non-goals until a product decision accepts their operational and
workspace-publication costs; accepted work MUST be split into bounded tracked
changes. Package-manager publication SHALL use the stable channel only.

#### Scenario: A disabled manager cannot be published

- **WHEN** a manager or its target is disabled in the release manifest
- **THEN** renderer/workflow publication produces no output for that manager
