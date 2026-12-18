# Control wire v1 compatibility fixtures

This is the compatibility corpus for the released v1 daemon. The client
integration test decodes every fixture with the current wire decoder and with
the frozen released-v1 decoder in `crates/thegn-client/tests/support/old_client_v1.rs`.
The `.bin` files are single complete frames. They include every published
frame tag the frozen client reads (0–8 and the view frames 13–15); tag 9
is reserved, and main's 10–12 and the input ack 16 are skipped by it.

If a corpus file is missing, the test can populate it from the canonical
published fixtures in `docs/api/fixtures/control-wire-v1/` when
`THEGN_UPDATE_SNAPSHOTS=1` is set. Review any resulting byte changes before
accepting them; existing published fixtures remain the source of truth for v1.
