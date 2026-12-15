# Tasks — qualify compatible provider operations

- [x] Record Azure Chat fixture scope with its concrete deployment and API revision.
- [x] Exercise independent context limits in buffered and streaming route decisions.
- [ ] Add a runtime capability catalog keyed by candidate, endpoint/model, operation, revision and evidence.
- [ ] Use qualification evidence for capability advertisement and route admission; reject unsupported Responses requests before dispatch.
- [ ] Add opt-in discovery for explicitly approved local endpoints and enrolled iroh hosts, with explicit authorization before route mutation.
- [ ] Cover approved, failed, malformed and foreign discovery results; prove rejection preserves defaults and authorized routes.
- [ ] Add bounded embeddings routing with fixture coverage for dimensions, float/base64 encoding, indices/order, usage, malformed results and content-free errors.
- [ ] Prove malformed and oversized embeddings inputs make zero upstream calls.
- [ ] Add trusted OpenRouter routing and data-handling policy before every primary, retry and last-resort dispatch; verify reported route evidence.
- [ ] Prove retries cannot send content to a disallowed fallback; keep optional balance alerts advisory.
