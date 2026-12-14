## ADDED Requirements

### Requirement: Contained renderers under HOME expose only what they need

When a contained document renderer is installed under the user's HOME, the
renderer sandbox SHALL keep HOME hidden and SHALL read-only bind only the
renderer binary's own directory plus the install prefix's `lib`, `lib64` and
`share/poppler` directories that exist and resolve within their intended
subtrees. It MUST NOT bind HOME itself, the whole install prefix, or a target
outside one of those subtrees through a symlink.

#### Scenario: Renderer in a home prefix

- **WHEN** the PDF renderer resolves to `~/.local/bin/pdftoppm`
- **THEN** the sandbox binds `~/.local/bin` and the existing `~/.local/lib`
  style directories, and `~/.local/share` stays unreadable

#### Scenario: Library directory symlink points at shared home data

- **WHEN** `~/.local/lib` is a symlink to `~/.local/share`
- **THEN** the sandbox does not bind the symlink target as a library directory
- **AND** `~/.local/share` stays unreadable
