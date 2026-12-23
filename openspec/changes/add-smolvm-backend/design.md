# Design

## Evidence boundary

The spike script is `scripts/spikes/ws07-p2-01.sh`. It uses an empty scratch
directory, throwaway `tgspike-*` machine names, and only the scratch directory
as a guest mount. It does not start `smolvm serve`. Its cleanup trap is not
proof of cleanup: the probe suppresses delete errors and clears its machine
list afterward. After the probe, explicitly confirm every named machine is
deleted and no VMM or helper process remains; record the commands, outputs, and
exit statuses. For check 16, measure one idle machine only, record the process
count and RSS after 60 seconds, then record the count after stop and delete.
The script's four-machine snapshot is not per-machine evidence. The script must
only be run on a host with a working smolvm binary and the required hypervisor.

The probe's automatic output also leaves required observations to the operator.
For check 7, perform and record the DNS lookup as well as the public TCP test.
For check 9, record whether hostname re-resolution follows an IP change, not
only whether the initial hostname is reachable. For check 10, inspect and
record the process argv while the secret-bearing exec is active; a post-exit
`ps` search is insufficient.

The worktree environment observed for this record is NixOS 27.05, kernel
`7.3.8 #1-NixOS x86_64`, CPU AMD Ryzen AI 9 HX 370 w/ Radeon 890M. It is not
the named Linux KVM dev box from the issue. Its existing launcher resolves to
`$HOME/.smolvm/smolvm` and fails with `bad interpreter: No such file or
directory` for `/bin/bash`; `/dev/kvm` does not exist. No fresh install was
attempted. This local preflight does not answer the intended host's
installability fallback; see `verification.md` for exact commands and outputs.

The owner's Mac was not available to this session. Linux results must not stand
in for macOS results. The complete row-by-row record is in `verification.md`.

## Manifest evidence needed

Before a shipped definition can be written, a live run must establish:

- Exact verbs, flags, exit statuses, stderr, default image, and supported
  `--name` environment behavior.
- Path-preserving directory mounts, workdir behavior, and host ownership of
  guest writes.
- Network-off and egress filtering behavior, including private, loopback,
  gateway, and hostname pinning checks.
- Secret visibility and persistence, fork identity, mount operations, pause and
  resume, exec-session close behavior, rootfs mutability, and resident process
  count/RSS.

Every check row must name the smolvm version and host. Unrun rows must state why.
If the Linux host cannot install or run smolvm, keep the result explicitly
unverified and leave WS07-P2-03 blocked. If the path-preserving mount check
fails, smolvm is not shipped. Other results drive the decision rules in the
issue and must be reflected in the manifest plan before implementation.

## Requirement ownership

This change only adds the three requirements (the third records O23) in `specs/sandbox/spec.md`. It does
not modify the existing profile-table requirement. Runtime implementation,
profile-table changes, and platform verification remain owned by their
downstream work items.

No render path, event-loop wake path, substrate dependency, or SQLite schema is
changed.
