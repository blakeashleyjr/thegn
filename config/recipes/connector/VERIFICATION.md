# Connector verification record

**Host:** NixOS 27.05, Linux x86_64 (`Linux 7.3.9`).  
**Run date:** 2026-12-18 UTC.  
**Evidence:** Local outputs captured by `scripts/spikes/ws09-p0-02.sh` in its default mode and targeted local checks. The script's draft rows were corrected below where its result did not match the actual capture.

## Decisions

- **Tailscale:** The installed CLI advertises `login --login-server`; `tailscale nc` accepts a hostname or IP and port. Use those documented command forms. Only the stopped-daemon status was observed; logged-out and up status codes remain unverified.
- **dumbpipe ticket:** The installed tool and source are absent, so acceptance through environment or stdin is unverified. Thegn's current `lower_iroh` source passes the ticket as a positional argument to `dumbpipe connect-tcp`; WS09-P7-03 cannot choose the move-versus-residual path from this run.
- **tmux:** The installed tmux 3.8 accepted `new-session -d -A -s <name>` and created the named local session. This settles presence of `-A` and `-s` for that version.
- **git bundle:** The corrected local full and incremental stdout-bundle checks passed on Git 2.56.1. This version is outside the requested 2.30–2.54 range, so the cross-version decision remains unverified.
- **All other unavailable or unrun connector rows:** Keep at `documented-only` until the exact command or fixture check in the table is run. No vendor-document evidence was collected in this run.

## Results

