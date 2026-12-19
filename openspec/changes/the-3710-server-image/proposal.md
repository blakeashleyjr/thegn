# Package a host-neutral `thegn serve` OCI image

The release needs a reproducible Linux image containing the glibc Iroh-enabled
host binary, the static musl worker, and the runtime tools used by server-side
work. The image runs as uid 1000, stores persistent state under `/data`, and
uses a private mode-0700 runtime directory. A minimal init forwards termination
signals and preserves the server process exit status.

The image tag follows the workspace release version. A generic publish recipe
accepts the registry reference so each host recipe can choose its own target.

## Scope

- Add the x86_64 Linux OCI derivation and document its flake output.
- Add a podman smoke script for startup, endpoint output, state ownership, and
  runtime directory permissions.
- Add a registry-parameterized publish recipe.

## Out of scope

- Host deployment configuration, health checks, networking, and secrets.
- Selecting a registry or pushing from the host-neutral release workflow.
- Enabling a new `thegn serve` transport or changing channel policy.
