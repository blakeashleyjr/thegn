## Why

Linux confinement needs one behavioural contract before its helper, backends,
and probes are implemented. This change records the enforceable boundary and
fail-closed rules for bwrap, systemd, and Landlock-only launches.

## What Changes

- Specify the self-exec helper, seccomp terminal protections, Landlock policy,
  bwrap and systemd setup, user-namespace probe, and Landlock-only backend.
- Specify capability reporting, environment filtering, egress bridge ownership,
  cache write boundaries, pids limits, and nested-sandbox policy.
- Add the read-scoped `sandbox.probe` CLI capability.
- Modify the existing containment-derivation and backend-diagnostics
  requirements to recognise the helper and report observed user-namespace
  evidence.
- Preserve the posture that `standard` is an accident guard, while only
  `sealed` with `workspace.mode = "private-copy"` is the boundary tier.
- No `release-channels` delta; `Feature::LinuxConfine` is owned by WS00-P1-01.

## Impact

The sandbox task group in `tasks.md` is the implementation queue for the W0 to
W3 contract. It is reconciled with the WS03-P0-01 and P0-02 spike records and
gates implementation on their final results and the P0-03 matrix (B8),
keeps `standard` an accident guard and `sealed` with a private copy the
boundary tier (B1), and
preserves feature ownership and wave-level sync/archive timing (B3, B6). The
requirements also apply B9, B10, B12, B18, B19, B23, B26, and B32: observed
capability evidence, CLI catalog coverage, fail-closed helper behavior,
materialised self-exec, environment safety, and truthful containment. The
two modified sandbox requirements may conflict with WS07 at archive time and
must be rebased according to B6.

## Out of Scope

Implementation, the `release-channels` delta, archiving, and W4 to W6 additions
belong to their separately tracked work items.
