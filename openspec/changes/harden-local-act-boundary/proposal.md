# Harden the local act boundary

## Why

Local workflow runs must not discover a persistent secret file or retain mutable
runner state between revisions. Credential admission should be explicit and
limited to the secret used by the current workflow, while runner image
overrides must remain tied to the repository digest pin.

## Scope

Keep local act execution disabled until a trusted launcher independently
admits immutable workflow and local-action source, the shared THE-413 OCI image
identity, selected-job credential need and class, and disposable engine/cache
state. Keep repository checks for explicit workflow/event selection and document
the current host and cache boundary.

The repository-local digest, clean HEAD, act's default credential lookups, and
act's default mutable state do not satisfy that admission. Listing jobs remains
available for the explicit CI workflow and `pull_request` event.
