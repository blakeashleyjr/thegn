# Tasks

- [x] Add `sessions.attach` as an opt-in device capability with an attach fence in `device_policy`.
- [x] Fence the HTTP attach upgrade for device credentials (worktree, agent pane, observer rule).
- [x] Cap and rate-limit every upstream frame on a device attach; close the stream on a breach.
- [x] Refuse a device resize while other clients are attached.
- [x] Report attached clients and PTY size in `SessionFacts`.
- [ ] Add `--attach` to `thegn pair phone` once that command exists.
- [ ] Run the project verification gate on the remote Linux runner.