| Recipe or topic | Command run (or exact command still needed) | Tool version | Date | Result | Evidence level | Decision |
|---|---|---|---|---|---|---|
| Tailscale stopped status | `tailscale status` | 1.106.5 | 2026-12-18 | Exit 1; stderr: `failed to connect to local tailscaled; it doesn't appear to be running` | verified on this host | Stopped daemon returned 1. |
| Tailscale logged-out status | `tailscaled --tun=userspace-networking --state=/tmp/tailscale-ws09.state` then `tailscale status` before login | 1.106.5 | 2026-12-18 | Not run; daemon state scenarios were not started | still unverified | still unverified: run the command with an isolated userspace daemon and record its status exit code. |
| Tailscale up status | `tailscaled --tun=userspace-networking --state=/tmp/tailscale-ws09.state` then authenticate a test node and run `tailscale status` | 1.106.5 | 2026-12-18 | Not run; no test tailnet authentication was performed | still unverified | still unverified: run the command with an isolated authenticated userspace daemon and record its status exit code. |
| Tailscale login server flag | `tailscale login --help` | 1.106.5 | 2026-12-18 | Exit 0; help includes `--login-server value` | verified on this host | Use `tailscale login --login-server <url>`. The login itself was not attempted. |
| Tailscale netcat | `tailscale nc --help` | 1.106.5 | 2026-12-18 | Exit 0; usage is `tailscale nc <hostname-or-IP> <port>` | verified on this host | Use the displayed host and port form. |
| cloudflared Access SSH | `cloudflared access ssh --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate cloudflared and run `cloudflared access ssh --help`. |
| cloudflared Access login | `cloudflared access login --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate cloudflared and run `cloudflared access login --help`. |
| kubectl exec stdin binary safety | `kind create cluster; kubectl exec -i POD -- cat < 50 MB; sha256sum` | kubectl 1.37.4; kind absent | 2026-12-18 | Not run; `kind` is absent. No 50 MB hash pair was produced. | still unverified | still unverified: run the 50 MB sha256 round trip on a local kind cluster. |
| Lima shell | `limactl shell --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate limactl and run `limactl shell --help`. |
| Lima ssh.config location | Start a disposable Lima instance, then `find "$HOME/.lima" -name ssh.config -print` | absent | 2026-12-18 | Not run; Lima is absent | still unverified | still unverified: create a local instance and record the generated ssh.config path. |
| Incus exec interactive flags | `incus exec --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate incus and run `incus exec --help`. |
| Multipass exec | `multipass exec --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate multipass and run `multipass exec --help`. |
| dumbpipe connect-tcp flags | `dumbpipe connect-tcp --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate dumbpipe and run `dumbpipe connect-tcp --help`. |
| dumbpipe ticket environment/stdin support | Read the installed dumbpipe source for `connect-tcp` ticket input | absent | 2026-12-18 | Not run; dumbpipe binary and source are absent. Current thegn caller uses positional argv (`crates/thegn-svc/src/host/mod.rs`, `lower_iroh_with`). | source read | still unverified: inspect the source for the installed dumbpipe version; do not move the ticket based on help text alone. |
| wstunnel client stdio form | `wstunnel client --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate wstunnel and run `wstunnel client --help`. |
| NetBird status JSON | `netbird status --json` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate netbird and run `netbird status --json`. |
| ZeroTier CLI | `zerotier-cli info` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate zerotier-cli and run `zerotier-cli info`. |
| Nebula flags | `nebula -help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate nebula and run `nebula -help`. |
| zrok private access | `zrok access private --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate zrok and run `zrok access private --help`. |
| step SSH | `step ssh --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate step and run `step ssh --help`. |
| opkssh | `opkssh --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate opkssh and run `opkssh --help`. |
| Eternal Terminal | `et --help` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate et and run `et --help`. |
| shpool attach force flag | `shpool attach -f` | absent | 2026-12-18 | Not run; executable absent from PATH | still unverified | still unverified: install/locate shpool and run `shpool attach -f`. |
| tmux wrapper flags | `tmux -S /tmp/ws09-tmux-<pid>.sock new-session -d -A -s ws09-p0-02-proof` | tmux 3.8 | 2026-12-18 | Exit 0; the named session was created and then the temporary server was stopped | verified on this host | `new-session -A -s <name>` is available on tmux 3.8. |
| systemd-ssh-proxy over vsock | In a local VM: `ssh -o 'ProxyCommand=systemd-ssh-proxy vsock/<cid>' <user>@<guest>` | absent | 2026-12-18 | Not run; systemd-ssh-proxy and a local VM were unavailable | still unverified | still unverified: run the command through a local VM and record the result. |
| Git bundle stdout, Git 2.56.1 diagnostic | `git bundle create - refs/heads/main`; `git bundle create - refs/heads/main ^<tip>`; fetch both files into bare repositories | 2.56.1 | 2026-12-18 | Both fetches succeeded; full and incremental tips matched (`c24f778b61292449ab5ac3e35ff42b1d7af40353`). The first shared-script attempt failed because it fetched into checked-out branches; the corrected bare-repository check passed. | verified on this host | Diagnostic only; outside requested version range. |
| Git bundle stdout, versions 2.30–2.54 | Run full and incremental bundle commands and fetch from files using each Git binary from 2.30 through 2.54 | Binaries absent | 2026-12-18 | Not run; only Git 2.56.1 is installed. | still unverified | still unverified: `GIT_BINS=/path/git-2.30:...:/path/git-2.54 scripts/spikes/ws09-p0-02.sh <outdir>` after correcting receiver refs to avoid checked-out branches. |
| Debian 12 decoder presence | `podman run --rm debian:12 sh -c 'command -v zstd; command -v gzip'` | podman available; image not checked | 2026-12-18 | Not run; image pull/probe was not enabled | still unverified | still unverified: run the exact command and record presence of both tools. |
| Ubuntu 24.04 decoder presence | `podman run --rm ubuntu:24.04 sh -c 'command -v zstd; command -v gzip'` | podman available; image not checked | 2026-12-18 | Not run; image pull/probe was not enabled | still unverified | still unverified: run the exact command and record presence of both tools. |
| Alpine 3.20 decoder presence | `podman run --rm alpine:3.20 sh -c 'command -v zstd; command -v gzip'` | podman available; image not checked | 2026-12-18 | Not run; image pull/probe was not enabled | still unverified | still unverified: run the exact command and record presence of both tools. |
| Fedora 41 decoder presence | `podman run --rm fedora:41 sh -c 'command -v zstd; command -v gzip'` | podman available; image not checked | 2026-12-18 | Not run; image pull/probe was not enabled | still unverified | still unverified: run the exact command and record presence of both tools. |
| macOS 15 decoder presence | `command -v zstd; command -v gzip` on macOS 15 | not available on this Linux host | 2026-12-18 | Not run; this host is Linux | still unverified | still unverified: run both commands on macOS 15. |
