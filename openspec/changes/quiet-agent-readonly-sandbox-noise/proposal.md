# Quiet optional writes in managed agent environments

Managed agents can commit through writable lane refs while the shared Git
metadata, including `packed-refs`, remains read-only. Disable Git's optional
automatic maintenance for managed agent processes so a successful commit does
not start background maintenance that attempts to rewrite protected metadata.

The development shell's Docker compatibility link is also optional because
`DOCKER_HOST` already points to the Podman socket. Treat failed link or parent
directory creation as a quiet no-op, including on read-only home mounts where
permission checks can be misleading.

This preserves the configured sandbox profile, credential and environment
passthrough, network policy, and Git mount policy.
