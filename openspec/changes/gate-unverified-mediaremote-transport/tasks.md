- [x] Set MediaRemote next/previous snapshot capabilities false when the
      helper provides no capability evidence.
- [x] Add decoder and fake-helper regressions for metadata-only responses.
- [ ] Verify the installed helper's versioned output contract on Darwin and
      define explicit per-session next/previous capability fields before
      advertising either capability.
- [x] Add fake-helper lifecycle tests for stream startup, EOF, oversized
      records, and active-session changes.
- [ ] Verify the installed adapter's versioned capability contract and skip
      behavior on Darwin before enabling per-session next/previous controls.
