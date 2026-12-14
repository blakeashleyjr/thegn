# Harden the remote control plane's ssh and gitdir access

Follow-ups from the HUNT-core-84 bug hunt (THE-3530) in
`crates/thegn-core/src/remote.rs`:

- A `worktrees.location` row is untrusted input. Its ssh host reached ssh
  without validation. An option-shaped host is refused by checked resolution,
  while its DB row remains classified as remote so pruning cannot mistake it
  for a local checkout. SSH destinations follow `--` wherever they are passed.
- Remote and provider gitdir reads and writes ran with no deadline. They now run
  under process supervision with a deadline, and the process group is killed
  and reaped when it expires.
- Doctor and master hygiene could derive a different ControlPath from SSH.
  Socket identities now use `ssh -G` with the placement's config and options,
  and the same ready path is used for SSH control operations and filesystem
  checks.
- Remote gitdir writes could publish incomplete payloads, or publish an
  exclusive link inside a directory that raced into the target name. Writes
  validate the received byte counts; exclusive publication uses the exact-name
  `link` primitive.
