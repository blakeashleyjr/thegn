# Fail closed when local bind identity cannot be attested

## Why

Local OCI launch already snapshots writable bind identities and checks them
after create, attempting to remove a container when a source changed. It
currently skips a source when the host cannot provide identity metadata, which
turns an unsupported check into an apparent success.

## Scope

Require a device, inode, file type, and owner identity for every local writable
non-cache bind before OCI container creation. Keep the existing post-create
re-attestation and best-effort cleanup behavior. This narrows the
unsupported-platform gap; it does not bind the engine's open to the admitted
inode and does not eliminate the pathname check/use race.

## Impact

Local OCI launches fail with a structured refusal when the host cannot inspect
a writable bind source. Read-only and cache binds are unchanged.
