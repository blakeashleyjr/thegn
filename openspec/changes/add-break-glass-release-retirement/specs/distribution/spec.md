## ADDED Requirements

### Requirement: Published release retraction is a separate break-glass operation

Retraction of a published GitHub Release SHALL be available only through a
dedicated manually dispatched workflow on the protected `main` ref. The job
SHALL require approval from the `release-retirement` environment, exact typed
confirmation `RETRACT <tag>`, and a currently published release matching the
requested tag. It MUST refuse draft releases, leave the Git tag intact, and
record the attempted operation in the workflow audit log. Ordinary build,
retry, publication, and external-publication operations MUST NOT retract a
release.

#### Scenario: An approved owner retracts a published release

- **WHEN** an approved workflow run targets a published release and the
  confirmation exactly matches its tag
- **THEN** the workflow deletes that GitHub Release and its assets while
  retaining the Git tag

#### Scenario: Confirmation or release state is unsafe

- **WHEN** confirmation is missing or mismatched, the release is a draft, or
  the release does not match the requested tag
- **THEN** the workflow fails before deleting the release

### Requirement: External publication uses a durable generation ledger

The Homebrew and AUR publication brokers SHALL persist the verified release
manifest identity and their approved old and candidate tips to a dedicated
protected Git ref before a target is updated. The standalone Homebrew path in
`publish-release` SHALL approve and verify its Homebrew intent and outcome
without an AUR intent. The paired `publish-external` operation SHALL persist
both targets' intents before either target is updated. Each immutable intent
SHALL bind the exact target repository and full branch ref and retain a
recoverable candidate Git bundle. Ledger writes SHALL compare-and-swap the ref,
preserve approved intents, and reject a conflicting manifest identity for the
same tag. Each broker SHALL append observed target outcomes to the same ref so
a later workflow run can recover state without Actions artifacts. A publisher
SHALL resume only the durably approved candidate and only while the observed
target tip matches its stored old tip; it SHALL leave any divergent tip
untouched. An explicit reconciliation invocation SHALL re-read both registry
tips, verify candidate metadata, and durably record receipts only for verified
tips. Whole-release success SHALL require both target candidates to be verified
and durably recorded. A later paired operation MAY add the missing AUR intent to a ledger generation created by standalone Homebrew publication, while preserving the original Homebrew intent and outcome.

#### Scenario: Standalone Homebrew approves its intent

- **WHEN** the protected `publish-release` operation publishes or confirms the
  Homebrew formula
- **THEN** its single Homebrew intent and observed outcome are durable before
  the operation succeeds, without waiting for an AUR intent

#### Scenario: Concurrent brokers approve their target intents

- **WHEN** Homebrew and AUR brokers record intents concurrently for one
  verified manifest
- **THEN** compare-and-swap retries preserve both target intents before either
  broker pushes

#### Scenario: A workflow stops before the first target push

- **WHEN** both intents are approved and a workflow stops before publication
- **THEN** a later workflow reads the protected ref and recovers the approved
  tips without relying on prior workflow artifacts

#### Scenario: Paired publication resumes a standalone Homebrew generation

- **WHEN** `publish-external` adds the AUR intent for the same verified
  manifest generation after standalone Homebrew publication
- **THEN** it preserves the Homebrew intent and outcome, requires both intents
  before either paired target update, and can safely verify Homebrew as
  unchanged while publishing or recovering AUR

#### Scenario: A different manifest is dispatched for an approved tag

- **WHEN** a workflow presents a conflicting manifest identity for a tag with
  an existing ledger
- **THEN** the broker refuses to replace the approved generation

#### Scenario: Resume a pending approved target

- **WHEN** a publisher is invoked again and its registry still has the
  candidate's approved old tip
- **THEN** it publishes the stored candidate with that old tip as its lease

#### Scenario: Reconcile partial publication

- **WHEN** reconciliation reads both registries after a lost push response
- **THEN** it records only verified candidates, leaves divergent refs untouched,
  and reports complete only when both candidates have durable receipts
