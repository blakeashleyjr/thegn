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
