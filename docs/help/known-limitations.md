---
id: known-limitations
title: Known limitations
order: 43
---

# Known limitations

This page is the in-app list of known limitations for the public alpha. The
repository's `KNOWN_ISSUES.md` carries the same list with release and packaging
detail; if the two differ, `KNOWN_ISSUES.md` is newer.

## Platforms

- **Linux x86_64 is supported.** Install from a GNU or musl release archive or
  the Nix flake; the GNU archive needs glibc 2.28 or newer, and the musl archive works on any
  distribution.
- **macOS on Apple silicon is supported**; Intel macOS has no release binary.
  Install with `brew install blakeashleyjr/thegn/thegn` (not quarantined). The
  release archive is unsigned; clear quarantine with
  `xattr -dr com.apple.quarantine ./thegn` after a browser download. Set Option
  as Meta/Alt in your terminal. Local host panes get only a soft CPU
  priority (`nice`, or verified utility QoS for background jobs); memory and
  pids ceilings are unavailable there. The sandbox on macOS is best-effort,
  needs Apple `container`, podman or docker, and the `apple` backend has no
  automated runtime coverage.
  See [[terminal-compatibility]] and [[sandboxing]].
- **The `apple` sandbox backend cannot run offline and has no host network.**
  `network = "none"`, and therefore the `sealed` profile, is refused with
  `network-unexpressible` because Apple's internal network still reaches
  services bound on your Mac; `network = "host"` is refused too (`nat` is the
  supported mode). Use podman or docker for offline or sealed worktrees. See
  [[sandbox-network]].
- **Native Windows is under development, with no published binary.** Run
  45091904082 passed the workspace check but failed to compile the service
  test target before any IPC assertion ran; Unix-only callers were gated in
  `7bfff6e660`. The later attempt recorded in `677e917975` passed the
  named-pipe and Job-Object tests but timed out during release linking with
  the old 40-minute producer budget.
  The current budget is 90 minutes; the downloaded-artifact smoke remains
  unproven. Use the Linux build inside WSL2 instead; see [[wsl2]]. WSL2 is
  not yet verified by the maintainers.
- **Windows hosts: Win32-OpenSSH has no connection sharing (ControlMaster).**
  thegn opens one ssh connection per control call there. This is not verified
  on hardware yet. On any OS, a control socket path longer than 84 bytes (a
  long `THEGN_DIR`) also turns connection sharing off, with one warning;
  `thegn doctor` shows `multiplexing off` for such a host. A host reached
  through a jump host (`-J`) never shares a connection. A host whose extra ssh
  args set `-S` uses your control socket, which thegn never checks or removes.
  The shared connection is chosen by the config and key *paths*, not their
  contents, so after you edit one of those files the running connection is
  reused until it closes. Sharing is also off under a
  `THEGN_DIR` that holds whitespace, a quote, a backslash, `%`, `~`, `$`, or a
  repeated slash, which ssh may split or expand in a `ControlPath`.
- **AUR, `.deb`, `.rpm`, crates.io, and `cargo binstall` are not install
  channels yet.** On macOS use Homebrew
  (`brew install blakeashleyjr/thegn/thegn`); on Linux use a release archive
  or the Nix flake. See [[upgrading-and-uninstalling]].

## Interface

- **The TUI has partial localization and left-to-right layout only.** English
  and Japanese catalogs are available, but some chrome remains English. Right-
  to-left locales are not shipped; bidi formatting controls are removed from
  host-composed chrome text while ordinary RTL letters remain intact. Pane
  terminal content is passed through unchanged. Changing `[ui] language` takes
  effect after restarting the host.

- **The tab strip has no overflow indicator.** Use navigation to reach hidden
  tabs; they return when the strip widens.
- **Keys typed before a pane's launch spec is ready are dropped.** Wait for
  sandbox or provider setup to finish before typing into the new pane.
- **The startup-shell watchdog fallback rarely resolves a launch spec on the
  event loop, after a new shell produces no output by its deadline.** If this
  happens, use `thegn doctor` and [[debugging]] to collect diagnostics.

## Sessions

- **After a crash or forced kill, the restored active tab may be one switch
  stale.** A clean quit persists the layout again; see [[daemon-and-sessions]].
- **Relaunch can reattach a live daemon-backed pane** when its daemon and saved session survive. A fallback may say
  “could not reattach a saved pane session”; it opens a fresh pane without the previous process or scrollback. See
  [[daemon-and-sessions]].
- **A remote exec stream that cannot reattach has lost its process.** The agent notice says “the remote exec stream was
  lost and could not be reattached (the sandbox may have suspended); thegn session list shows cause:remote-exec-lost”.
- **Provider sandboxes can remain billable after a worktree is gone.** A kept notice says `sandbox <name> kept (thegn
land --release-sandbox, or env reap, removes it)`; an unreadable ledger also prevents cleanup. Sprites dry runs report
  unrecorded instances but never delete them; owners can remove theirs in the Sprites dashboard. `--apply` destroys only
  eligible recorded, unbound, over-lifetime instances and clears stale ledger records. Vercel dry runs list
  controller-tagged instances absent from the ledger; `--apply` reaps them. A post-land `kept` notice alone does not
  establish eligibility; review the dry run before applying. Doctor's **Remote live readiness** is a local ledger and
  readiness report; use the reap dry run for live listings.
- **Worktree removal can leave SSH processes or sockets behind.** Cleanup is bounded and may report “could not reap
  remote SSH sessions for <path>: <error>”. After connectivity returns, check that worktree on its host and
  `$HOME/.cache/thegn/dtach/` or `$XDG_RUNTIME_DIR/thegn/dtach/`. Provider SSH connections using the VPS SSH shim may
  report “Host key verification failed.”; per-instance pins are under `$XDG_STATE_HOME/thegn/vps/known_hosts.d/`.
