# GUI client over Iroh (`thegn-client` Iroh transport)

Linear THE-3728 (RT-46, plan ref C3). The graphical client library
`thegn-client` reached a host only through its unix socket, named pipe or a
plaintext/TLS-terminated TCP listener. The host already serves the same
control router on its direct Iroh endpoint, so a paired desktop GUI can reach
a remote host with the endpoint id and addresses from its invitation, with no
SSH forward or exposed TCP port.

`thegn-client` gains an opt-in `iroh` feature with `platform::IrohTransport`:
one persistent Iroh QUIC connection to the host's control ALPN, a fresh
bidirectional stream per HTTP exchange or WebSocket, and the bearer token on
every request. The browser (wasm32) build is unaffected: the dependency is
native-only.

RT-5 (THE-3720) owns the per-profile secret-key store and the TUI's persistent
Iroh session. This transport accepts that persisted secret key explicitly and
uses it when binding its native endpoint, so a peer-bound bearer remains valid
when a transport is recreated. The transport still owns its endpoint and
connection until the RT-5 native session interface is integrated; that
integration and peer-bound recreation proof remain pending.
