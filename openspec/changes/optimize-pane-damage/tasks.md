# Tasks — compose pane output from emulator damage

- [x] Use emulator damage bounds to copy only changed cell spans under the
      cursor snapshot lock.
- [x] Compose and surface-diff only damaged rows on pane-output frames.
- [x] Add a 200×60 regression test bounding copied cells after a one-cell
      update.
- [ ] Run the host crate's targeted regression test on the remote Mac.
