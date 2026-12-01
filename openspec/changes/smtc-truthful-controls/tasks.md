## Implementation

- [x] Preserve rejected operation results, unsupported operations, and
      conservative session capability defaults.
- [x] Validate relative seek timeline state and use checked WinRT tick bounds.
- [x] Gate mutations against controls read from the exact current session;
      missing flags and unknown play/pause state fail closed.
- [ ] Add a controllable native-Windows SMTC session seam and exercise each
      operation, manager/session error, timeline failure, owner replacement,
      and event registration failure.
- [ ] Run the Windows-native test suite and record evidence under THE-145.
