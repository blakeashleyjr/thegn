# Derive a builder image key from repository artefacts

Linear: THE-2760

## Why

Builder images need a stable identity that changes with the source recipe,
target platform, or derivation version.

## Scope

Add a pure derivation API in the core crate that detects the strongest usable
repository source and returns a stable image key. Building and publishing the
image remain the responsibility of a caller.
