# Known issues — public alpha

thegn is in public alpha. This page lists known limitations that can affect
users; it is not a complete list of bugs or planned work. See the
[`CHANGELOG.md`](CHANGELOG.md) for release changes and
[`README.md`](README.md#install) for installation instructions. Please report
reproducible problems that are not listed here.

## Supported platforms and install channels

- **Linux x86_64 is supported.** Install from the GitHub release tarball
  (GNU or musl) or the Nix flake. See [README install](README.md#install) and
  [release instructions](RELEASING.md).
- **macOS on Apple silicon is supported** and tested on real hardware. Install
  with `brew install blakeashleyjr/thegn/thegn` or the release archive (unsigned,
  unnotarized). Intel macOS has no release binary. The `apple` sandbox backend
  has unit tests but no automated runtime coverage, and macOS has no CPU caps.
  Set Option as Meta/Alt in your terminal; `thegn doctor` names the setting.
  See [terminal compatibility](docs/help/terminal-compatibility.md). For a
  browser-downloaded archive, clear quarantine before first launch with
  `xattr -dr com.apple.quarantine ./thegn`.
- **The `apple` sandbox backend cannot run offline and has no host network.**
  `network = "none"`, and therefore the `sealed` profile, is refused with
  `network-unexpressible` because Apple's internal network still reaches
  services bound on the Mac; `network = "host"` is refused too (`nat` is the
  supported mode). Use podman or docker for offline or sealed worktrees.
- **Native Windows is under development and is not supported.** No Windows
  binary is published. Run 45091904082 passed the workspace check but failed
  to compile the service test target before any IPC assertion ran; Unix-only
  callers were gated in `7bfff6e660`. The later attempt recorded in
  `677e917975` passed the named-pipe and Job-Object tests but timed out during
  release linking with the old 40-minute producer budget. The current budget
  is 90 minutes; a complete producer and downloaded-artifact smoke run remains
  unproven. Use the supported Linux
  x86_64 build inside WSL2 on a Windows host; see the
  [Windows and WSL test handoff](docs/superpowers/guides/windows-wsl-test-handoff.md).
- **Homebrew works** (`brew install blakeashleyjr/thegn/thegn`, from the
  `homebrew-thegn` tap, updated each release). AUR publication is pending
  owner setup and is not an install channel yet; see
  [RELEASING.md](RELEASING.md#deferred-release-channels).
- Standalone `.deb` and `.rpm` assets are attached to releases, but their clean
  system install, upgrade, and uninstall rehearsal is pending. They are not a
  supported install channel. See the
  [release install-path table](RELEASING.md#install-paths-this-enables).

## UI

- **Tab-strip overflow.** When the center strip is too narrow, tabs that do
  not fit are omitted without an overflow indicator. The tabs remain available
  through navigation and return when the strip widens. Tracked in
  [`tasks.md`](tasks.md) under “Tab-strip overflow indicator.”
- **Keys typed before a pane launch spec is ready are dropped.** During lazy
  materialization, input typed before the spec arrives does not reach the new
  shell. This is most visible during sandbox or provider bring-up.

## Performance

- The startup-shell watchdog's clean-shell fallback resolves a launch spec on
  the event loop. This happens only after a new shell has produced no output by
  its deadline.

## Daemon and remote serving

- **Direct `thegn serve` traffic is plaintext.** Direct mode defaults to a
  loopback bind and refuses non-loopback plaintext unless the explicit unsafe
  override is enabled. Use a same-host TLS terminator or an encrypted tunnel
  for remote access; bearer credentials do not provide confidentiality.
- **`route_to_host` may hold off-host provider worktrees from
  automatic draining.** If the host cannot verify the provider source, it holds
  the row for review rather than folding it. See
  [`docs/help/merge-queue.md`](docs/help/merge-queue.md#across-hosts).
- Remote and provider surfaces have a deferred security audit; do not
  treat RDP, VNC, Telnet, SFTP, serial, public sharing, or multi-user parity as
  product promises.

## Concurrency

- **Active-tab persistence is not synchronous.** Focus changes are written in
  the background, and writes for one session are applied in order, so a late
  older write no longer overwrites a newer one. After a crash or forced kill
  the restored active tab can still be the previous one if the last switch had
  not finished writing. A clean quit re-persists the full layout.

## Security model limits

- From a source checkout, `just security-e2e` runs the sandbox-to-control
  regression suite on Linux with `bwrap` and working user namespaces. It is not
  part of `just ci` or the default CI gate.
- `sealed-tunnel` refuses to launch when a VPN is configured because thegn
  cannot yet enforce that the tunnel is the only network route. Docker Desktop
  sandbox binds are best-effort and unverified.
- Allow/block lists (`network_allow`, `network_block`) are advisory everywhere
  except Sprites, where they are translated to its own policy API. A VPN
  sidecar routes traffic but is not an exclusive route and does not confine the
  sandbox. `network_audit` is a podman `network` event feed (attach/detach),
  not a DNS or connection log. `smol`, `wsl` and `appcontainer` are reserved:
  accepted by config, not implemented, never selected.
- Provider placements without an enforceable isolation request are reported as
  `provider-managed (unverified)`; their isolation is not verified by thegn.
- Remote offload (Sprites and Vercel environments and `thegn job run` on
  them, SSH/mosh remote workspaces, host placement, and `thegn serve`/`attach`/
  `pair` client/server mode) is supported on the stable channel. Kubernetes
  placement, direct Iroh and providers other than Sprites and Vercel have no
  recorded live verification on this release. Plugin app tabs are available
  on the stable channel; plugin processes are native and unsandboxed.

## Distribution

- macOS release archives are unsigned and unnotarized. A browser download is
  quarantined; remove the attribute with the command above before first launch.
  Homebrew downloads are not quarantined.
- The Homebrew formula is rendered from `packaging/homebrew/thegn.rb.tmpl`
  during release packaging and copied to the tap after each release. AUR
  publication is pending repository, environment, and key setup.
- `.deb` and `.rpm` assets are unrehearsed, and crates.io / `cargo binstall`
  remain deferred. Details are in
  [RELEASING.md](RELEASING.md#install-paths-this-enables).
