# Design

## Evidence boundary

The spike script is `scripts/spikes/ws07-p2-01.sh`. It uses an empty scratch
directory, throwaway `tgspike-*` machine names, and only the scratch directory
as a guest mount. It does not start `smolvm serve` and its cleanup trap deletes
machines. The script must only be run on a host with a working smolvm binary and
the required hypervisor; this worktree host has neither a usable launcher nor
`/dev/kvm`.

The Linux host observed for this record is NixOS 27.05, kernel
`7.3.8 #1-NixOS x86_64`, CPU AMD Ryzen AI 9 HX 370 w/ Radeon 890M. The
`~/.local/bin/smolvm` symlink resolves to `~/.smolvm/smolvm`, whose launcher
fails with `bad interpreter: No such file or directory` for `/bin/bash`.
`/dev/kvm` does not exist. Therefore no smolvm version or checksum can be
reported, and no CLI or runtime claim has been tested.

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

This change only adds the two requirements in `specs/sandbox/spec.md`. It does
not modify the existing profile-table requirement. Runtime implementation,
profile-table changes, and platform verification remain owned by their
downstream work items.

No render path, event-loop wake path, substrate dependency, or SQLite schema is
changed.
