# Server image

## ADDED Requirements

### Requirement: Versioned server image

The Nix flake SHALL expose a transferable Linux OCI archive as
`.#thegn-server-image` on x86_64 Linux and Apple silicon macOS. The macOS output
SHALL use a Linux builder and produce an archive that native Podman can load.
The image SHALL contain the Iroh-enabled glibc `thegn`, the static
`thegn-musl` worker discoverable as `/bin/thegn-musl`, git, gh, an SSH client,
CA certificates, tini, mosh-server, ncurses terminfo including `xterm-ghostty`,
procps, and the sqlite CLI. The image environment SHALL set `LANG=C.UTF-8`
backed by an installed UTF-8 locale archive and SHALL set `TERMINFO_DIRS`. The
image tag SHALL match the workspace version for the admitted release tag. The
server process SHALL run as uid 1000 and use `/data` as its XDG state home.

#### Scenario: Build the server image

- **WHEN** a Linux builder or the Mac-accessible Linux-builder output builds
  `.#thegn-server-image`
- **THEN** the result is a loadable OCI archive tagged with the workspace
  version and includes the server, discoverable bridge, and runtime tools

#### Scenario: Interactive terminal tooling

- **WHEN** a shell runs in the image as uid 1000
- **THEN** `mosh-server --version`, `infocmp xterm-ghostty`, and
  `thegn --version` succeed under `LANG=C.UTF-8`

### Requirement: Release-train image artifact

The release train SHALL build the OCI archive from the immutable commit
admitted for the release tag and retain it as an artifact. The artifact
metadata SHALL bind its release tag, image version, archive digest, and commit
to that admitted identity. The release train SHALL run the image smoke before
it retains the artifact and SHALL NOT retain an image whose smoke fails. The
host-parameterized publication path SHALL consume that artifact and SHALL refuse
a requested publication tag that does not match the artifact's admitted release
tag.

#### Scenario: Tagged release build

- **WHEN** the release workflow admits a version tag and builds its release
  artifacts
- **THEN** it also retains a versioned server image archive and metadata for
  that tag and admitted commit

#### Scenario: Image smoke fails

- **WHEN** the image smoke fails in the release workflow
- **THEN** the job stops before the upload and retains no server image artifact

#### Scenario: Host publication dry run

- **WHEN** a host recipe supplies a registry repository, admitted release tag,
  and downloaded image artifact with dry-run enabled
- **THEN** the publisher verifies and loads the archive and tags it for the
  host registry without pushing

### Requirement: Supervised server process

The image entrypoint SHALL use a fixed `/run/user/1000` `XDG_RUNTIME_DIR` with
mode 0700, owned by uid 1000, and remove leftover control sockets there before
starting the server. The image SHALL provide `/bin/thegn-admin`, which runs
`thegn`, and `/bin/thegn-admin-shell`, which runs `/bin/sh` with the caller's
arguments. Both SHALL run as uid 1000 with the server's `HOME`,
`XDG_STATE_HOME`, and `XDG_RUNTIME_DIR`, including when started by root. The
documented runbook SHALL use them for every command that writes under `/data`.
The entrypoint SHALL run the server as uid 1000 with `/data` as
`XDG_STATE_HOME`, and forward host-supplied serve options after
`--no-pair-url`. Startup SHALL print its endpoint without printing a pairing
credential. The entrypoint SHALL supervise the server, forward termination
signals, exit successfully after graceful termination, and return a non-zero
status when `thegn serve` exits unsuccessfully. Before it drops privileges, the
entrypoint SHALL give a `/data` directory whose uid is not 1000 ownership by
`1000:1000` and mode 0700, without changing anything inside it, and SHALL exit
non-zero with a diagnostic when it cannot.

#### Scenario: Fresh root-owned volume

- **WHEN** the container starts with a root-owned volume mounted at `/data`
- **THEN** `/data` becomes owned by uid 1000 with mode 0700 and the server
  starts and writes its state there

#### Scenario: Volume already owned by the service uid

- **WHEN** the container starts with `/data` owned by uid 1000 and a different
  gid, with a mode that permits the service uid to write
- **THEN** the entrypoint preserves `/data`'s gid and mode and the server
  starts and writes its state there

#### Scenario: Server exits

- **WHEN** the supervised `thegn serve` process exits unsuccessfully
- **THEN** the container exits unsuccessfully

#### Scenario: Graceful termination

- **WHEN** the container receives SIGTERM while the server is running
- **THEN** the entrypoint forwards the signal and the container exits
  successfully after the server shuts down

#### Scenario: Admin shell reaches the serve daemon

