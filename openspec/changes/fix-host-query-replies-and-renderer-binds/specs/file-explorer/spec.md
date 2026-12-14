## ADDED Requirements

### Requirement: Contained renderers under HOME expose only what they need

When a contained document renderer is installed under the user's HOME, the
renderer sandbox SHALL keep HOME hidden and SHALL read-only bind only the
renderer binary's own directory plus the install prefix's `lib`, `lib64` and
`share/poppler` directories that exist. It MUST NOT bind HOME itself or the
whole install prefix.

#### Scenario: Renderer in a home prefix

- **WHEN** the PDF renderer resolves to `~/.local/bin/pdftoppm`
- **THEN** the sandbox binds `~/.local/bin` and the existing `~/.local/lib`
  style directories, and `~/.local/share` stays unreadable
