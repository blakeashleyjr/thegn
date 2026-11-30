# Design

`admitted_identities` returns an error naming the first local writable,
non-cache bind whose identity cannot be read. `ensure_noncompose` turns that
into `MountAttestationUnsupported` before container creation. After creation,
the existing path checks source identity, attempts bounded container removal
on drift, and refuses the launch before the caller can run pane or agent code.
Removal is best effort and is not verified; a failed removal can leave the
container running. Verifying cleanup is still required work.

OCI admission also refuses a local writable source whose final component is a
symlink. OCI runtimes follow that link while creating the bind, so the link's
own inode cannot attest the target inode the runtime consumes. This does not
close parent-component or rename races; path-based source resolution by all
backends remains a known limitation.

The check is path based. A source can still change after admission and before
the runtime opens it; an attacker that restores the original path before
post-create inspection can evade this check. Stable-handle consumption and
engine-side source attestation remain required for THE-305.
