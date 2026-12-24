# THE-3972 implementation checklist

- [x] Add tolerant `Hello.limits` and fill it from the enforced constants.
- [x] Read the limits in `thegn-client` and refuse an oversized paste locally.
- [x] Move every `Hello.features` string into one registry with a literal test.
- [x] Define the client timeouts once.
- [x] Update the control API spec and the wire fixture README.
- [ ] Follow-up: `[serve.limits]`, `[serve] keepalive_secs`, `[client]` timeouts.
