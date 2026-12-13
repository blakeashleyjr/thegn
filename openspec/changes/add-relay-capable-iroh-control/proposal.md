# Add a relay-capable bind mode to the Iroh control listener

The direct Iroh control listener disables relays and address lookup, so a
peer (for example a phone) must reach one of the host's concrete IP
addresses. This change adds an opt-in relay policy to the control endpoint
builder: the same control ALPN, the same router and the same token-only
authorization, but the endpoint may keep a connection to a home relay.

- `RelayPolicy::Disabled` (default) is identical to today's direct listener.
- `RelayPolicy::Custom(urls)` uses only the given relay servers.
- `RelayPolicy::N0` uses the n0 default relays.

Address lookup stays cleared in every mode: the daemon never publishes its
address to a DNS or pkarr service, and clients learn the relay URL from the
invitation only.

## Impact

This delivers the listener API slice of roadmap **J 125** under programme
**M-REL-2**. The daemon still binds in direct mode. Client relay dialing belongs
to the `add-native-client` follow-up; daemon configuration and relay-bearing
invitations remain follow-up work under J 125.
