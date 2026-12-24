## Implementation

- [x] Add `ResourceReader`, `ResourceSet`, `ResourceLimits` and the typed
      metadata/validator in `crates/thegn-host/src/resource_reader.rs`.
- [x] Open through the held root with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
      RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV` where `openat2` is available;
      the compatibility component walk refuses symlinks and checks each
      component's device, but cannot detect same-filesystem bind mounts or
      guarantee whole-lookup confinement under concurrent directory renames.
      Deployments requiring those guarantees fail closed. Refuse hard links,
      special files, `.git` and nested roots using descriptor-anchored policy
      checks; check magic bytes for signature-bearing types.
- [x] Hash and serve one bounded immutable byte snapshot; re-verify pinned-root
      identity, path identity, nested-root policy and descriptor stamp before
      metadata responses and every chunk.
- [x] Plan 200/206/304/412/416 responses with nosniff and exact MIME types.
- [x] Enforce path, header, size, concurrency, chunk and lifetime limits.
- [x] Regression tests in `crates/thegn-host/src/resource_reader_tests.rs`.

## Follow-up

- [ ] Wire the reader to the browser resource route once the access contract
      lands, and test the transport and reader together before exposing a
      live viewer.
