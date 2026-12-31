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

Run `thegn` in a terminal to start the local TUI and pane daemon. To use an
isolated profile, start it with `thegn --profile NAME`, then launch
`thegn-gui --profile NAME`. The GUI resolves a socket for its selected profile:
it uses an explicit `--socket PATH` first, then `THEGN_CONTROL_SOCKET` when no
explicit profile was selected, then the profile's configured daemon endpoint,
and finally profile-specific socket discovery. It verifies that the endpoint
belongs to the selected profile; a socket from another profile is rejected.
Select an isolated client profile with `--profile NAME`, and pass that
profile's endpoint with `--socket PATH` when automatic discovery is not right
for your launch environment. `thegn-gui --demo` opens sample data without a
daemon.

On Linux, the flake provides the GUI app as `.#thegn-gui`; for example,
`nix run .#thegn-gui -- --demo` starts it in demo mode. `nix build .#thegn-gui`
builds the package, which can also be installed with
`nix profile install`. The app is available on Linux (x86_64 and aarch64).

The desktop binary can also connect to a served daemon with `--connect URL`.
For example, forward the default serve port with
`ssh -N -L 5380:127.0.0.1:5380 HOST`. To create a token for the desktop, open
the `/pair#t=CODE` page printed by `thegn serve`, choose **Redeem code**, and
save the bearer token it displays once to an owner-only file. On Unix, restrict
the file to its owner (for example, `chmod 600 PATH`). Pass that file to
`thegn-gui --connect http://127.0.0.1:5380 --token-file PATH`; it contains a
reusable bearer credential.

A daemon served with `[serve] topology = "tls-terminated"` needs no forward:
pass its public origin, `thegn-gui --connect https://HOST --token-file PATH`.
The port defaults to 443. The certificate must name that host and chain to a
public certificate authority in the client's bundled list. A self-signed or
private-CA certificate is refused and there is no option to skip the check;
use an SSH forward for such a host. The GUI refuses plaintext `http://`
connections to non-loopback addresses unless `--allow-plaintext-remote` is set.
Use that opt-in only on a trusted private network. See [[daemon-and-sessions]] for serving, pairing scopes, and approval.

With `--connect` or `--forwarded-socket`, new terminals do not use this
machine's `$SHELL` or `$EDITOR`, whose paths may not exist on the server. New
shells, splits, lazygit and editor tabs and the drawer in a worktree are
started by the service, which applies that worktree's launch policy: its
sandbox, or the host where the policy says so. This needs the `exec` scope: with
a `read,write` token the app says so and nothing opens. A tool also needs a
`[[tools]]` entry with its name (`lazygit`, `editor`, `yazi`) in the service's
configuration. Without one it is refused, because the app cannot tell whether
the worktree may run programs on the host.

The service chooses its own shell and `editor` tool for worktree launches. For
sessions without a worktree, `/bin/sh` and `vi` are used when remote launch
details are unavailable. Any other refusal, such as a device policy, is shown
and nothing is opened. For a service on this machine, `$SHELL` and `$EDITOR`
apply, and `$EDITOR` may carry arguments such as `code -w`.

## Connect the terminal UI to a served daemon

The terminal UI can use the same remote control API. Forward the serve port
over SSH, then run `thegn --connect http://127.0.0.1:5380`. The origin may also
come from `THEGN_CONNECT`. Supply a scoped bearer token through
`THEGN_CONNECT_TOKEN` or `THEGN_CONNECT_TOKEN_FILE`; the token file is resolved
through the protected secret-file reader. The command-line origin takes
precedence over `THEGN_CONNECT`, which takes precedence over the older
`THEGN_CONTROL_ADDR` and `THEGN_CONTROL_TOKEN` pair (still accepted as an
alias for a `host:port` origin). A malformed origin or a missing token stops
thegn before the UI opens. A remote authentication or connection failure is
shown in the status bar, and the UI does not start or attach to a local
service as a fallback. Panes and the status bar both use the selected daemon.
Attaching to a session already running on the server works. A pane that sends
an argv, environment or secret path composed on this machine is refused because
those values name local files and configuration. Catalog launches can open a
new pane by sending the entry ID, worktree and pane size for the server to
resolve from its own config; commands composed by local-only UI actions remain
unavailable remotely.

Deleting a worktree while connected deletes it on the server, never on the
machine you are typing on. The server refuses to delete a worktree with
uncommitted changes unless you pick **delete anyway**. If the server takes too
long to answer, the status says it may still be deleting the worktree.

