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
  commands; `tesser exec` syncs first, streams command output and returns the
  remote exit code. A separate `tesser sync` uploads without running a
  command. To avoid the implicit upload in `exec`, Tesser documents
  `tesser ssh <box> -- <argv>` for a command in the existing box checkout
  without syncing first.
- **Result retrieval:** `tesser pull <box> <paths...>` copies selected paths
  from `~/workspace` back to the same paths in the local worktree. A locally
  newer file is kept and named; `--force` replaces it. Files outside the
  worktree can be copied with rsync over `tesser ssh`.
- **Box ownership and lifecycle:** each worktree has separate workbench and
  service boxes. A headless qualification should capture the explicit ID
  printed by `tesser make`, then cross-check that ID with `tesser status
  <box_id>` and `tesser ls --json`, including the listed worktree association.
  Carry that same ID through `sync`, `ssh`, artifact retrieval and `rm`.
  A bare `tesser status` describes the current worktree's box association;
  that association alone does not prove which job owns the box. Likewise,
  `ssh` with a service name can address the org's shared instance, so the
  qualification should use the captured ID. Cleanup must confirm that the
  second worktree's box remains present and unchanged. The documented timer
  removes a sleeping workbench after 16 hours asleep, so delayed retrieval can
  lose its disk without an explicit `rm`. Sleep is free, and usage is billed
  while awake.
- **Code path:** worktree files and Git history travel directly from laptop to
  box over SSH. The vendor also documents that the control plane receives
  committed service manifest text, values supplied with `tesser env set`, and
  limited dev-server output and status events. `tesser env push` is a separate
  route that sends ignored env files to a box over SSH. The control-plane data
  flow therefore includes service configuration and potentially secret values;
  it is broader than metadata-only. Gitignored paths are skipped by ordinary
  sync unless named through the manifest's environment file mechanisms.

### Local edit → remote edit → second sync → retrieval

The documented behavior supports separate upload, execution and retrieval
commands, but does not establish safe concurrent editing. In a disposable
worktree, make a local edit to one tracked file and upload it with `tesser sync
<box_id>`. Edit that file remotely through `tesser ssh <box_id>`, then run a
second `tesser sync <box_id>` while the local edit is still present. Tesser
says the next sync overwrites the box copy, so the second upload can destroy
the intervening remote edit. Retrieve with `tesser pull <box_id> <path>` and
record which version remains. These are documented outcomes; the live
qualification remains open.

For recovery, before uploading again, copy the remote version over SSH to a
separate local path, for example:

```sh
rsync -a -e 'tesser ssh' <box_id>:~/workspace/<path> <recovery-path>
```

Compare that copy with the local file, then reconcile both versions before the
next upload. An in-place `tesser pull` is not a safe substitute: it copies to
the same local path, keeps and names a file that is newer locally, and
`--force` replaces that newer local file with the box copy. Thus the remote
edit can be skipped when the local copy is newer, or the local edit can be
replaced when the remote copy is newer. The CLI also says pull deletes nothing
locally, so remote deletions do not propagate.

The qualification should use one tracked file and one generated artifact.
Record both copies after retrieval, the comparison and reconciliation, how
conflicts are reported, whether deleted paths are handled, and whether an
interrupted pull or sync leaves recoverable data. Until this is run, file
round-tripping remains **still unverified**. If it fails or cannot be made
deterministic, qualify Tesser only for headless builds/tests where Thegn
uploads the source and retrieves command results or explicit artifacts.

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
