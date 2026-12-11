# Tasks

- [x] Verify quiet-pane command history and rendered marker output under flood.
- [x] Gate individual key echoes and failed frame writes in release performance CI.
- [ ] Verify the release gate on native Apple silicon macOS with the four-pane
      echo-latency and dropped-frame budget.
- [ ] Repeat the release gate on x86_64 Sprites VMs, including the legacy x86
      `seq` flood correctness scenario that failed in THE-2784 and the four-pane
      echo-latency and dropped-frame budget.
