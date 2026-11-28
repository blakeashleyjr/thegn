# Sandbox image publication

## Requirements

### Requirement: Admit one immutable publication source

The sandbox image workflow SHALL validate the destination tag before checkout,
build or registry login. A pushed publication tag SHALL resolve to the exact
commit selected by the event, and that commit SHALL be on the protected main
lineage before source code is built.

#### Scenario: Invalid destination tag

- **WHEN** a dispatch tag is empty, overlong, non-ASCII, option-like or outside
  the canonical OCI tag grammar
- **THEN** the workflow refuses it before checkout, build or registry login

#### Scenario: Publication tag changed after event admission

- **WHEN** the fetched tag's peeled commit differs from the event commit, or
  its annotated tag object changes before publication
- **THEN** the workflow refuses publication

### Requirement: Publish one generation from immutable subjects

The credential-free architecture builders SHALL build the admitted commit.
The serialized publisher SHALL push generation-qualified temporary references,
assemble the manifest only from the resulting immutable digests, and verify
that its Linux platform descriptors and child image configurations match the
expected amd64 and arm64 subjects.

#### Scenario: Destination changes during publication

- **WHEN** the destination tag digest differs from the value captured before
  publication
- **THEN** the workflow refuses promotion and retains the generation-qualified
  candidate for recovery

#### Scenario: Registry objects do not match the expected generation

- **WHEN** the manifest or either child cannot be re-read by digest or has an
  unexpected digest or platform
- **THEN** the workflow fails without reporting a successful publication

### Requirement: Persist a publication receipt

After digest and platform checks pass, the workflow SHALL retain a receipt
containing the repository, source commit and tree, workflow revision, run
generation, destination tag, and manifest and child digests. Emitted
attestations SHALL NOT be described as verified until their claims are checked
against an approved-source policy.

#### Scenario: Receipt identifies the published subjects

- **WHEN** a publication completes
- **THEN** its retained receipt names the exact manifest and both child digests
  produced by that run
