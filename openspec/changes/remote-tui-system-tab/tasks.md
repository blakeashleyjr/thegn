# Tasks

- [x] `containers` topic: proto `TopicId::Containers`, `ContainersView`,
      `containers.v1`; daemon registry row and builder (`view_containers.rs`).
- [x] Remote TUI subscribes to `containers` and folds it into the Sandbox
      section; the local ticker listing is skipped when remote.
- [x] `Section::system_locality` and the `seat` label for a remote TUI.
- [x] Sandbox keys refused for a remote TUI.
- [ ] Exact remote container ownership from service profile and registry; preserve
      ownership through reordered snapshots and client hydration.
- [ ] Remote container availability and truncation states in the System renderer.
- [ ] Prevent remote container rows from dispatching local monitor actions.
- [ ] Project Sandbox backend, startup cleanup and audit facts from the service,
      or explicitly label/omit seat-only data in remote mode.
- [ ] `shares.start`, `shares.stop`, `forwards.*` verbs (blocked on THE-3715).
- [ ] `toolchain.install`, `repo_trust.*` verbs and service/authentication tests.
- [ ] Remote `containers.control` for the Sandbox keys.
- [ ] Remote feed integration and renderer coverage for distinct seat/service
      facts, unavailable and truncated snapshots, and subscription lifecycle.
