# Design

## Decisions

- Keep tag input in environment variables and accept only 1-64 ASCII OCI tag
  characters before checkout or source resolution.
- Admit the event's exact commit, require it to be on the fetched main lineage,
  and recheck annotated tag identity before the publisher logs in.
- Keep builders credential-free. A single serialized publisher consumes their
  same-run archives and uses run/attempt-qualified temporary image references.
- Capture the destination digest before upload and reject promotion if it
  changed. This narrows races among workflow runs; the registry does not provide
  a compare-and-swap operation, so external writers remain a platform risk.
- Verify the manifest bytes, child digests, Linux architectures and destination
  tag after promotion. Emit provenance attestations and a receipt, but do not
  claim that the attestations have been independently verified.

## Deferred

Protected-environment configuration, approved-source policy, attestation
verification, SBOM/material metadata, durable trusted release records,
fault-injection/recovery evidence and feeding a verified digest to THE-156
remain required before this publication path is fully auditable.
