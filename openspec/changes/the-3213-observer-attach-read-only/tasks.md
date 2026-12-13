# Tasks

- [x] 1. Add `required_attach_scope` to `thegn-core::control` with a unit test.
- [x] 2. HTTP WebSocket attach checks `required_attach_scope`; the pump refuses
     observer input, binary stdin and resize with a `no_scope` frame, audits the
     first refusal, and keeps the stream open.
- [x] 3. gRPC `Attach` checks `required_attach_scope`.
- [x] 4. Regression tests: read-token observer attach receives the snapshot;
     observer upstream never reaches the PTY; read token refused an interactive
     attach; interactive attach forwards input and resize; gRPC scope rule.
- [x] 5. Update the capability description, control API spec and OpenSpec.
