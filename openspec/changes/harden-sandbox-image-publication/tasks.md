# Tasks

## 1. Source and publication boundary

- [x] 1.1 Validate canonical tags before checkout and transport values through environment variables
- [x] 1.2 Admit the event commit on main's lineage and recheck the tag object before publishing
- [x] 1.3 Build architecture archives without registry credentials; pin external actions
- [x] 1.4 Serialize runs and use generation-qualified child and manifest references
- [x] 1.5 Compare the destination digest captured before upload before promoting

## 2. Verification and receipt

- [x] 2.1 Re-read the manifest by digest and verify its child digests and Linux platforms
- [x] 2.2 Re-read each child by digest and verify its actual platform
- [x] 2.3 Retain a source/workflow/generation/subjects receipt and emit provenance attestations
- [x] 2.4 Add local receipt and workflow-policy fixtures
- [ ] 2.5 Verify provenance claims for both children and the final manifest against approved source and workflow identity
- [ ] 2.6 Generate and verify bounded SBOM/material metadata for child images and manifest

## 3. Atomic recovery and integration

- [ ] 3.1 Configure protected publisher environment and approved-source policy (THE-421)
- [ ] 3.2 Establish registry-enforced immutability or compare-and-swap for destination promotion
- [ ] 3.3 Fault-inject concurrent writers, partial architecture failures, delayed jobs and retries
- [ ] 3.4 Persist trusted release record and feed its verified digest to THE-156
- [ ] 3.5 Run representative non-publishing and publishing workflows on GitHub Actions
