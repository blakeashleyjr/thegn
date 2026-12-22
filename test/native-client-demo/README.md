# Web client demo backend

`serve-demo.sh` stands up everything the browser build of the native client
(`gui/`, wasm32) needs, in throwaway state:

```sh
cargo build -p thegn-host                  # the demo runs target/debug/thegn
test/native-client-demo/serve-demo.sh      # serves gui/web/dist by default
test/native-client-demo/serve-demo.sh path/to/dist
API_PORT=5391 STATIC_PORT=8091 test/native-client-demo/serve-demo.sh
```

## What it does

1. Creates a fresh `mktemp -d /tmp/thegn-webdemo.XXXXXX` holding
   `XDG_STATE_HOME`, `XDG_RUNTIME_DIR` (mode 0700) and `XDG_CONFIG_HOME`,
   unsets every inherited `THEGN_*` variable (the shell may itself be a thegn
   pane), and sets `THEGN_SANDBOX_BACKEND=none`.
2. Writes a config with `[serve] bind = "127.0.0.1:$API_PORT"`,
   `topology = "direct"` and `cors_origins = ["http://127.0.0.1:$STATIC_PORT"]`.
   The page and the API are different origins, so the API must grant the page
   CORS; the entry is an exact origin, never `*`.
3. Runs `thegn serve --bind 127.0.0.1:$API_PORT --no-pair-url` (the pane
   daemon plus its TCP control listener) and waits for `/health`.
4. Opens three sessions with `thegn api call sessions.open`: an interactive
   shell, a loop printing coloured ticks, and a full-screen clock.
5. Mints a single-use pairing code with `thegn pair new --scope read,write`
   (write so the page can type and resize; 10-minute lifetime).
6. Serves the static directory with `python3 -m http.server` on
   `127.0.0.1:$STATIC_PORT` (a placeholder page if it does not exist).
7. Prints the link to open:
   `http://127.0.0.1:$STATIC_PORT/#pair=<tgp1_code>&api=http://127.0.0.1:$API_PORT`.

Ctrl-C (or any exit) stops the static server, stops the daemon gracefully
(`thegn daemon stop`, then a signal if it lingers), reaps both, and deletes the
state directory. `KEEP_DEMO_STATE=1` keeps it for inspection (`serve.log`,
`static.log`).

If the script is killed hard (SIGKILL, or a process-group kill whose trap could
not run) the daemon, which detaches into its own session, and the static server
outlive it. The script records its pids and state paths under the state
directory and a per-user pointer to it, so `test/native-client-demo/stop-demo.sh`
(optionally with the state directory) stops the daemon gracefully with the
demo's own `XDG_*`, kills the recorded pids only if they still look like what
was started, and deletes the directory.

The demo is isolated from the real user: it replaces `HOME` and the
`XDG_{STATE,RUNTIME,CONFIG,DATA,CACHE}_HOME` directories, scrubs `THEGN_*`,
`GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE`/`GIT_COMMON_DIR`/`GIT_CONFIG_*`
and friends (so a run from a git hook cannot touch the real repository), and
unsets `SSH_AUTH_SOCK`/`GPG_AGENT_INFO`, since the demo shells take typing from
a web page. `check-csp.sh` verifies the page's CSP hashes.

## The browser flow

1. The page reads `location.hash` (`thegn_client::platform::PairingLink`),
   `POST`s the code to `/v1/pair` (`thegn_client::platform::pair`) and gets a
   `tgc1_` control token. The code is in the fragment, so it never reaches a
   server log; it is consumed on first use. The page should then remove the
   fragment (`history.replaceState`).
2. Every control request is a `fetch` with `Authorization: Bearer <token>`.
3. Every WebSocket (attach, events) first `POST`s `/v1/auth/ws-ticket` with
   the bearer and opens the socket with subprotocols
   `["thegn.v1", "thegn.ticket.<ticket>"]`. The ticket is single-use and lives
   about 30 seconds; the server echoes only `thegn.v1`. A browser cannot set
   headers on a WebSocket, and a token must never ride in a URL.

