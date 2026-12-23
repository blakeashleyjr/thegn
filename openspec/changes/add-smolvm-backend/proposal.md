# Verify and describe the smolvm backend contract

Linear: THE-2090

## Why

The sandbox programme reserves smolvm as a possible microVM backend, but its
manifest depends on runtime behavior that has not been established on a live
install. Source inspection is not enough to prove path-preserving directory
mounts, ownership, network enforcement, secret handling, fork behavior, rootfs
mutability, or the host process footprint. The 2026-10-20 owner decision on
THE-141 asks for a Linux dev-box verification when it is installable, otherwise
an explicit unverified record.

This change records the spike procedure and host availability evidence. The
current Linux worktree host cannot run the probe: `/dev/kvm` is absent and the
existing `~/.local/bin/smolvm` launcher refers to a missing `/bin/bash`. No
runtime behavior is inferred from that failure. The downstream shipped
definition remains blocked until live evidence is recorded.

## What Changes

- Add requirements for shipped microVM manifest evidence and honest reporting
  of unpinnable git metadata when a backend cannot mount individual files.
- Record one result row for each Linux and macOS check, including the runtime
  version and host or the reason it could not be run.
- Replace the old task-5 gate with a pointer to this verification record.

## Impact

- **WS07-P2-01 / THE-2090** records the live-host spike and its current
  unverified result.
- **WS07-P2-03 and later** remain gated; no shipped definition or implementation
  is authorized by an unrun probe.
- **Affected spec:** `sandbox` receives three ADDED requirements, the third (sealed refuses
  guest-kernel backends without a read-only root) recording owner decision
  O23. This change does
  not modify “Backends are described by one profile table,” which WS02 owns.
- **No code, config, help page, or database change.**

## Non-goals

- Writing `smolvm.toml`, an instance driver, probes, or removing `Backend::Smol`.
- Verifying macOS HVF/entitlements, Windows WHP, msb, or BoxLite.
- Treating vendor source inspection as live-host evidence.
