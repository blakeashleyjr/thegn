# Tasks — restore local usage tracking by default

- [x] 1. Default local usage and its statusbar gauge on, while keeping live
      provider fetches separately consent-gated.
- [x] 2. Preserve explicit opt-out behavior, including idle gather and token
      rollup paths, and keep model-proxy budget checks independent.
- [x] 3. Show one inline live-consent hint in the Usage overlay with the `n`
      shortcut and setting name.
- [x] 4. Preserve credential and provider-data boundaries in local usage,
      provider fetching, logs, and debug bundles.
- [ ] 5. Run central build and test gates; this lane is prohibited from running
      them locally.