## TUI-mode input proof

For a quick browser-side encoder check, build the web bundle and open
`http://127.0.0.1:8090/#tui`. This uses the isolated in-process demo transport:
the fixture displays the current terminal geometry, truecolor and basic Unicode
samples, SGR mouse/paste/focus mode, and the input bytes it receives. Resize
the browser window, click and wheel over the canvas, type ordinary keys and
chords, and check that the geometry and input receipts update. `q` makes the
fixture exit; `Ctrl+Shift+Space` (or `Cmd+Shift+Space` on macOS) leaves TUI mode.
Both exits should show the native UI again.

For the live browser/PTY check, run `serve-demo.sh` as above and append `&tui`
to its printed pairing URL before opening it in a real browser. The demo server
uses fresh throwaway XDG and HOME directories and loopback-only networking;
TUI mode then opens the daemon's own `thegn` in a real PTY. Record each result
in the THE-2555 issue handoff, with a browser screenshot for the screen checks:

1. Type an ordinary key and a functional key (for example `x` and Up), then a
   modified chord the TUI recognizes (for example `Ctrl+Shift+P`). Confirm the
   TUI responds to each; the fixture check above separately shows the exact
   bytes received by the browser input path.
2. Click a visible TUI control and scroll over the TUI. Confirm the TUI reacts
   to both mouse events. Use the `#tui` fixture to check the SGR mouse receipt
   and its 1-based column and row coordinates.
3. Resize the browser viewport in both dimensions. Confirm the TUI layout
   reflows and the session geometry reports new rows and columns.
4. Confirm the TUI renders its truecolor accents and the basic Unicode samples
   (`─┬─`, `█▓▒░`, `●`) without replacement boxes. Its `TERM=xterm-256color`,
   `COLORTERM=truecolor` and `LC_CTYPE=C.UTF-8` launch environment exercises
   the truecolor/basic-glyph capability path.
5. Press the leave chord (`Ctrl+Shift+Space`) and confirm the native UI returns.
   Enter TUI mode again, quit the TUI itself, and confirm the native UI returns
   through that exit path too.

The deterministic `#tui` fixture receipt and the live daemon/PTY browser pass
cover different boundaries: the fixture exposes received key and mouse bytes,
while the live pass verifies the actual TUI behavior and its terminal
capabilities. Do not mark OpenSpec task 8a.2 complete until both have been
observed and recorded.

The in-process fixture is deterministic and suitable for browser automation;
it checks the browser canvas and encoder path but does not replace the live
daemon/PTY check above.

`prove.sh <state-dir>/demo.env` checks the same path with curl instead of a
browser: CORS preflight for the configured and a foreign origin, pairing (and
that the code is single-use), an authenticated session list, a ticket, the
`101` upgrade echoing `thegn.v1`, and `401` for a reused ticket and for no
credential. It consumes the pairing code, so use it instead of the link, not
as well.

## Security posture

- **Loopback only.** Both listeners bind `127.0.0.1`. `direct` topology
  refuses a non-loopback plaintext bind unless explicitly overridden; this
  script never does.
- **Plaintext.** HTTP and WS carry the bearer token, the ticket and full
  terminal I/O unencrypted. That is acceptable on loopback and nowhere else;
  real remote use needs `topology = "tls-terminated"` or `"tunnel"`.
- **Throwaway state.** The daemon's database, socket, config and the minted
  pairing live under the temp directory and are deleted on exit. `demo.env`
  holds the (single-use) code, readable only by you in that directory.
- **Real processes.** The demo sessions are ordinary unsandboxed processes
  running as you (`THEGN_SANDBOX_BACKEND=none`) in `<state>/work`; the shell
  session can do anything you can. Any page served from the allowed origin can
  use the API once it holds a token, so do not serve untrusted content from
  `STATIC_PORT`.
- The WebSocket routes do not check `Origin`; the single-use ticket (minted
  only by a bearer-authenticated `fetch`, which CORS gates) is the credential.
