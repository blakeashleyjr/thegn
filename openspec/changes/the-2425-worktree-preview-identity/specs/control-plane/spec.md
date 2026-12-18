## ADDED Requirements

### Requirement: Browser file grants remain separate from paired control credentials

Browser file preview MAY use a paired bearer with `read` scope once, at the
trusted viewer origin, to mint a separate random file grant. That grant is
limited to one worktree-bound file revision and its relative assets; it is not
a control-plane bearer and MUST NOT be accepted by any control API operation.
The control bearer MUST NOT be copied into a browser URL, cookie, HTML document,
or sandboxed frame. This flow SHALL NOT add a CORS origin or relax the
existing allowlist. `preview.fetch` remains an `exec`-scoped diagnostic
operation and is not the browser file transport.

#### Scenario: A read-scoped paired browser opens one file

- **WHEN** an authenticated viewer with `read` scope requests a file preview
- **THEN** the trusted origin mints a short-lived file grant for that exact
  worktree, path and revision, and the paired bearer is never exposed to the
  file document

#### Scenario: A file grant is presented to a control API route

- **WHEN** a browser file grant is sent to a control API operation
- **THEN** authentication rejects it because it is not a paired control bearer

#### Scenario: An unlisted origin requests cross-origin access

- **WHEN** the untrusted document or app origin requests a control API route
- **THEN** the response grants no CORS access and the trusted viewer continues
  to perform authorized file reads on its exact origin
