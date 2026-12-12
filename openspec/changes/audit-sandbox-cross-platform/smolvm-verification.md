# smolvm verification record (task 5 moved)

## Status: verification tracked by THE-2090

The verification gate and its current host evidence now live in
[`../add-smolvm-backend/verification.md`](../add-smolvm-backend/verification.md).
That record is unverified: this Linux host lacks `/dev/kvm` and its existing
smolvm launcher cannot execute; the owner's Mac was not available in this
session. No live behavior was inferred. Keep `Backend::Smol` reserved and do not
add activation code or change its matrix class until the new record contains
the required live evidence and applies the decision rules.

Task tracking is in `openspec/changes/add-smolvm-backend/tasks.md`. The
candidate-runtime evaluation below remains here for WS07-P3-03 to update.

## Candidate-runtime evaluation (design §5) — no other backend to add

- **youki** — same `shared-kernel` class as runc; already reachable via
  `[sandbox] oci_runtime = "youki"` and correctly classified by the fall-through.
  No tier, nothing to build.
- **kata-containers** — containerd-shim-v2 shaped; not reachable from thegn's
  podman/docker `--runtime <binary>` seam. Same `guest-kernel` class is already
  reachable via `krun` on Linux. Left unlisted until an engine seam exists.
- **microsandbox** — a server+SDK over the same libkrun the `krun` runtime tier
  already reaches directly. Ruled out as a backend.
- **agentbox** — an orchestrator product, not a runtime. Nothing to adopt.
- **smolvm** — the one genuine gap-filler (a microVM tier for macOS/Windows where
  `krun`'s KVM-only path cannot go). Phased, verify-then-activate, as above.
