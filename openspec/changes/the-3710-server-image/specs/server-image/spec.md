# Server image

## Requirements

### Requirement: Versioned server image

The Nix flake SHALL expose a Linux OCI server image tagged with the workspace
release version. The image SHALL contain the Iroh-enabled glibc `thegn`, the
static `thegn-musl` worker, git, gh, an SSH client, and CA certificates. The
server process SHALL run as uid 1000 and use `/data` as its XDG state home.

#### Scenario: Build the server image

- **WHEN** a Linux builder builds `.#thegn-server-image`
- **THEN** the resulting OCI image has the workspace version tag and includes
  the server runtime binaries and tools

### Requirement: Supervised server process

The image entrypoint SHALL create `XDG_RUNTIME_DIR` with mode 0700, run the
server as uid 1000, forward termination signals, and return a non-zero status
when `thegn serve` exits unsuccessfully.

#### Scenario: Server exits

- **WHEN** the supervised `thegn serve` process exits unsuccessfully
- **THEN** the container exits unsuccessfully

### Requirement: Host-selected publication target

The image publication recipe SHALL accept a complete registry image reference
from the caller and push the release-tagged image to that reference.

#### Scenario: Host recipe selects registry

- **WHEN** a host recipe supplies its versioned registry reference
- **THEN** the publication recipe tags and pushes the built server image there