- **WHEN** an operator runs `thegn-admin session list` in a root shell
- **THEN** it reaches the running serve daemon and does not start another
- **AND** the image smoke confirms this by checking that the command succeeds
  and only one `thegn` serve or daemon process is running

#### Scenario: Runbook leaves no root-owned files

- **WHEN** an operator runs the first-boot runbook's config, clone, environment,
  and pairing commands from a root shell
- **THEN** every file under `/data` is owned by uid 1000
- **AND** the running server can create a worktree in the clone

### Requirement: Secrets stay out of process environments

While they run as root, the entrypoint and `/bin/thegn-admin` SHALL remove
credential-shaped variables from the environment before they start `thegn` and
SHALL pass them through an inherited pipe instead. `/bin/thegn-admin` started as
uid 1000 SHALL refuse to run when such a variable has a value. `thegn` SHALL
read the pipe once, before it starts any thread, close it, and resolve
`env:NAME` references to the passed values as if they had been in its
environment. `thegn` SHALL refuse to start when the pipe is named but unusable,
without printing any value.

`thegn` SHALL NOT place the passed values in its own environment, so a child does
not inherit them. It SHALL pass them to its own provider commands through a
private descriptor. It MAY set the GitHub token variables on a `gh` command, and
a variable that configuration passes through by name on a pane or sandbox. A
named profile SHALL drop passed credentials under the same rules as inherited
ones.

#### Scenario: Same-uid process scans the process table

- **WHEN** the container runs with a seal key and a provider token set as
  environment variables
- **AND** a uid-1000 process that was not itself given them reads every
  `/proc/<pid>/environ`
- **THEN** neither value appears in any of them

#### Scenario: Handed-off seal key

- **WHEN** `[secrets].key_source` is `env:THEGN_SEAL_KEY` and the key arrives
  through the pipe
- **THEN** managed secrets are sealed and unsealed with it

#### Scenario: Server child inherits no secret

- **WHEN** the server holds a passed seal key and provider token and runs Git
- **THEN** neither value is in the Git process's environment
- **AND** a provider request still authenticates with the passed token

#### Scenario: Admin command as the service uid

- **WHEN** `thegn-admin` starts as uid 1000 with a passed secret's variable set
- **THEN** it names the variable, exits non-zero, and does not start `thegn`

### Requirement: First-boot server configuration

When the host sets `THEGN_CONFIG_SEED` and `/data/.config/thegn/config.toml`
does not exist, the entrypoint SHALL write the seed text to that file as uid
1000 before it starts the server. The entrypoint SHALL NOT overwrite or modify
an existing config file. The Fly recipe SHALL supply a seed that sets
`[daemon] idle_exit_secs = 0`, `[serve] health_bind = "[::]:8080"`,
`[serve.iroh] listen = "relay"` with a relay policy, and
`[secrets] key_source = "env:THEGN_SEAL_KEY"`.

#### Scenario: Empty volume with the Fly seed

- **WHEN** the container starts with an empty `/data` volume and the Fly seed,
  and its relay is reachable
- **THEN** `/health` and `/ready` answer 200 on port 8080
- **AND** startup prints the Iroh control peer in relay mode

#### Scenario: Fly seed while the relay is unreachable

- **WHEN** the container starts with the Fly seed and no relay is reachable
- **THEN** the server stays up, `/health` answers 200 and `/ready` answers 503
- **AND** it prints the invitation command once a relay connects

#### Scenario: Restart over an edited config

- **WHEN** an operator edits the seeded config and the container starts again
- **THEN** the file is unchanged

### Requirement: Control-plane-only agent policy

The image SHALL NOT run a local agent, shell or terminal tab on the host because
a sandbox backend is missing. It SHALL default `[sandbox] on_missing` to `fail`
through its environment, for the server and for both admin wrappers, including
over a volume whose config file already exists. Provider environments SHALL NOT
be affected. `thegn-admin doctor` SHALL say whether agents can run on the server
and why, and a refused launch SHALL tell the control client that no sandbox
backend is usable.

#### Scenario: Doctor in a fresh container

- **WHEN** an operator runs `thegn-admin doctor` in a fresh container
- **THEN** the `local agents` row says `no` and names `on_missing = "fail"` and
  the missing sandbox backend

#### Scenario: Local agent launch without a backend

- **WHEN** a client launches an agent in a local worktree, with `backend_chain`
  naming `host` and `isolation_floor = "off"`
- **THEN** the launch is refused with that reason and the agent command does not
  run

### Requirement: Host-selected publication target

The image publication recipe SHALL accept a complete registry image reference
from the caller and push the release-tagged image to that reference.

#### Scenario: Host recipe selects registry

- **WHEN** a host recipe supplies its versioned registry reference
- **THEN** the publication recipe tags and pushes the built server image there
