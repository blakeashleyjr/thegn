## ADDED Requirements

### Requirement: Selected local files are served as revision-consistent bytes

thegn SHALL serve the original bytes of one selected image, PDF or approved
asset from the authorized worktree through a reader bound to that worktree's
root and an allowed resource set. The reader SHALL be independent of the
browser transport and SHALL NOT change the `preview.fetch` diagnostic
contract.

The path SHALL be resolved at open time beneath the held root descriptor with
no symlink or magic link in any component. On the `openat2` path, mount
crossings SHALL be refused. If `openat2` is unavailable and the component walk
is used, each opened component SHALL be checked against the root's device; this
compatibility fallback cannot detect same-filesystem bind mounts and is not
atomic against concurrent directory renames. Deployments requiring those
stronger guarantees SHALL fail closed rather than use the fallback.
Non-canonical path variants (absolute, empty, `.` or `..` components,
backslashes, control characters) SHALL be refused, not normalized. Hard-linked
files, directories (no listing), FIFOs, sockets, devices, `.git` components
and directories that are nested repository roots SHALL be refused. Each type
SHALL be fixed by the resource set. PNG, JPEG, GIF, WebP, PDF, WOFF and WOFF2
SHALL also be checked
against their leading magic bytes. CSS and opaque binary assets have no magic
signature and SHALL be admitted only by an exact approved resource-set path.
SVG and HTML are not servable types.

Representation-bearing 200 and 206 responses SHALL carry the exact MIME type
fixed by the resource set and `X-Content-Type-Options: nosniff`; opaque binary
assets are served as attachments. Bodyless 304, 412 and 416 responses SHALL
carry no Content-Type because they contain no representation body.

The documented defaults are 4 KiB paths, 255-byte components, 64 levels,
1 KiB request header values, 64 MiB files, eight open handles per reader,
64 KiB per chunk and a 30-second handle lifetime.

#### Scenario: A file is opened outside the allowed set or root

- **WHEN** the path names a symlink, hard link, directory, special file, a
  type outside the resource set, a nested repository, or a non-canonical
  variant
- **THEN** the open is refused before any byte is served

#### Scenario: A version is identified and revalidated

- **WHEN** a file is opened
- **THEN** its metadata carries a strong validator derived from the exact
  immutable byte snapshot returned by the reader
- **AND** different bytes produce a different validator
- **AND** `If-None-Match` naming it answers 304 and `If-Match` not naming it
  answers 412

#### Scenario: A range is requested

- **WHEN** a single satisfiable byte range is requested
- **THEN** the response is 206 with `Content-Range` and only those bytes
- **AND** an invalid or multi-range value serves the whole file with 200, and
  an unsatisfiable range answers 416 with `Content-Range: bytes */<len>`

#### Scenario: A PDF changes between requests

- **WHEN** a range request is conditioned with `If-Range` on a version that
  is no longer current
- **THEN** the whole current version is served with 200 and its new
  validator, never a range of the new bytes under the old validator

#### Scenario: A file changes during a read

- **WHEN** the open file is written or truncated, or its path is renamed or
  atomically replaced, while a body is streaming
- **THEN** the next chunk fails instead of returning bytes from another
  version

#### Scenario: Limits and release

- **WHEN** the open-handle limit is reached, a handle outlives its lifetime,
  a file exceeds the size limit, or a header value exceeds its limit
- **THEN** the request is refused with a typed error
- **AND** dropping or closing a handle or body releases its descriptor and
  concurrency slot
