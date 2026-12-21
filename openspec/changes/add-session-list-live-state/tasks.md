# Tasks — session-list live agent state

- [x] Add optional `state` and `agent` fields to the control `SessionInfo` wire type.
- [x] Publish the actor's current agent state through `LiveMeta` and session rows.
- [x] Keep tombstone rows on `final_state` and mark them as non-agent rows.
- [x] Add service and legacy-deserialization regression tests.
- [x] Update the control schema snapshot, help, and control-plane spec.
- [ ] Verify the centralized control-schema, clippy, nextest, and smoke gates.
