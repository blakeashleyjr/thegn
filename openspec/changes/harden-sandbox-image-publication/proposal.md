# Harden sandbox image publication

## Why

The GHCR sandbox image is a multi-architecture release artifact. A mutable
source ref, tag race, or mismatched child image can make its printed digest
untrustworthy.

## What Changes

- Validate publication tags before checkout and bind a pushed tag to the exact
  commit selected by its event.
- Build without registry credentials, then publish generation-qualified child
  images and promote a manifest only when its previously observed destination
  digest is unchanged.
- Verify the manifest and each child platform by immutable digest, and retain
  a receipt naming the source, workflow and image subjects.
- Keep source approval, attestation verification, SBOMs, registry compare-and-
  swap, recovery drills and runtime default updates open until separately
  verified.

## Impact

THE-502 owns publication hardening; protected-source policy is coordinated with
THE-421, and action pins remain owned by THE-157. No Rust runtime behavior
changes in this slice.
