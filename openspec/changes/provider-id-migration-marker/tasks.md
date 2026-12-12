- [x] Persist generated provider identity markers and canonical-name
      reservations as one private, serialized, atomic update.
- [x] Resolve the marker before built-in API-backed provider construction;
      reject duplicate owners before provider I/O.
- [x] Add marker round-trip, duplicate reservation, missing-evidence, and
      corrupt-record tests.
- [x] Widen generated digests and preserve existing names through marker
      migration or verified legacy lifecycle-record adoption.
- [ ] Add cross-platform race/reparse-point fixtures and full lifecycle
      round-trip evidence for every provider/reaper/SSH surface.
