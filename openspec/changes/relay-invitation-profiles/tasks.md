# Tasks

# RT-27 · THE-3726

- [x] Add `direct_peer` to the svc control module: `ProfileRelay`,
      `invitation_target`, `redeem` and `me`.
- [x] Save `ProfileRelay` in direct peer profiles, loading legacy `relay_urls`
      profiles, and route `pair direct redeem`/`me` through `direct_peer`.
- [x] Test relay-only redeem plus `me` against an in-process relay, the saved
      policy round trip, and refusal of credentialed relay URLs.
- [x] Document the relay-only flow and saved policy in `docs/help/cli.md`.
- [ ] Run the central clippy, nextest and smoke gates.