These actions are not available on a remote connection yet; run them on the
server:

- closing, renaming or creating a worktree, and forgetting a gone one
- removing a project
- changing the merge queue: add, retry, remove, clear, land, integrate and drain
- sweeping merged worktrees

The sweep of merged worktrees that normally runs when thegn starts is skipped
while connected. It runs the next time you start thegn without a remote
connection.
A blank `THEGN_CONNECT_TOKEN` is ignored, and an unreadable token file is reported with its path.
Command-line verbs that talk to the running service (`thegn views tail`) honour the same `THEGN_CONNECT` and token variables.
Pairing management (`thegn pair approve` and `revoke`) always acts on the local daemon.

To connect to a direct Iroh peer saved with
`thegn pair direct redeem NAME`, run `thegn --connect peer:NAME` (or set
`THEGN_CONNECT=peer:NAME`). The peer's address and token come from the saved
profile, not from `THEGN_CONNECT_TOKEN`. A profile whose token reference is an
`env:` reference is refused; re-pair to store the token in the keyring or a
protected file. `peer:` needs a build with the Iroh transport. If the remote
service is too old to offer the views the UI needs (`views.v1`,
`sidebar.v1`), the status bar names the missing feature and the thegn version
the server needs, and the UI checks again every 30 seconds, so upgrading the
server is enough. When the view stream ends, the sidebar keeps its last data and
the status bar says so: `views disconnected; reconnecting` after a lost
connection, or `views disconnected by the service; retrying automatically`
(every 30 seconds) after the service closed it. `access revoked; re-pair, then
restart thegn` means the token was revoked or has expired; the UI does not retry
it. `views stopped: stream refused or invalid; restart thegn` means the service
refused the stream or sent something the UI could not accept; that is not
retried on a timer either. A configuration warning stays visible beside these
messages. On the server, `thegn pair new --preset tui` mints a code
with what the UI needs: the scopes `read,write,git,exec` and every user-level
topic, never `admin`. `--preset` sets the scopes itself, so it refuses
`--scope`; add a calendar month with `--allow-topic calendar:2026-03`. Revoke
the token with `thegn pair revoke ID` when it is no longer needed.

For a custom pairing, mint a token with the scopes the UI needs, for example
`thegn pair new --scope read,write,exec`; a `read,write` token can still attach
to sessions that are already running but cannot open a pane.

A connected UI is a client only. It does not open the state database on your
machine, run git there, or poll pull requests and CI. The sidebar and the bars
show the server; a project appears once it has a worktree. The panel and the
center are "not available on a remote server yet" and say so, and so does any
action that needs a local session. The keyboard reaches help, focus, the sidebar
and quitting; mouse and paste are ignored. Your layout is saved for each server
in `$XDG_STATE_HOME/thegn/clients/`, under the id the server reports. A
restarted server reports a new id, so its layout starts from the defaults again.
The server resolves every new pane from its own config: the shell, the agent or tool command, the sandbox, the credentials and the CPU cap.
This machine sends only the launch-menu entry, the server's worktree and the pane size, so an agent must be configured on the server to open there.
Opening a pane needs the `exec` scope; a `read,write` token can still attach to sessions that are already running.
If the server cannot resolve a launch without a warning, the pane shows the reason and nothing opens on this machine instead.
Terminal tabs, the agent pane of the new-worktree wizard, presets with several panes, and panes that run a command built on this machine (such as a key binding, a log pager or the disk inspector) are not available on a remote server yet; thegn shows the reason instead.

## Pair a browser

The daemon can serve the browser bundle and control API from the same origin.
Build the bundle as described below, then set `[serve].browser_bundle_dir` to
the resulting `gui/web/dist` directory in your config:

```toml
[serve]
browser_bundle_dir = "/absolute/path/to/thegn/gui/web/dist"
```

The server container image already ships the bundle (`nix build .#thegn-web`)
and serves it whenever `[serve].browser_bundle_dir` is empty, so no manual build
is needed there. Set `browser_bundle_dir` (or `THEGN_SERVE_BROWSER_BUNDLE_DIR`,
which wins over the file) to serve your own bundle instead, or set it to `off`
to serve no browser assets at all. An invalid path refuses startup.

When the bundle is served, the `/pair#t=CODE` link that `thegn pair new`
prints opens the browser client directly: the redeem page forwards the unspent
code to `/#pair=CODE` on the same origin, and the client redeems it there.
Without a bundle (or with `browser_bundle_dir = "off"`) the redeem page stays
and shows the access token for you to copy. Add `&manual=1` to the fragment to
get the token page even when a bundle is served.

