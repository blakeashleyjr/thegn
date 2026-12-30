---
id: share-and-forward
title: Share & port forwarding
order: 11
contexts: [panel:share, panel:forward]
actions: [share-worktree-port, stop-worktree-share, open-shares]
---

# Share & port forwarding

Two ways a worktree's dev server reaches a browser.

## Ingress shares (`[share]`)

`Alt-Shift-S` (share-worktree-port) shares a port from the focused
worktree at a URL or ticket whose reach depends on the provider: bore and
frp are public, a Tailscale share is tailnet-only unless `funnel = true`,
and an iroh share is a peer-to-peer ticket. The [[panel]]'s **system → share** section
lists every active share: `↵` copies the URL, `o` opens it in the
browser, `n` starts a share, and `x` stops the highlighted share (the
stop-share action stops them all). The row stays `stopping…` until the tunnel
client exits; then its saved entry is removed, so it will not return on the
next launch. A failed share shows its
reason and can simply be retried. If a tailscale share's teardown cannot be
confirmed, it stays in the list as failed with the reason and keeps its saved
entry; stopping it again retries the teardown. If thegn cannot stop a bore,
frp or iroh client, that share also stays in the list as failed with the
reason and keeps its saved entry (shown as `failed` in `thegn share list`;
`"state": "failed"` with `--json`). A
restart on that port is refused until stopping it again succeeds. At the
panel's full width the list gains a detail column with the untruncated URL (or
iroh consumer command), provider, and reach.
Pressing `o` on an iroh ticket or socket share with no browser URL reports that
there is no browser link; `↵` still copies the endpoint.
The bottom status bar shows a `⇅` chip while anything is
shared; activating it opens a detail popup listing the shares (the
`open-shares` action opens the panel section instead).

From the command line, `thegn share stop <port>` tears down a Tailscale share
and removes its saved record only after teardown is confirmed; on failure it
exits nonzero and keeps the record so you can retry. A share started by a
foreground `thegn share start` ends when that command is interrupted after
startup has returned a running client; if the tunnel client cannot be confirmed
stopped, the command exits nonzero and keeps the saved record as `failed`. If
that client exits on its own, `share start` removes the record and exits
nonzero, because the port is no longer shared. Before startup returns, provider
cleanup is best effort and a failed startup removes the pending record. Use
`thegn share stop <port> --forget` only to remove the saved record; it does not
touch the tunnel.

A share started through the control API (`shares.start`, admin scope; the
`share-worktree-port` action over `actions.invoke`) belongs to the daemon, not
to the window that asked: it stays up after every window and client has closed,
and the daemon does not idle-exit while it holds one. `shares.stop` (write
scope) stops it. The daemon refuses to start a share on a port that already has
a saved record from a thegn window or `thegn share start`, and leaves such a
share alone when asked to stop. When the daemon itself stops, its tunnels stop
with it and the saved records stay, so the next thegn window restores them.
`forwards.add` and `forwards.remove` do the same for a port forward. Shares you
start from the thegn window's own key or panel are still owned by that window.

On Linux, `thegn share list` marks a share whose `thegn share start` process
has exited (`up (owner exited)`; `"owner_state": "exited"` with `--json`).
`thegn share stop` names that process and still asks you to check the client
and use `--forget`; a share owned by a running `thegn share start` is never
restarted by the thegn window when it opens.
A Tailscale `thegn share stop` records the share as `stopping` before teardown,
so an interrupted stop stays `stopping` and stopping it again retries. The
`thegn share list` command appends `(retry: thegn share stop)`, `(needs reconcile)`
or `(needs teardown)` when a row needs recovery; `--json` carries a `recovery`
field. A Tailscale row whose serve teardown is still pending in the sidecar
record gains a `(teardown pending; ...)` hint and `"teardown_pending": true`
with `--json`; a pending port with no share record prints its own line. A missing owner is treated as unverified, so a healthy host-supervised
share or a pre-v101 row can also receive a recovery hint.
When a Tailscale teardown cannot be verified, the port is kept as pending on the
sidecar record and the error tells you to retry with `thegn share stop <local port>`.
When thegn opens, a saved `starting` share whose `thegn share start` process has
exited is recorded as `failed` (stop it to retry the teardown), and an `up`
share thegn could not restart is recorded as `unknown`, which `thegn share list`
shows as `(needs reconcile)`.
`thegn share start` refuses a port that already has a saved share; stop it
first, or use `--forget` for a stale record. Simultaneous starts with the same
persisted worktree key and port are serialized by the saved record, so only
one can launch. Explicit path aliases can produce different persisted keys;
for example, `--worktree .` and its absolute path can be claimed separately.
It records the share as `starting` before the tunnel comes up. If saving the
live provider state fails and child teardown cannot be verified, `share start`
exits with an error and keeps a
`failed` row for recovery instead of dropping the pending record.
`thegn share stop <port>` also tears down a Tailscale share left in `starting`
or `failed` state.
A Tailscale share runs `tailscale serve` in the worktree's VPN sidecar through
the container runtime and container id recorded when that sidecar starts. If a
running sidecar has no runtime record, share start refuses and stop cannot
verify teardown; restarting the worktree sandbox lets thegn record the runtime.
Stopping a share in thegn while it is still starting cancels the start, so
the tunnel does not come up after the stop request.
A Tailscale share reports its URL only after `tailscale serve status` in the
sidecar shows it; if it does not, the serve is turned off and the share fails.
The foreground `thegn share start` client inherits the host process group.
Teardown reaps the direct child and joins its output readers; descendants may
survive that cleanup. The supervised share path runs the client in its own
process group. Stopping it sends TERM to the group, then KILL after a short
grace period if processes remain. That grace period still applies when the
group leader exits before a descendant finishes its TERM handler; the row stays
`stopping…` until the group has exited.
A Tailscale share cannot restart on a port whose previous share is still
stopping; wait for teardown to finish first.

