# Design — Linux confinement

This change specifies the WS03 Linux contract. The three spike procedures are
in `docs/superpowers/specs/sandbox-remote-spikes/WS03-P0-01.md` through
`WS03-P0-03.md`. Their result records stand as follows (B8):

- **WS03-P0-01** (`docs/audits/linux-confine-2026-11/apis.md`): partial, fail
  closed. landlock 0.4.7 has no UDP network rights (only `BindTcp` and
  `ConnectTcp`), so nothing here depends on UDP rules; the Landlock-only port
  pin uses TCP connect. seccompiler 0.5.0 `Dword` and `MaskedEq` behaviour is
  unverified, so the terminal-ioctl rule is stated on the observable low-32-bit
  comparison and may lower to hand-written BPF. `RestrictionStatus` reports only
  aggregate enforcement and cannot name a dropped right, so an aggregate
  `PartiallyEnforced` result counts as a partial Required right.
- **WS03-P0-02** (`docs/audits/linux-confine-2026-11/exec-cost.md`):
  provisional, no helper shape selected. Under its rule (self-exec unless the
  bare-exec p95 overhead exceeds 8 ms on a reference machine) the preliminary
  6.4 to 6.6 ms VM observations keep self-exec as the default, so the first
  requirement names `thegn __sandbox-exec`. If the dev-host or aarch64
  reference run selects `[[bin]] thegn-confine-exec`, that requirement's
  invocation and materialisation source must be amended in this change before
  WS03-P1-06 or P1-06b merges; the materialisation, policy, refusal and exit
  code rules are unchanged by that choice.
- **WS03-P0-03** (distro userns matrix): no result record is checked in. The
  requirements therefore fix only the reporting contract (observed
  `UsernsStatus`, `Unknown` treated as unavailable) and no per-distro
  classification. Hosts are unavailable until the matrix records them.

`standard` is an accident guard, not a boundary against a hostile agent. Only
`sealed` with `workspace.mode = "private-copy"` is the boundary tier. bwrap
plus the helper may qualify untrusted launch classes only after the WS03-P7-01
escape corpus passes. systemd and Landlock-only remain interactive-pane
backends and never qualify: without user namespaces there is no filesystem
boundary, and neither supplies a private `/tmp`.

## Runtime shape

The main `thegn` executable handles the hidden `__sandbox-exec` entrypoint and
execs the payload in place. It is materialised once per process from
`/proc/self/exe`, off the event loop, into a SHA-256-addressed state directory
with a 0700 directory and 0500 file, using a temporary file and rename. The
policy is a non-secret versioned argv value. bwrap and systemd mount-property
launches expose it as `/run/thegn/bin/thegn`; Landlock-only launches execute
the copy at `$XDG_STATE_HOME/thegn/bin/<sha256>/thegn`. The helper is never
resolved through `current_exe()`. It refuses with one stderr line and exits
126; payload exec ENOENT exits 127.

## Confinement mechanisms

- `thegn-confine` owns policy types, capability floors, and lowering. Each
  capability is Required, BestEffort, or NotRequested. A missing Required
  mechanism refuses before spawn; a partially applied Required Landlock right
  exits 126 with `landlock-partial`.
- Seccomp checks ioctl command low 32 bits and blocks TIOCSTI `0x5412`,
  TIOCLINUX `0x541C`, TIOCCONS `0x541D`, and TIOCSETD `0x5423`.
- Interactive bwrap panes retain their controlling terminal; only batch
  launches may use `--new-session`. Landlock grants terminal access only to
  `ttyname(0)`, `/dev/tty`, and `/dev/ptmx`, with read-write and `IOCTL_DEV`;
  it adds no `/dev/pts` rule, and nested `openpty()` uses `TIOCGPTPEER`.
- bwrap availability uses one bounded run with the real flag shape off the
  event loop, cached while Present and retried after 30 seconds while Absent.
  Startup must not run bwrap before first frame.
- systemd property attestations are checked inside the unit before payload
  exec. A missing effect exits 126 as `attest:<name>`. User-manager units
  never receive `IPAddressDeny` or `IPAddressAllow`.
- The Landlock-only backend is `Backend::Landlock`, family `Confined`, with
  `HomeView::Denied` and `FsIsolation::AccessControlled`. It cannot provide
  private `/tmp` and never satisfies `sealed`.
- Landlock-only `network = "allowlist"` pins TCP connect to the lease port,
  requires ABI 4 or newer and explicit `accept_port_pin = true`, and reports
  `PortPinned`, never enforced. `sealed` refuses this mode regardless.
- The helper starts static `thegn-egress-bridge` after Landlock and before
  seccomp, using a double fork so the grandchild is reparented to pid 1 or the
  subreaper. It waits at most two seconds for readiness and refuses with
  `egress-bridge` if startup fails.

## Host policy and configuration

Host-executed `.rustup` is read-only. Extracted-source and executable stores
are read-only with private upper layers; content-addressed stores remain
shared read-write. A bwrap pane uses the existing systemd scope's `TasksMax=`
when available and otherwise reports the missing pids limit.

`[sandbox.linux].confine` is `auto | require | off`; stable channel forces
`off`. `[sandbox.linux].nested_sandbox` is `auto | deny | allow`. Repositories
may request only `deny`; repo `agent_nesting = "both"` takes effect only when
user configuration permits `nested_sandbox = "allow"`.

The sandbox child environment is built by one pure
`confine_plan::sandbox_child_env` function from curated host names, removing
`DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, `DOCKER_HOST`, `DOCKER_CONTEXT`,
`CONTAINER_HOST`, and `DBUS_SESSION_BUS_ADDRESS`, then adding configured
passthrough and spec environment. It does not use `--clearenv`, which would
place secret passthrough values in bwrap's argv.

## Reporting and capability catalog

Containment follows the executed argv. `thegn __sandbox-exec` (basename
`thegn`, followed by `__sandbox-exec`) identifies the Linux helper;
`/usr/bin/sandbox-exec` remains Seatbelt. Availability reports distinguish
binary presence from probe success and include observed `UsernsStatus`; an
unknown probe is unavailable. `sandbox.probe` is a read-scoped CLI capability
listed in `cli_control_caps()` only.
