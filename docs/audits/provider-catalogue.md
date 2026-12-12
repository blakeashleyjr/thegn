# Remote provider candidate catalogue

This catalogue records adoption decisions for remote compute candidates that
do not yet have a Thegn provider integration. Vendor statements are marked as
documentation evidence; no live account or service behavior is implied unless
the entry says it was exercised.

| Candidate | Candidate use | Decision | Evidence |
| --- | --- | --- | --- |
| [Tesser](#tesser) | Worktree build/test jobs; CLI and sync | Pursue headless build/test qualification; defer remote agent editing until safe round-trip behavior is demonstrated | Vendor docs reviewed 2026-11-18 per THE-2308 brief; current docs rechecked 2026-12-12; Thegn source reviewed |

## Tesser

### Candidate and decision

Tesser provides a Linux box per worktree, command execution, SSH, file sync,
box inventory and removal. Pursue a controlled qualification for headless
build/test jobs. Defer using it as a remote agent authoring environment until a
round-trip test proves that remote edits can be recovered without losing
concurrent local edits. Reopen the editing decision after the conflict case
below passes. This catalogue entry does not add a runtime provider.

### Supported use cases from vendor documentation

- **Headless worktree jobs:** a workbench runs tests, builds and one-off
  commands; `tesser exec` syncs first and streams the remote exit code. A
  separate `tesser sync` uploads without running a command. To avoid the
  implicit upload in `exec`, Tesser documents `tesser ssh <box> -- <argv>` for
  a command in the existing box checkout without syncing first.
- **Result retrieval:** `tesser pull <box> <paths...>` copies selected paths
  from `~/workspace` back to the same paths in the local worktree. A locally
  newer file is kept and named; `--force` replaces it. Files outside the
  worktree can be copied with rsync over `tesser ssh`.
- **Box ownership and lifecycle:** each worktree has separate workbench and
  service boxes. `tesser status` without an ID reports the current worktree's
  box; `tesser ls` inventories boxes with worktree and ID; `tesser rm` removes
  a box and its disk. Sleep is free, and usage is billed while awake.
- **Code path:** worktree content and Git history travel directly from laptop
  to box over SSH. The control plane receives box metadata and status, not
  file contents or diffs. Gitignored paths are skipped unless named through
  the manifest's environment file mechanisms.

### Local edit → remote edit → second sync → retrieval

The documented behavior supports separate upload, execution and retrieval
commands, but does not establish safe concurrent editing. `exec` and `dev`
upload before running; Tesser says the next sync overwrites the box copy.
`pull` is selective and timestamp-based: it keeps a file that is newer on the
laptop, but it does not describe a three-way merge, conflict marker, or remote
deletion propagation. Therefore an unpulled remote edit can be overwritten by
a later sync. A safe manual sequence is to pull the changed path before
syncing again and resolve any local/remote conflict on the laptop. The docs do
not prove this sequence preserves both sides under racing edits.

The required qualification should use one tracked file and one generated
artifact: make a local edit, sync, make a remote edit, make a second local edit,
pull the tracked path and artifact, then sync again. Record which versions
survive, how conflicts are reported, whether deleted paths are handled, and
whether an interrupted pull or sync leaves recoverable data. Until this is
run, file round-tripping remains **still unverified**. If it fails or cannot
be made deterministic, qualify Tesser only for headless builds/tests where
Thegn uploads the source and retrieves command results or explicit artifacts.

### Thegn fit and remaining limits

- Thegn's current `thegn env pull` retrieves commits from supported provider
  sandboxes; it is not a Tesser adapter and does not pull arbitrary changed
  paths. See `crates/thegn-host/src/cmd/env.rs` and
  `crates/thegn-host/src/provider_git.rs`.
- Thegn's remote OCI worktree sync is a different path. Its refresh records
  the prior remote tree and refuses to refresh when remote tracked or
  untracked changes differ, retaining the checkout for reconciliation. The
  regression case is `refresh_refuses_new_remote_edit_and_untracked_file_since_last_sync`
  in `crates/thegn-host/src/remote_sync.rs`. This protection is not evidence
  that Tesser's sync has the same guard.
- Tesser CLI features make upload separable from a later remote command
  (`sync`, then SSH command), and provide a path pull. Thegn has no Tesser
  provider kind or Tesser-specific worktree-to-box identity/ownership mapping
  in the current source. A provider would need to bind only boxes it created,
  resolve the matching worktree box reliably, and refuse destructive cleanup
  when ownership is uncertain.
- `tesser rm` deletes the box disk. Cleanup must follow successful result
  retrieval and apply only to a box Thegn can prove it owns. No cost cap or
  idle billing measurement was verified live.

### Commercial terms and evidence

The issue brief supplied a 2026-11-18 documentation review and quoted Hobby at
$0/month with $5 initial credit, managed small at $0.045/hour (1 vCPU, 4 GB),
and standard at $0.08/hour (2 vCPU, 8 GB), billed per second while awake.
On 2026-12-12 the public pricing page still listed $5 free credit and those
managed small and standard rates, with usage billed per second while awake and
free while asleep. The page now calls the $0/month tier **Free** and lists a
separate BYO compute rate of $0.01/vCPU/hour; confirm current plan names and
account-specific terms before any purchase decision.

Evidence reviewed:

- Vendor [Boxes](https://tesser.sh/docs/boxes) and
  [CLI reference](https://tesser.sh/docs/cli-reference), including `sync`,
  `pull`, `exec`, `ssh`, `status`, `ls` and `rm` behavior, checked 2026-12-12.
- Vendor [Security and data flow](https://tesser.sh/docs/where-your-code-goes),
  checked 2026-12-12.
- Vendor [Pricing](https://tesser.sh/pricing), checked 2026-12-12.
- Thegn source paths listed above and user-facing lifecycle notes in
  `docs/help/remote-offload.md`, reviewed 2026-12-12.
- No live Tesser account, box, transfer, build, remote edit, pull, inventory
  lookup or deletion was exercised for this decision.
