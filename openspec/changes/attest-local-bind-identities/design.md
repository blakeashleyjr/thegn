# Design

`admitted_identities` returns an error naming the first local writable,
non-cache bind whose identity cannot be read. `ensure_noncompose` turns that
into `MountAttestationUnsupported` before container creation. The existing
post-create path still checks source identity and removes the new container on
drift before the caller can run pane or agent code.

The check is path based. A source can still change after admission and before
the runtime opens it; an attacker that restores the original path before
post-create inspection can evade this check. Stable-handle consumption and
engine-side source attestation remain required for THE-305.
