# Package a host-neutral `thegn serve` OCI image

The release needs a reproducible Linux image containing the glibc Iroh-enabled
host binary, the static musl worker, and the runtime tools used by server-side
work. The image runs as uid 1000, stores persistent state under `/data`, and
uses a private mode-0700 runtime directory. A minimal init forwards termination
signals and preserves the server process exit status.

The release train builds the image archive from the admitted tag's immutable
commit and retains the archive with metadata binding its digest and image
version to that release identity. A generic publisher consumes the artifact,
checks the admitted release tag, and accepts a host-selected registry
repository. It supports a dry run that loads and tags without pushing. The
Darwin flake output uses the Linux derivation to provide a transferable archive
that native Podman can load.

## Scope

- Add the x86_64 Linux OCI archive derivation and a Mac-accessible flake output.
- Add a podman smoke script for startup, endpoint output, state ownership, and
  runtime directory permissions, bridge availability, and supervision.
- Build an admitted-release image artifact and add a registry-parameterized
  artifact publication recipe with a dry-run option.

## Out of scope

- Host deployment configuration, health checks, networking, and secrets.
- Selecting a registry or publishing from the host-neutral release workflow.
- Enabling a new `thegn serve` transport or changing channel policy.
