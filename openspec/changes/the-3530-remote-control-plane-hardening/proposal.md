# Harden the remote control plane's ssh and gitdir access

Four follow-ups from the HUNT-core-84 bug hunt (THE-3530) in
`crates/thegn-core/src/remote.rs`:

- A `worktrees.location` row is untrusted input. Its ssh host reached ssh
  straight after the options, so a host such as `-oProxyCommand=…` ran a local
  command on every panel git poll. An option-shaped host is now unrecognised and
  never resolves remote, and the control-plane ssh argv ends options with `--`
  before the destination.
- Remote and provider gitdir reads and writes ran with no deadline. They now run
  under process supervision with a deadline, and the process group is killed
  and reaped when it expires.
- The ControlPath used ssh's `%r@%h:%p`, which expands to the ssh_config `User`
  and resolved `HostName`. For an aliased host, that socket was not the one
  doctor and master hygiene checked. The ControlPath is now the literal
  destination and port thegn passes to ssh.
- The remote exclusive gitdir write streamed into the final name. A dropped
  transport left a truncated file, and every later exclusive write failed. The
  write now goes to a temporary file, is checked for length, and is published
  with a hard link.
