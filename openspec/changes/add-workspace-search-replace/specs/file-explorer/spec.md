# File Explorer — non-text preview routes

## ADDED Requirements

### Requirement: Non-text files preview through additive routes

The preview pane SHALL extend its content-type routes with: `.docx` documents
rendered as bounded extracted paragraph text through the existing text route;
archives (`.zip`, `.tar` families) listed as a bounded table of entries (name,
size) with an explicit truncation indicator; and files of unknown binary type
falling back to the hex view rather than raw bytes. TAR symlink entries SHALL
show GNU long-link targets. Classic ZIP archives with exactly 65,535 entries
SHALL remain listable; that count alone does not identify ZIP64. Archive
listings SHALL cap retained entries, total text, and tar scan bytes; corrupt
archives SHALL show an unavailable note and a bounded hex prefix. All
extraction and listing MUST run
off the event loop with results delivered over a channel and a waker pulse,
and every route MUST degrade to a plain-text explanation when parsing fails.
These routes depend on no AI/agent layer.

#### Scenario: A docx previews as extracted text

- **WHEN** the user previews a `.docx` file
- **THEN** the preview pane shows extracted paragraphs through the text route,
  parsed off the event loop; heading styles and table layout are not retained

#### Scenario: An archive lists its entries

- **WHEN** the user previews a `.zip` file
- **THEN** a bounded entry listing (names and sizes) renders, and a corrupt
  archive shows an unavailable note followed by a bounded hex prefix instead
  of erroring the pane

#### Scenario: A complete classic ZIP at the entry-count limit remains listable

- **WHEN** the user previews a classic `.zip` archive with exactly 65,535 entries
- **THEN** the archive lists up to the configured preview limit and shows the
  truncation indicator only when entries remain hidden

#### Scenario: TAR preview shows the GNU symlink target

- **WHEN** a TAR symlink has a GNU long-link target
- **THEN** the archive listing shows that target and marks the preview truncated
  when the entry or scan limit hides further content

#### Scenario: Unknown binary falls back to hex

- **WHEN** the user previews a file with no recognized route and non-text
  content
- **THEN** the existing hex view renders instead of raw bytes

### Requirement: Markdown file drops resolve from the receiving document

The Files tree drag route SHALL insert a shell-safe path into a terminal or a
relative Markdown link into an editor whose UI-tracked receiving document is
Markdown at release time. The read-only Files preview SHALL reject insertion.
Markdown labels SHALL escape ASCII punctuation as literal text, and
destinations SHALL be relative to the receiving document before percent
encoding.

#### Scenario: Drop an asset into a nested Markdown document

- **WHEN** the user drops `assets/map.png` onto `docs/guide.md`
- **THEN** the editor receives `[map\\.png](../assets/map.png)` as one bracketed
  paste, without executing it
