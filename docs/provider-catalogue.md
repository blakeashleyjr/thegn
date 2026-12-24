# Remote provider catalogue

This catalogue records provider capabilities that may affect Thegn's remote
worktree and job choices. Documentation review is evidence of a published
contract, not proof of live account behavior. A provider is not eligible for a
Thegn integration based on this review alone.

## Boat

**Status:** Pursue a bounded live evaluation for interactive worktrees; defer
integration and supported-provider claims.

**Candidate use:** A persistent Ubuntu worktree accessed through the documented
SSH recipe. Vendor docs describe full Linux VMs, SSH/SCP, an HTTP API, and a
CLI, but live ownership, recovery, PTY resize, exit-status, and billing cleanup
checks remain open. The detailed dated evidence and qualification plan are in
the [provider evaluation record](audits/provider-catalogue.md#boat).

## DigitalOcean MicroVMs

**Status:** Defer Thegn integration; keep as a candidate for a short live
qualification.

**Candidate uses:** Interactive worktrees and jobs that need a Linux guest
kernel boundary, on-demand pause/resume, or a direct OCI workload rather than a
DigitalOcean Droplet. The documented entry points are `doctl` and the API.

**Evidence:** Baseline vendor documentation review recorded 2026-11-18.
Documentation rechecked 2026-12-12 for this review pass. MicroVMs run a
container image inside an isolated MicroVM kernel; they do not provide an
arbitrary guest OS image. DigitalOcean marked MicroVMs generally available in
MKC1 on 2026-11-17. [Product overview](https://docs.digitalocean.com/products/microvms/)
· [Quickstart](https://docs.digitalocean.com/products/microvms/getting-started/quickstart/)
· [Limits](https://docs.digitalocean.com/products/microvms/details/limits/)
· [Commands and console](https://docs.digitalocean.com/products/microvms/how-to/run-commands/)
· [MicroVM API](https://docs.digitalocean.com/reference/api/reference/microvms/)
· [Checkpoint workflow](https://docs.digitalocean.com/products/microvms/how-to/checkpoint/)
· [Lifecycle](https://docs.digitalocean.com/products/microvms/concepts/lifecycle/)

| Evaluation area     | Documentation evidence                                                                                                                                                                                                                                                                                                                                                | Qualification still needed                                                                                                                                                                                                                                     |
| ------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Create and image    | Create from an OCI `linux/amd64` container image. Docker-in-Docker images are unsupported. The service offers fixed MicroVM sizes and currently runs only in MKC1. A created MicroVM's image, size, disk, environment, ports, networking, region, auto-resume setting, and outbound rules cannot be changed.                                                          | Create a representative Thegn image and verify provisioning, failure cleanup, capacity, and team ownership behavior.                                                                                                                                           |
| Exec                | API and `doctl` accept an argv command. The API returns stdout, stderr, and exit code; command input is closed. A command has a 40-second limit and combined output is capped at 4 MiB. Exec and console require the team's `exec_pty` feature and a team API token with `microvm:update`; a MicroVM access token is insufficient.                                    | Verify the Thegn job protocol's timeout, output and cancellation handling against live responses.                                                                                                                                                              |
| Interactive console | A WebSocket console opens `/bin/sh`, which must exist in the image. The initial size uses `rows` and `cols`; a text resize message changes terminal dimensions. Consoles close after four hours or 30 minutes without client input, and only four may be open at once.                                                                                                | Verify PTY fidelity, resize, disconnect, and reconnect. Documentation does not promise reattachment to an existing shell after a client disconnect.                                                                                                            |
| File transfer       | API supports individual regular-file uploads and downloads up to 64 MiB. Uploads require `Content-Length` and an existing parent directory; directories and devices are unsupported.                                                                                                                                                                                  | Verify required file metadata and a bounded archive-transfer strategy for worktrees.                                                                                                                                                                           |
| Pause and resume    | Manual pause/resume and mandatory automatic idle pause are documented. Pausing preserves memory, files, and running processes; compute billing stops while paused, while storage remains billable. Background CPU activity alone does not count as activity, so an otherwise idle long-running job may be paused and stay frozen until a request resumes the MicroVM. | Verify a full Thegn lifecycle, including process and file state, state reconciliation after interruption, resume latency, and a CPU-only background job that pauses until a request resumes it.                                                                |
| Checkpoints         | A checkpoint captures memory and disk and can seed new MicroVMs. A clone inherits the checkpoint's region, size, environment variables, outbound rules, and credentials. Checkpoints continue accruing storage charges after the source MicroVM is destroyed until explicitly deleted; deletion can fail while capture is in progress.                                | Verify ownership-scoped listing, create/clone/delete sequencing, orphan detection, and retained-checkpoint cleanup.                                                                                                                                            |
| Ownership           | MicroVM and checkpoint lists are team-scoped. MicroVM listing supports a `tag_name` filter; checkpoint listing supports a source `microvm_id` filter. Command and console requests for a MicroVM owned by another team return 404, according to the exec/console documentation.                                                                                       | With unrelated resources visible to the same team token, verify list filters and that cleanup uses only the resource IDs recorded for this worktree. Check cross-team command/console 404s separately; those do not prove same-team list or cleanup isolation. |

**Published pricing:** The 1 vCPU / 2 GiB size is $0.039 per running hour and
the 2 vCPU / 4 GiB size is $0.078 per running hour. Compute accrues per second
while running. Disk and checkpoint storage cost $0.05/GiB-month, including
while paused; public-network outbound transfer costs $0.01/GiB. Recheck
account-specific size availability and current rates at evaluation time.
[MicroVM pricing](https://docs.digitalocean.com/products/microvms/details/pricing/)
· [DigitalOcean pricing](https://www.digitalocean.com/pricing)

**Comparison and decision:** For intermittent Thegn workloads, MicroVMs offer
direct OCI deployment and process-preserving idle pause with suspended
compute billing. A Droplet is a guest OS with its own kernel; Droplets support
custom boot images and guest kernel management. The tradeoff to evaluate is
direct OCI deployment and automatic pause/resume against the guest OS and
kernel control a Droplet offers. Thegn already has a DigitalOcean Droplet
provider. MicroVMs are not a stronger isolation tier than DigitalOcean Harness
Runtime, which also uses hardware-isolated MicroVMs and provides session
lifecycle controls. Harness Runtime supports team-owned OCI templates, but
requires a supported base template and supplies its own agent/runtime wiring.
The direct MicroVM API may be useful for general-purpose OCI work that does
not fit that managed harness model, but no such Thegn workload has yet been
shown. [Droplet kernel management](https://docs.digitalocean.com/products/droplets/how-to/kernel/)
· [Droplet custom images](https://docs.digitalocean.com/products/custom-images/details/features/)
· [MicroVM pricing](https://docs.digitalocean.com/products/microvms/details/pricing/)
[Harness Runtime custom templates](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/use-custom-template/)
· [Harness Runtime pricing](https://www.digitalocean.com/pricing/harness-runtime)

**Live qualification status (2026-12-12): blocked; no trial results.** This
worktree has no `doctl` executable or DigitalOcean API token, so no MicroVM
was created and no live behavior is claimed as passed. Keep THE-2312 open
until an account-backed trial records dated results for each check below.
Documentation review alone supports deferring integration, not closing the
evaluation or asserting that the lifecycle works for Thegn.

The trial should use a tagged, representative Thegn `linux/amd64` OCI image
with `/bin/sh`, record the team feature and token scopes, and cover:

1. Create and provisioning outcome; record the MicroVM ID and a unique
   worktree tag.
2. Exec a command that returns known stdout, stderr, and a non-zero exit
   status; record all three values.
3. Open a console, resize it, disconnect, reconnect, and record whether the
   original shell/process survives or a new shell starts.
4. Upload and download a known file; compare its bytes and metadata.
5. Start a named process and write a marker file, pause and resume, then
   verify the process and file state.
6. Run a long-lived CPU-only background job without MicroVM requests; verify
   that mandatory auto-pause freezes it and that a later request resumes it.
7. Verify same-team ownership filtering with unrelated MicroVMs and
   checkpoints visible to the team token. Confirm the MicroVM list's
   `tag_name` filter and checkpoint list's `microvm_id` filter; verify cleanup
   targets only the worktree's recorded resource IDs.
8. Create a checkpoint, wait until it is available, destroy its source
   MicroVM, find the retained checkpoint in the team-scoped list, delete it,
   and confirm it is gone. Record any billing/storage state relevant to the
   cleanup.

Then compare the same intermittent workload and full cost with Harness
Runtime and a Droplet. Pursue integration only if the trial demonstrates a
Thegn workload that benefits from direct OCI plus idle pause enough to justify
the image, shell, team-feature, auto-pause, and single-region constraints;
otherwise defer it.

## Budgets and vendor ceilings

The Sprites and Vercel job runners take their attempt budgets from `[jobs]`,
or from `[env.<name>.provider]` when the per-env key is nonzero.

| Key                                                                  | Default | Floor | Vendor ceiling                                                                                                                                                  |
| -------------------------------------------------------------------- | ------- | ----- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `[jobs] attempt_deadline_secs` (per env `job_attempt_deadline_secs`) | 1800 s  | 60 s  | Vercel: deadline + transfer budget + 300 s teardown must fit 18000 s (5 h, paid plans) and `max_lifetime_secs`. Sprites: no vendor session ceiling is enforced. |
| `[jobs] transfer_budget_secs` (per env `job_transfer_budget_secs`)   | 900 s   | 30 s  | The same sum.                                                                                                                                                   |

`thegn config validate` refuses a value below its floor. It refuses a Vercel env
over the ceiling when the env runs jobs: it is a `runner`, or it sets a
per-env job budget. Any other Vercel env selected with `--runner` is checked by
the runner before a sandbox is created. The Hobby plan caps a session at 45
minutes and thegn cannot see the plan, so on Hobby set
`max_lifetime_secs = 2700` and lower the budgets to fit.
