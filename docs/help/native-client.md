---
id: native-client
title: Desktop and browser clients
order: 17
---

# Desktop and browser clients

The graphical client is a thin view of a running thegn daemon. It uses the
control API for sessions and workspaces; the daemon keeps owning the terminal
processes.

## Open the desktop client

Start the local thegn UI once to start its pane daemon, then launch
`thegn-gui`. The client connects to the only daemon socket under
`$XDG_RUNTIME_DIR/thegn/`. If more than one socket exists, choose one with
`--socket PATH`; `THEGN_CONTROL_SOCKET` is another way to select a socket.
`thegn-gui --demo` opens sample data without a daemon.

The desktop binary can also connect to a served daemon with `--connect URL`.
For example, forward the default serve port with
`ssh -N -L 5380:127.0.0.1:5380 HOST`. To create a token for the desktop,
open the `/pair#t=CODE` page printed by `thegn serve`, choose **Redeem code**,
and save the bearer token it displays once to a file. Pass that file to
`thegn-gui --connect http://127.0.0.1:5380 --token-file PATH`. The GUI client
does not provide TLS: it refuses plaintext connections to non-loopback
addresses unless `--allow-plaintext-remote` is set. Use that opt-in only on a
trusted private network. See [[daemon-and-sessions]] for serving, pairing
scopes, and approval.

## Connect the terminal UI to a served daemon

The terminal UI can use the same remote control API. Forward the serve port
over SSH, then run `thegn --connect http://127.0.0.1:5380`. The origin may also
come from `THEGN_CONNECT`. Supply a scoped bearer token through
`THEGN_CONNECT_TOKEN` or `THEGN_CONNECT_TOKEN_FILE`; the token file is resolved
through the protected secret-file reader. The command-line origin takes
precedence over `THEGN_CONNECT`. A remote authentication or connection failure
is shown in the status bar, and the UI does not start or attach to a local
service as a fallback. Mint a token with the scopes needed by the UI, for
example `thegn pair new --scope read,write`, and revoke it with
`thegn pair revoke ID` when it is no longer needed.

## Pair a browser

To build and serve the browser client locally, install the WebAssembly target
and the `wasm-bindgen` CLI version pinned by the GUI crate. From the repository
root, run:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked --root "$PWD/target/tools"
gui/web/build.sh
```

The script finds that CLI under `target/tools/bin/`. Serve `gui/web/dist/`
on loopback, for example:

```sh
python3 -m http.server 8090 --bind 127.0.0.1 --directory gui/web/dist
```

Since the page and API are different origins, configure the exact page origin
before starting `thegn serve`:

```toml
[serve]
cors_origins = ["http://127.0.0.1:8090"]
```

Start `thegn serve` in the foreground on the machine with the daemon. It needs
a free control socket; if the local UI already started its pane daemon on that
socket, the serve daemon cannot start there. Its printed startup code is
read-only and expires after 15 minutes. If it expires or has already been
redeemed, mint a new read-only code with `thegn pair new --scope read`.

Open `http://127.0.0.1:8090/#pair=CODE&api=http://127.0.0.1:5380`, replacing
`CODE` with the still-unredeemed code printed by `thegn serve`. This browser
GUI URL redeems the code and connects to the daemon. Do not first open the
printed `/pair#t=CODE` redemption page when using this URL; the code is
single-use. Use a separate code for each client you pair. For a separately
hosted remote browser client, use the TLS and exact-origin CSP setup in the
[GUI security guide](https://github.com/blakeashleyjr/thegn/blob/main/gui/README.md#security).
The browser asks you to confirm the full origin before sending the pairing
code when the target origin is neither the page's own origin, an origin this
browser already paired with, nor loopback when the page is also on loopback.
If pairing approval is enabled, after the browser redeems the code the operator
can run `thegn pair list` and approve the ID of the token marked
`pending approval` with `thegn pair approve TOKEN_ID`. The token ID differs
from the code's pairing ID. When several tokens are pending,
`thegn pair list --json` includes `parent_id` so the token can be matched to the
pairing code's ID.

The browser stores its token in tab-scoped session storage by default. Treat a
pairing link as access to the sessions allowed by its scopes, and revoke a link
that leaks with `thegn pair revoke ID`.

## Use the TUI in the graphical window

TUI mode runs the regular `thegn` terminal UI in a daemon session and gives it
the whole window. In the desktop client start with `thegn-gui --tui`. Browser
pairing for TUI mode needs a write-scoped token because the client must open a
session and attach interactively. Mint a fresh code with
`thegn pair new --scope read,write`. To pair and start TUI mode on the first
load, use
`http://127.0.0.1:8090/?tui#pair=CODE&api=http://127.0.0.1:5380`, replacing
`CODE` with that fresh code. The read-only code printed by `thegn serve` can
view sessions but cannot enter interactive TUI mode. For an already paired
browser, add `?tui` to the page URL and reload. The masthead's **TUI mode**
button and the command palette can also enter this mode in a running client.

The default `Ctrl+Shift+Space` leader returns to the graphical UI. The session
keeps running, so TUI mode can be entered again later. The leader follows the
client keymap; other keys and mouse input go to the TUI while it fills the
window. The masthead, palette, and `?tui` reload paths also require a
write-scoped token; a browser paired with the read-only code above must redeem
a fresh code from `thegn pair new --scope read,write` first.

## Manage account access

Open **Switch account** from the command palette, then press `Tab` to move
from the account list to **Account access**. Each account has two kinds of
row: its credential, owned by the provider that holds it, and the agents'
access to it, owned by the binding policy. Issue-tracker accounts have a
credential row. `Tab` or `Esc` returns to the account list.

Every row lists five controls: reconnect, replace credential, disconnect,
grant and revoke. A control the owner cannot perform stays in the list with
the reason, for example that signing in to a coding agent is interactive and
happens in a terminal, or that a credential home is not managed by thegn.

`Enter` on a control does not send anything. It shows the provider, account
and client, the owner, and the permission scope the action covers. A second
`Enter` on the same control confirms it; any other key withdraws it. The
daemon then checks that the account, owner and scope are still the ones you
confirmed and refuses when they changed.

- **Disconnect** signs a thegn-managed coding-agent account out by removing
  the login in its credential home. Other accounts are untouched.
- **Reconnect** has the issue tracker check the credential the daemon already
  stores for that one account.
- **Grant** makes the workspace's agents launch with the account, and
  **Revoke** removes that choice so the broader default applies again.

Credential values never pass through this view: there is nowhere to type one,
and the request has no field for one. Replace an issue-tracker token with
`thegn secret set`, and sign a coding agent in again from a terminal.

These controls need an `admin`-scoped token. The desktop client on the
daemon's own machine has one; a browser paired with a `read` or `write` code is
refused and the picker says so.

## Where it runs

The repository's Nix desktop package (`thegn-gui`) targets Linux. The browser
client is built from `gui/web/` as a WebAssembly bundle and runs in a modern
browser. The GUI source has a native desktop shell, but this cut does not ship
a macOS or Windows desktop installer. Mobile shells are also not shipped yet.
