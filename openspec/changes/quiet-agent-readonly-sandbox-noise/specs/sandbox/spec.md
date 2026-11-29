## ADDED Requirements

### Requirement: Managed agents do not run optional Git auto maintenance

Managed agent processes SHALL disable Git's optional automatic garbage
collection and maintenance. Explicit Git maintenance commands remain available.

#### Scenario: A managed agent commits with shared refs read-only

- **WHEN** a managed agent commits to a writable lane ref while shared Git
  metadata such as `packed-refs` is read-only
- **THEN** Git's automatic maintenance does not try to rewrite that shared
  metadata

### Requirement: Optional Docker compatibility links tolerate read-only home mounts

The development shell SHALL keep `DOCKER_HOST` usable when it cannot create
the optional `~/.docker/docker.sock` compatibility link. Failed link or parent
directory creation SHALL remain quiet and SHALL NOT alter existing Docker
entries.

#### Scenario: Development shell starts with a read-only home mount

- **WHEN** the Podman socket is available and the development shell cannot
  create `~/.docker` or `~/.docker/docker.sock`
- **THEN** `DOCKER_HOST` still points to the Podman socket
- **AND** shell entry emits no read-only filesystem warning
- **AND** existing Docker paths remain untouched
