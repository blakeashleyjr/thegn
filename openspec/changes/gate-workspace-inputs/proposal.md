# Reject merge gate workspace inputs

Linear: THE-397

## Why

A reused gate checkout can retain ignored or untracked files across candidates,
and setup or gate commands can leave new files that change what a later gate
reads. A green result must not rely on workspace state outside the candidate's
tracked tree.

## What Changes

- Clear ignored and untracked files when admitting a reused checkout.
- Require setup and gate commands to preserve tracked/index identity and leave
  no untracked or ignored paths in the source worktree.
- Keep build outputs and reusable caches outside the source worktree.

## Follow-up

This change does not yet bind verdict records to the folded tree, command and
environment policy, cache identity, or runner identity. It also has no
attested allowlist for generated paths. Those remain required follow-ups.
