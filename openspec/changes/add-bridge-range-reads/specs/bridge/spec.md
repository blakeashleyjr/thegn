## ADDED Requirements

### Requirement: Remote bridge file reads stay bound to the connected owner

The bridge SHALL read a requested byte range from the filesystem of the agent
serving the active bridge connection. It SHALL return the exact bytes, byte
offset, opened file length, and opened file modification timestamp. Each request
SHALL be limited to 64 KiB, reject non-regular files and final-component
symlinks, and fail when the connection is unavailable. A caller MUST NOT
silently retry a failed remote read against a local path with the same spelling.

#### Scenario: Read a remote binary range

- **WHEN** a connected bridge receives a valid path, offset, and bounded length
- **THEN** it returns those bytes from the remote filesystem with the remote
  file length and modification timestamp

#### Scenario: Refuse unsafe or excessive reads

- **WHEN** a range exceeds the cap, the path is a symlink or special file, or
  the requested offset is past EOF
- **THEN** the bridge returns an error and no bytes

#### Scenario: The bridge is disconnected

- **WHEN** a file read is requested after the owner connection closes
- **THEN** the request errors without consulting a local same-spelled path
