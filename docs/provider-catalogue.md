# Remote provider catalogue

This catalogue records provider capabilities that may affect Thegn's remote
worktree and job choices. Documentation review is evidence of a published
contract, not proof of live account behavior. A provider is not eligible for a
Thegn integration based on this review alone.

## DigitalOcean MicroVMs

**Status:** Defer Thegn integration; keep as a candidate for a short live
qualification.

**Candidate uses:** Interactive worktrees and jobs that need a Linux guest
kernel boundary, on-demand pause/resume, or a direct OCI workload rather than a
DigitalOcean Droplet. The documented entry points are `doctl` and the API.

**Evidence:** Vendor documentation review recorded 2026-11-18. The current
review describes a container image running inside an isolated MicroVM kernel;
it does not establish that an arbitrary guest OS or custom guest kernel can be
supplied. DigitalOcean marked MicroVMs generally available in MKC1 on
2026-11-17. [Product overview](https://docs.digitalocean.com/products/microvms/)
· [Quickstart](https://docs.digitalocean.com/products/microvms/getting-started/quickstart/)
· [Limits](https://docs.digitalocean.com/products/microvms/details/limits/)

| Evaluation area | Documentation evidence | Qualification still needed |
| --- | --- | --- |
| Create and image | Create from an OCI `linux/amd64` container image. The service offers fixed MicroVM sizes and currently runs only in MKC1. A created MicroVM's image, size, disk, environment, ports, networking, region, auto-resume setting, and outbound rules cannot be changed. | Create with the intended Thegn image and verify provisioning, failure cleanup, capacity, and team ownership behavior. |
| Exec | API and `doctl` accept an argv command. The API returns stdout, stderr, and exit code; command input is closed. A command has a 40-second limit and combined output is capped at 4 MiB. | Verify the Thegn job protocol's timeout, output and cancellation handling against live responses. |
| Interactive console | A WebSocket console opens `/bin/sh`. The initial size uses `rows` and `cols`; a text resize message changes terminal dimensions. Consoles close after four hours or 30 minutes without client input, and only four may be open at once. | Verify PTY fidelity, resize, disconnect, and reconnect. Documentation does not promise reattachment to an existing shell after a client disconnect. |
| File transfer | API supports individual regular-file uploads and downloads up to 64 MiB. Uploads require `Content-Length` and an existing parent directory; directories and devices are unsupported. | Verify required file metadata and a bounded archive-transfer strategy for worktrees. |
| Pause and resume | Manual pause/resume and automatic idle pause are documented. Pausing preserves memory, files, and running processes; compute billing stops while paused, while storage remains billable. | Verify a full Thegn lifecycle, including state reconciliation after interruption and resume latency. |
| Checkpoints | A checkpoint captures memory and disk and can seed new MicroVMs. A clone inherits the checkpoint's region, size, environment variables, outbound rules, and credentials. Checkpoints continue accruing storage charges after the source MicroVM is destroyed until explicitly deleted; deletion can fail while capture is in progress. | Verify ownership-scoped listing, create/clone/delete sequencing, orphan detection, and retained-checkpoint cleanup. |
| Ownership | Command and console requests for a MicroVM owned by another team return 404, according to the exec/console documentation. | Verify list filtering and that every Thegn cleanup operation is limited to resources created for its owning account/worktree. |

**Published pricing:** The 1 vCPU / 2 GiB size is $0.039 per running hour and
the 2 vCPU / 4 GiB size is $0.078 per running hour. Compute accrues per second
while running. Disk and checkpoint storage cost $0.05/GiB-month, including
while paused; public-network outbound transfer costs $0.01/GiB. Recheck
account-specific size availability and current rates at evaluation time.
[MicroVM pricing](https://docs.digitalocean.com/products/microvms/details/pricing/)
· [DigitalOcean pricing](https://www.digitalocean.com/pricing)

**Comparison and decision:** MicroVMs add an isolated guest kernel and pause
with process state preserved, capabilities a commodity Droplet does not
provide. This is not a stronger isolation tier than DigitalOcean Harness
Runtime, which also uses hardware-isolated MicroVMs and provides session
lifecycle controls. Harness Runtime supports team-owned OCI templates, but
requires a supported base template and supplies its own agent/runtime wiring.
The direct MicroVM API may be useful for general-purpose OCI work that does
not fit that managed harness model, but no such Thegn workload has yet been
shown. Droplets remain the flexible SSH/VPS option; Thegn already has a
DigitalOcean Droplet provider.
[Harness Runtime custom templates](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/use-custom-template/)
· [Harness Runtime pricing](https://www.digitalocean.com/pricing/harness-runtime)

Defer implementation until a live qualification demonstrates an unmet use
case. The next evaluation should capture create, exec, console resize and
reconnect, file transfer, pause/resume, and checkpoint lifecycle; it must
also verify ownership filtering and remove retained checkpoints. Compare a
matched workload and full cost with Harness Runtime and a Droplet. The current
record is documentation-only; none of those lifecycle checks are claimed as
passed.
