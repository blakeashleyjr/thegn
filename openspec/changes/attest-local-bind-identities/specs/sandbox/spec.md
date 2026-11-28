## ADDED Requirements

### Requirement: Local writable bind identity availability

Before creating a local OCI sandbox with writable, non-cache bind mounts, the
system SHALL obtain device, inode, file type, and owner identity for every such
source. If any identity is unavailable, the system SHALL refuse the launch
before container creation. After creation, the system SHALL re-attest admitted
source identities and remove the container on mismatch before pane or agent
code runs.

This host-side re-attestation detects persistent path replacement but does not
guarantee that the runtime consumed the admitted inode if a path is replaced
and restored during create.
