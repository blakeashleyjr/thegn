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

The plan's RT-5 (THE-3720, a persistent Iroh session for the TUI client in
`thegn-svc`) had not landed, so this change keeps its own persistent
connection inside the transport rather than sharing one with `thegn-svc`.
