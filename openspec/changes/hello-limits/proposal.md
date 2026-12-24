# Advertise limits and features in Hello

THE-3972. Remote clients learned the daemon's caps only by being refused, the
`Hello.features` strings were repeated as literals, and the client timeouts were
defined three times.

`Hello` gains an additive `limits` object, omitted when empty, so greetings from
and to older builds keep working. `thegn-client` reads it and refuses an
oversized paste before sending it. Feature names live in `thegn_proto::features`
and client timeouts in `thegn_proto::client_timeouts`.

Configurable caps (`[serve.limits]`), `[serve] keepalive_secs` and `[client]`
timeouts are a follow-up. gRPC does not carry `limits`.
