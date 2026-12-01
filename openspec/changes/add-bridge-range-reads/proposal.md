# Add bounded reads to the resident bridge

The resident bridge already binds a client to one remote worktree location and
streams filesystem notifications, but it cannot return binary document bytes.
Add a bounded range read to that same connection so callers can fetch selected
remote bytes without consulting a same-spelled local path. This is transport
support only; Files and browser surfaces remain follow-up work.

## Scope

- Add `fs.read` for one regular, non-symlink file range, capped at 64 KiB.
- Return the offset, opened file length, modification timestamp, and raw bytes.
- Use the existing short read deadline and connection lifetime.
- Document provider capability and qualification gaps.

## Out of scope

UI/browser integration, immutable placement-generation leases, provider range
reads, static asset serving, and cross-machine qualification.