For FRP, set `share.frp.vhost_http_port` to match the server's `vhostHTTPPort`
(default 80), and `share.frp.vhost_https_port` to match `vhostHTTPSPort`
(default 443). The default listener port is omitted from the URL; a configured
nondefault port is included.

Each share provider has a different credential channel and limit:

- bore receives its secret through `BORE_SECRET`, never on the command line.
  The child's environment is readable by other processes running as the same
  user (for example through `/proc/<pid>/environ`); this is an accepted risk.
  `extra_args` containing `--secret` or `-s` are refused.
- frp reads its token from a generated `frpc.toml` in the share's private state
  directory (directory mode 0700, file mode 0600).
- Tailscale has no secret held or passed through thegn; the VPN sidecar's own
  node identity serves the share.
- iroh has no shared secret: its printed ticket is the capability, and anyone
  holding it can connect.

Clients start with a minimal environment that omits HOME, D-Bus, `IROH_SECRET`
and provider credentials (other than the client's own channel above). Literal
`secret` or `token` values in `config.toml` are
stored in plain text; move them to `"env:NAME"` or `"file:PATH"`. Move any bore
secret passed through `extra_args` to `[share.bore] secret` instead.
When `[share.bore] secret` is omitted or empty, Bore starts without a secret.
An explicitly configured Bore `secret` reference must resolve, including
`env:BORE_SECRET`; an unset variable, or a missing, empty or refused file,
stops the share with an error naming the setting instead of starting it without
credentials. FRP's default `env:FRP_TOKEN` remains optional when unset. Any
other configured FRP `token` reference must resolve.

## Auto port forwards (`[forward]`)

For sandboxed worktrees ([[sandboxing]]), dev-server ports detected inside
the local container sandbox (podman or docker) are forwarded to the Thegn
process host for local browser preview. `bind` defaults to loopback; a
non-loopback bind is refused unless `[forward] allow_external_bind = true`.
This route is supported for local container sandboxes only. SSH/Mosh placements
also support a private, loopback-only preview forward to the selected discovered
service; Kubernetes, managed-provider and agent-only placements do not currently
have a supported private preview transport. A `localhost` URL always names the
machine where the browser runs; a service’s remote loopback URL is not a
client-reachable preview. Unsupported placements require the provider’s own
authorized forwarding workflow or a browser on that host.
SSH preview URLs use the client's loopback address and the selected app port.
The selected preview forward binds only to client loopback; SSH configuration
files remain active and may define additional SSH forwards.
If a local port conflict remaps that port, configure a dev server's browser-
facing WebSocket/HMR port accordingly (Vite: `server.hmr.clientPort`). Vite's
`server.allowedHosts` checks hostnames, and IP addresses are allowed by default.
The forward carries raw app TCP, including HTTP and WebSocket traffic, and opens
the site in a top-level tab.
The **system → forward** section lists the
active forwards: `↵` copies the preview URL, `o` opens it, `n` starts
watching a port, `a` adds a container port (the host port is auto-picked within
`[forward]`'s range and the bind host follows `[forward]`), and `x` removes a
forward.
If you queue `a` and switch worktrees before the detector handles it, the
request is declined with a status message and no proxy starts for the old
target.

Forwards go through the one container runtime (podman, docker, or rootful
podman) that holds the worktree's container. If more than one runtime has a
container of that name, forwarding is paused for that worktree and the status
line says why.

When a local client closes only its request side, the host bridge closes the
sandbox process's stdin and keeps relaying its response until stdout closes.
The production `socat` bridge waits 0.5 seconds after EOF by default, so a
sandbox service that waits longer before replying may still lose that reply.

Reverse tunnels have a per-run connection cap (`forward.reverse_max_connections`,
default 256, applied on both ends of the tunnel) and a process-wide host cap
(`forward.reverse_max_connections_total`, default 1024). Zero rejects all
connections; values above Tokio's internal permit maximum are clamped. The
process-wide value is read when the first reverse tunnel starts, so restart
thegn to change it. The `[forward]` deadlines `reverse_write_stall_secs`
(default 60), `reverse_idle_secs` (default 7200), and
`reverse_lifetime_secs` (default 86400) apply on both ends of the tunnel. A
write-stall value of 0 uses 60 seconds; idle and lifetime values of 0 disable
those deadlines. Values are read when a tunnel starts, and its automatic
reconnects reuse them. When thegn next arms the worktree's reverse tunnels
(for example on switching to it), a tunnel whose sandbox, resident bridge, host target, deadlines or
`reverse_max_connections` changed is restarted with the new values, and a
tunnel whose port is no longer requested (a removed
`[sandbox.home] reverse_forwards` spec, or no host nix cache) is stopped. Only the
active worktree has reverse tunnels: switching away from it (also to a
terminal), closing it or destroying it stops them, and switching back starts
them again. If destroying its sandbox fails, they return the next time you
switch to the worktree. A tunnel also
stops when the provider reports that the sandbox no longer exists. The
idle, lifetime and write-stall deadlines are configurable; the dial timeout
and retry behavior stay fixed. A local write stall closes that connection, while a stall of
`reverse_write_stall_secs` writing to the shared tunnel ends the tunnel run;
the host supervisor reconnects it with bounded backoff. Connections share one
outbound queue on the tunnel, so on a slow link a busy connection can wait for
its turn longer than `reverse_write_stall_secs`; that wait is not a stall and
does not close the connection while the tunnel keeps moving data. On the sandbox side,
transient accept errors such as running out of file descriptors are retried
with a short backoff instead of stopping the tunnel. Rejection warnings are
limited to one per minute per reason across the process. With `THEGN_PERF=1`,
the perf rollup also reports per-interval rejection counts when any have
changed.

Reverse-forward targets use `5432` for the same loopback port inside and
outside the sandbox, `8080:5432` for a different host loopback port, or
`8080:db.lan:5432` for an explicit host. Explicit targets accept DNS names,
IPv4 literals, and bracketed IPv6 literals with nonzero ports. Extra separators
and malformed address brackets are rejected before a listener starts; parsing
checks syntax without resolving DNS.

## Frontend preview discovery (`[preview]`)

When `[preview] enabled = true`, thegn discovers a target from explicit
`preview.ports`, literal `--port`/`-p`/`PORT=` values in `package.json`'s
`dev` and `start` scripts, and loopback URLs printed by a worktree pane. It
never runs package scripts or launches a server. Config and package files are
read once at startup and again after a worktree switch or config reload; pane
and sandbox lifecycle events update the target without an idle poll.

The selected target appears at the top of **system → forward** with its port,
source, URL, and one of five honest states: `up` means a live pane/provider
event proves reachability, `seen` means a port appeared in pane output without
a reachability probe, `configured` means an explicit config target has no live
runtime evidence, `down` means a watched process or forward ended, and
`unknown` means the runtime has no event source. Package-script targets show
`unknown` until runtime events establish more. `unknown` is not treated as
a failure: `↵` still copies the URL and `o` still opens it in the configured
external browser (`[forward] browser`: an argv template with `%s` for the URL,
no shell; an explicit value is final, otherwise `$BROWSER`, then the OS opener;
an unusable `$BROWSER` value is ignored and the OS opener is tried;
only http/https URLs are opened; also used by `open_on_detect`). The active
worktree also gets a compact preview token in the sidebar.

Opening a preview uses the selected URL unchanged as a top-level page in the
configured external browser. The app keeps its own origin, navigation, forms,
cookies, and hot-reload WebSocket, so a framework's normal HMR update appears
without thegn proxying or re-rendering the app. thegn does not embed a browser
engine, import a browser profile, or inject its own browser identity. If a
future web surface offers an embedded view, it must also offer this ordinary
tab; embedding is never the only way to open the app. Reopening with `o` (or
copying with `↵`) snapshots the target's last known state
first: `up` needs no suffix, `seen`/`unknown` say
`(not answering yet)`, and `down` says `(server stopped)` while a fresh probe
runs. An unavailable target reports that no preview is selected (or that the
selected preview target is unavailable).

Opening is only a browser hand-off: it never starts a dev server or package
script, and never creates a public share. The bounded `preview.fetch`
diagnostic is a separate credential-free GET for preview metadata; it does not
carry app traffic, cookies, authorization, or a browser profile.

An in-terminal browser is an optional drawer runtime occupant named `preview`.
When the installed drawer tool registry provides that occupant, it receives the
selected URL as ordinary argv/environment context and runs as a contained PTY;
the drawer owns its pooling and persistence. Without that registry entry the
preview drawer is unavailable and external `o` remains the supported path.

`[share]` is off until a provider is configured; **auto-forwarding is on
by default** for container-sandboxed worktrees (`[forward] auto = false`
disables it) — see the [[config-reference]].
