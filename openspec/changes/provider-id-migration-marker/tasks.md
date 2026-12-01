- [x] Persist generated provider identity markers and canonical-name
      reservations as one private, serialized, atomic update.
- [x] Resolve the marker before VPS/Fly and other shared-ledger provider
      construction; reject duplicate owners before provider I/O.
- [x] Add marker round-trip, duplicate reservation, missing-evidence, and
      corrupt-record tests.
- [ ] Widen the generated digest only after legacy adoption can prove the old
      object mapping and preserve existing sandbox names.
- [ ] Add cross-platform race/reparse-point fixtures and full lifecycle
      round-trip evidence for every provider/reaper/SSH surface.
