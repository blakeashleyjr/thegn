# Sandboxed merge gate

## Why

The merge queue's `gate_command` runs the lane's own code (justfile, build
scripts, tests) on the host, so a `merge` autonomy land has always stopped for
owner approval. THE-2200 implements running the gate in a sealed sandbox.
Unattended `merge` autonomy is **not yet enabled in this release** pending
security review and live unattended-land proof; keep lands behind owner
approval.

## What Changes

- New `[merge_queue] gate_sandbox = "off" | "sealed"` (default `off`, the host
  gate). The current implementation defaults to `sealed`; this proposal
  records the original THE-2200 default. The setting comes from global,
  trusted-profile or trusted workspace configuration; a trusted workspace
  overlay may raise `off` to `sealed`, but repo-authored overlays cannot set it.
- With `sealed`, `gate_setup_command`, `gate_command` and `regenerate_command`
  run through the repo's sealed sandbox: local bwrap only (OCI backends are
  refused before provisioning), network none, an allowlisted environment,
  writable only the private gate checkout and its target dir, the git common
  dir read-only.
- A sandbox that is refused, or fails to start, is an infrastructure hold
  (`GateVerdict::Error`), never branch blame and never a host run.
- A sealed gate that needs the network or the Nix daemon goes red with a log
  headed "sandboxed gate (network: none)" and the land asks for approval.
- The fold (merge-tree, commit-tree, CAS advance) stays thegn's own git on the host.
- An unattended drain never hands a red gate or conflict to the fixer agent.

## Impact

- **Roadmap**: item 768 (overlaps 763 sandbox programme, WS02-P5-08, and THE-2200).
- Affected specs: `merge-queue`, `agent-orchestration`.
- The W2 freeze on `sandbox*.rs` is respected: the gate builds its spec from host code.

## Unverified

Nothing here has run live. See the unticked task in `tasks.md`.
