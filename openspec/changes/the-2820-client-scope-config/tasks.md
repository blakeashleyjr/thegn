# THE-2820 config and ratchet checklist

- [x] Add `[client]`, consent, and surface scope schema and defaults.
- [x] Add pure placement resolution and config validation.
- [x] Document every config key in the example and config reference.
- [x] Pin file-only keys in `test/env-overlay-ratchet.txt` and record the
      Home Manager omission.
- [ ] Verify all eight scope defaults against THE-2819 and synchronize the
      config defaults, default test, example, and spec.
- [ ] Run the required config and delivery gates in the integration lane.
