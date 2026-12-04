- [x] Keep the default scheduled issue tracker interval at five minutes.
- [ ] Gate periodic tracker, My Work, PR, CI, and enabled usage requests on
      idle/focus state while preserving explicit refreshes and resuming on
      activity or refocus.
- [ ] Coalesce equivalent UI tracker and My Work requests before provider
      dispatch; preserve isolation by credential, origin, and scope, including
      usage requests and armed daemon work.
- [ ] Add conditional refresh support where provider endpoints support it;
      preserve cached results on unchanged responses and document full-fetch
      endpoints.
- [ ] Add a provider-boundary regression test with a simulated clock and
      counting provider for an idle hour, refocus, explicit refresh, and error
      retry delay.
- [x] Document default polling intervals, cache TTLs, current idle behavior,
      deduplication scope, and unchanged-result costs across UI and daemon
      network refresh surfaces.
- [x] Send and honor GitHub release ETags, and preserve the cached release on
      HTTP 304 responses.
- [ ] Run the crate's lint and test gates on the central runner.
