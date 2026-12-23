# Tasks

- [x] `containers` topic: proto `TopicId::Containers`, `ContainersView`,
      `containers.v1`; daemon registry row and builder (`view_containers.rs`).
- [x] Remote TUI subscribes to `containers` and folds it into the Sandbox
      section; the local ticker listing is skipped when remote.
- [x] `Section::system_locality` and the `seat` label for a remote TUI.
- [x] Sandbox keys refused for a remote TUI.
- [ ] `shares.start`, `shares.stop`, `forwards.*` verbs (blocked on THE-3715).
- [ ] `toolchain.install`, `repo_trust.*` verbs.
- [ ] Remote `containers.control` for the Sandbox keys.
