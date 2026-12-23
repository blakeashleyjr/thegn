# Relay invitations and profiles

Relay-only invitations already redeem, but the saved direct peer profile kept a
bare list of relay URLs and rebuilt the relay policy from it, and the
redeem/`me` dial path lived only in the CLI. That meant no in-process relay test
could exercise it, because the test relay's self-signed certificate is trusted
only in `thegn-svc` tests.

Move the invitation-to-target conversion, redemption and the `me` request into
`thegn_svc::control::direct_peer`, and save the relay policy itself
(`ProfileRelay`: `disabled`, or `custom` with exactly the invitation's URLs) in
the profile. `me` dials only under that saved policy and re-validates it, so an
edited profile cannot add a credentialed relay URL. Profiles that store the
legacy `relay_urls` list still load.

## Impact

This delivers RT-27 (THE-3726) under the remote-TUI plan, M1.
