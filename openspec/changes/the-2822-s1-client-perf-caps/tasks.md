# THE-2822-S1 delivery tasks

- [x] Add UI-owned `ClientCaps` and a typed perf handle that resolves the current config
      against a caller-supplied host relation.
- [x] Create the sampler on first visible demand, park it after it has been shown, and
      release it when local ownership no longer applies.
- [x] Preserve one same-host sampler for server defaults and both scopes.
- [x] Prevent handlers, daemon modules, and incoming control dispatch from referencing
      client capabilities with a grep ratchet.
- [x] Cover scope selection and sampler park/reopen behavior.
- [ ] Integrate live relation updates with THE-2821 and verify in the integration lane.
