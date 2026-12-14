## ADDED Requirements

### Requirement: Stored ssh destinations never reach ssh as options

thegn MUST treat the ssh host stored in a worktree's location as untrusted. A
host that is empty, starts with `-`, or contains whitespace or control bytes
MUST be refused by checked resolvers. A stored SSH row with such a host MUST
remain classified as remote so host-side pruning cannot mistake it for a local
checkout. Every SSH invocation MUST end ssh's options with `--` before the
destination.

#### Scenario: An option-shaped host is stored

- **WHEN** a worktree's location names the ssh host `-oProxyCommand=…`
- **THEN** the row remains classified as remote, checked resolution refuses it,
  and no ssh command runs with it as an option

### Requirement: Remote gitdir access is bounded

thegn MUST bound every remote or provider read and write of a file in a
worktree's gitdir with a deadline. When the deadline expires, thegn MUST kill
and reap the transport process and report a timeout. The calling thread MUST
NOT wait indefinitely.

#### Scenario: A remote read never returns

- **WHEN** a provider gitdir read blocks, for example in a `cat` of a FIFO
- **THEN** the read fails with a timeout at its deadline and the process is reaped

#### Scenario: A writer never exits

- **WHEN** a remote gitdir writer neither exits nor drains its input
- **THEN** the write fails with a timeout at its deadline and the process is reaped

### Requirement: The ssh control socket path is the socket ssh binds

When ssh multiplexing is on, the ControlPath that thegn passes to ssh MUST be
the literal path `ssh-<effective-user>@<effective-host>:<effective-port>` under
thegn's run directory. The effective identity MUST be resolved with the same
SSH config and command-line options used for the connection. Any literal `%`
in the path, including the run-directory prefix, MUST be escaped for OpenSSH's
ControlPath expansion. It MUST NOT contain ssh-side `%r`, `%h` or `%p` tokens.
Doctor and master hygiene MUST use that same SSH configuration and socket path
for their `-O check` and `-O exit` operations, and MUST use the concrete path
for filesystem checks and unlinking.

#### Scenario: An aliased host sets its user and HostName in ssh_config

- **WHEN** two SSH configs map `Host box` to different host names or users
- **THEN** the targets use distinct sockets named from their resolved users,
  hosts and ports, and doctor and hygiene check the matching socket

### Requirement: Exclusive remote gitdir writes never leave a partial file

A remote or provider gitdir write MUST publish the replacement only after all
expected bytes have arrived. An incomplete overwrite or compare-and-swap write
MUST leave the existing file intact. An exclusive write MUST leave no file
under the final name and no temporary file when incomplete, and MUST report
`AlreadyExists` when any entry races into the target name.

#### Scenario: The transport drops mid-stream

- **WHEN** an exclusive gitdir write receives fewer bytes than it was sent
- **THEN** it fails, no file exists under the final name, and a retry succeeds
