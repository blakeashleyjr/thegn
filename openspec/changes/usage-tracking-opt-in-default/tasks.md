# Tasks — make usage tracking opt-in by default

- [x] 1. Keep the stable default and shipped example off; verify credential and
      provider I/O boundaries.
- [x] 2. Keep model-proxy budget checks running independently and make disabled
      overlay opens avoid usage work.
- [x] 3. Preserve opted-in behavior in fixtures and performance rollup runs.
- [x] 4. Prevent credential material from reaching usage logs or debug bundles.
- [ ] 5. Run central build and test gates; this lane is prohibited from running
      them locally.