- **A configured fleet budget can refuse new sandboxes when usage is unknown.** The message starts `cannot verify fleet
budget for <provider>` and says a new sandbox is refused while `[placement.fleet_budget.<provider>] max_hourly` is
  set. Restore provider inventory access or adjust that budget setting. A separate cap refusal says the provider's burn
  “is at its max_hourly”; use `thegn fleet list` to identify a sandbox to stop or destroy, or raise the cap.

## Remote serving

- **Direct `thegn serve` traffic is plaintext.** It binds to loopback by
  default and refuses non-loopback plaintext without the explicit unsafe
  override; use a same-host TLS terminator or encrypted tunnel for remote
  access, and see [[mobile-access]].
- **`route_to_host` can hold off-host provider worktrees from automatic
  draining.** If the host cannot verify the provider source it holds the row
  for review rather than folding it; see [[merge-queue]].
- **A Sprites interactive (pty) exec can drop the line break after its first
  line of output.** The Sprite sends that first line without its CRLF, so the
  next line starts on the same row; later lines are unaffected. Non-pty execs
  keep it. This is upstream of thegn; see [[environments]].

## Security model

- **`sealed-tunnel` refuses to launch when a VPN is configured.** Use `sealed`
  without the tunnel requirement, or resolve the VPN configuration before
  retrying; see [[sandboxing]].
- **Allow/block lists (`network_allow`, `network_block`) are advisory on local
  backends and enforced through policy APIs on Sprites and Vercel.** See
  [[sandbox-network]].
- **A VPN sidecar routes traffic but is not an exclusive route; it does not
  confine the sandbox.** See [[sandbox-network]].
- **`network_audit` is a podman `network` event feed (attach/detach), not a
  DNS or connection log.** See [[sandbox-network]].
- **`smol`, `wsl` and `appcontainer` are reserved: accepted by config, not
  implemented, never selected.** See [[sandbox-backends]].
- **Docker Desktop sandbox binds are best-effort.** Treat those binds
  as unverified when relying on sandbox isolation; see [[sandboxing]].
- **Provider placements without an enforceable isolation request are reported
  as `provider-managed (unverified)`.** Review the provider's isolation
  guarantees before using that placement; see [[sandboxing]].
- **The default `standard` profile hides well-known credential files and
  sibling repositories, but the rest of `$HOME` stays readable.** Secrets kept
  elsewhere in home remain visible, and it is not a boundary against a hostile
  agent. The opt-in `sealed` profile hides all of `$HOME`. See [[sandboxing]]
  and [[sandbox-profiles]].
- **Plugins are sandboxed on Linux and macOS only.** There a plugin runs under
  bwrap (Linux) or a generated `sandbox-exec` profile (macOS) unless you set
  `trusted_native = true`. A plugin whose declared capabilities cannot be
  enforced is refused, and the message names `trusted_native = true` as the
  escape hatch. On other platforms a plugin is refused unless you set it. A
  `trusted_native` plugin runs unsandboxed as your user. Enable only plugins you trust; see [[plugins]].
- **Local bind sources are not bound to the inode the backend consumes.**
  bwrap and systemd resolve source pathnames during launch. For OCI launches,
  thegn refuses local writable sources whose final component is a symlink, then
  compares host-side identities before and after creation and removes a
  container if the pathname still differs. That check cannot detect a source
  swapped while the engine resolves it and restored before re-attestation.
  A writable mount containing another mount's source makes this especially
  risky; the default plan has no such overlap. Do not treat local bind mounts as
  race-safe against concurrent same-UID processes. See [[sandbox-security-model]].
- **Ubuntu 24.04 AppArmor can restrict bwrap user namespaces.** `bwrap` may be
  installed but unusable, so thegn's bounded availability probe declines it and
  `thegn doctor` shows the profile remedy, rootless Podman, or a lower
  `isolation_floor`. See [[sandbox-backends]].

## Experimental subsystems

- **Remote offload is stable.** Sprites and Vercel environments (and `thegn
job run` on them), SSH/mosh remote workspaces, host placement and the
  `thegn serve`/`attach`/`pair` client/server mode work on the stable channel.
  Direct Iroh (`serve --iroh-direct`, `pair direct`) is available on stable
  but has no recorded live verification; relay mode (`serve --iroh-relay`)
  requires the dev channel until M-POL-15 graduates it. Kubernetes placement
  and providers other than Sprites and Vercel (Fly, Hetzner, Machine0, Daytona)
  have no recorded live verification on this release, so treat them as
  experimental. SSH remotes have no recorded paid or multi-host soak on this
  release, and mosh needs `mosh-server` on the remote host. Neither has a
  recorded paid live run on this release yet; see [[environments]] and
  [[vercel-sandbox]].
- **A long outage loses the layout of a direct Iroh client.** When
  `thegn --connect peer:NAME` cannot reach the server for about 30 seconds, its
  panes stop reconnecting. After a two-minute outage the client shows one new
  shell instead of its split; the original sessions keep running on the server.
  After a server restart the client reopens the same panes with new shells and
  reports that the old sessions died. `serve` picks a new UDP port each time it
  starts, so a direct profile without a relay or port forward needs a new
  invitation after a restart. These results come from an automated test on one
  machine, not from a live run.
- **Voice dictation is stable but opt-in and build-dependent.** Native
  capture + Whisper ship in the Nix package and the macOS Apple silicon release
  (14.2+); the Linux glibc 2.28 tarball and musl build omit them and report
  "not built into this binary". The model (about 141 MiB) downloads on first
  setup; see [[voice]].