Start `thegn serve` on the machine with the daemon and open
`http://127.0.0.1:5380/#pair=CODE`, replacing `CODE` with the still-unredeemed
read-only code printed by `thegn serve`. The page and API share the same origin,
so no CORS origin is needed. The code is single-use; use a separate code for
each client. If it expires or has already been redeemed, mint a new read-only
code with `thegn pair new --scope read`.

To build the browser client locally, install the WebAssembly target and the
`wasm-bindgen` CLI version pinned by the GUI crate. From the repository root,
run:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked --root "$PWD/target/tools"
gui/web/build.sh
```

The script finds that CLI under `target/tools/bin/`. The resulting static bundle
is served directly by `thegn serve` when `[serve].browser_bundle_dir` points to
`gui/web/dist`.

You can also serve the bundle from a separate origin. In this arrangement,
serve `gui/web/dist/` on loopback, for example:

```sh
python3 -m http.server 8090 --bind 127.0.0.1 --directory gui/web/dist
```

Since the page and API are different origins, configure the exact page origin
before starting `thegn serve`:

```toml
[serve]
cors_origins = ["http://127.0.0.1:8090"]
```

Open `http://127.0.0.1:8090/#pair=CODE&api=http://127.0.0.1:5380`, replacing
`CODE` with the still-unredeemed code printed by `thegn serve`. For a separately
hosted remote browser, use TLS and configure the bundle's exact API origin in
its content security policy as described in the [GUI security guide][gui-security].

The serve daemon needs a free control socket; if the local UI already started
its pane daemon on that socket, the serve daemon cannot start there. Its
printed startup code is read-only and expires after 15 minutes. Do not first
open the printed `/pair#t=CODE` redemption page when using a browser pairing
fragment; redeeming the code there consumes it. The browser asks you to confirm
the full API origin before sending a pairing code when it is neither the page's
own origin, an origin this browser already paired with, nor loopback when the
page is also on loopback. If pairing approval is enabled, after the browser
redeems the code the operator can run `thegn pair list` and approve the ID of
the token marked `pending approval` with `thegn pair approve TOKEN_ID`. The
token ID differs from the code's pairing ID. When several tokens are pending,
`thegn pair list --json` includes `parent_id` so the token can be matched to the
pairing code's ID.

The browser stores its token in tab-scoped session storage by default. Treat a
pairing link as access to the sessions allowed by its scopes, and revoke a link
that leaks with `thegn pair revoke ID`.

On a touch device, a key row with Esc, Ctrl, Tab and the arrows appears while an
interactive terminal has the focus. Tap **Ctrl**, then type a letter on the soft
keyboard to send that Ctrl key: Ctrl then `c` sends Ctrl-C. Ctrl applies to the
next input only; a whole word committed at once is sent as plain text.

When a touch window shows only the terminal and fewer than about 12 rows would
fit, the client hides the status bar, the header of a single pane, the tab bar
and the masthead, in that order, until enough rows fit. They return when there
is space again. While the masthead is hidden, the key row has a **More** key
that opens the command palette.

## Use the TUI in the graphical window

TUI mode runs the regular `thegn` terminal UI in a daemon session and gives it
the whole window. In the desktop client start with `thegn-gui --tui`. Browser
pairing for TUI mode needs a write-scoped token because the client must open a
session and attach interactively. Mint a fresh code with
`thegn pair new --scope read,write`. To pair and start TUI mode on the first
load from a separate browser origin, use
`http://127.0.0.1:8090/?tui#pair=CODE&api=http://127.0.0.1:5380`, replacing
`CODE` with that fresh code. For same-origin hosting, use
`http://127.0.0.1:5380/?tui#pair=CODE`. The read-only code printed by
`thegn serve` can view sessions but cannot enter interactive TUI mode. For an
already paired browser, add `?tui` to the page URL and reload. The masthead's
**TUI mode** button and the command palette can also enter this mode in a running
client.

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

The repository's Nix desktop package and flake app (`.#thegn-gui`) target Linux.
The browser client is a WebAssembly bundle that runs in a modern browser. A
macOS app bundle can be staged locally with `packaging/gui/macos-app.sh` from a
GUI executable; this is local app staging, not a released installer. Windows
has a portable GUI package, not a released installer. Mobile shells are not
shipped yet.

[gui-security]: https://github.com/blakeashleyjr/thegn/blob/main/gui/README.md#security
