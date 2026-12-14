## ADDED Requirements

### Requirement: Stored ssh destinations never reach ssh as options

thegn MUST treat the ssh host stored in a worktree's location as untrusted. A
host that is empty, starts with `-`, or contains whitespace or control bytes
MUST NOT resolve to a remote location, and resolvers that refuse unrecognised
locations MUST refuse it. Every control-plane ssh invocation MUST end ssh's
options with `--` before the destination.

#### Scenario: An option-shaped host is stored

- **WHEN** a worktree's location names the ssh host `-oProxyCommand=…`
- **THEN** the location does not resolve remote, checked resolution refuses it,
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
the literal path `ssh-<destination>:<port>` under thegn's run directory, with
any literal `%` escaped. It MUST NOT contain ssh-side `%r`, `%h` or `%p`
tokens. Doctor and master hygiene MUST check that same path.

#### Scenario: An aliased host sets its user and HostName in ssh_config

- **WHEN** `Host box` has `HostName 10.0.0.5` and `User dev` in ssh_config, and
  thegn connects to `box`
- **THEN** the master socket is `ssh-box:22`, and doctor and hygiene check that
  same path

### Requirement: Exclusive remote gitdir writes never leave a partial file

A remote or provider exclusive gitdir write MUST publish the file under its
final name only after all expected bytes have arrived. If the payload is
incomplete, the write MUST fail and leave no file under the final name and no
temporary file. If the name already exists, the write MUST report that.

#### Scenario: The transport drops mid-stream

- **WHEN** an exclusive gitdir write receives fewer bytes than it was sent
- **THEN** it fails, no file exists under the final name, and a retry succeeds
