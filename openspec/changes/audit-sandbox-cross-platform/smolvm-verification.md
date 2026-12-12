# smolvm verification record (task 5 moved)

## Status: verification tracked by THE-2090

The verification gate and host evidence now live in
[`../add-smolvm-backend/verification.md`](../add-smolvm-backend/verification.md),
with task policy in [`../add-smolvm-backend/tasks.md`](../add-smolvm-backend/tasks.md).
The recorded launcher and missing-KVM preflight was in the worktree environment,
not the named Linux dev box, so it does not answer THE-141's installability
fallback. No live behavior was inferred. All required live results from the
named Linux host gate starting WS07-P2-03. A failed installability attempt
answers THE-141's fallback but leaves WS07-P2-03 blocked until a later Linux
session supplies the results. Mac rows may be marked not run when unavailable
and do not block writing the definition; macOS must remain out of
`live_tested_on` and unsupported until those rows pass. Keep
`Backend::Smol` reserved: no liveness, enter, or teardown code and no matrix
class flip before the CLI surface is verified against a real live smolvm
install.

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
