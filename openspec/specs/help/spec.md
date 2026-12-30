# help Specification

## Purpose

The in-app help (F1) is a registry of embedded pages with machine-checked coverage: every page is registered, every action and context is documented by a page that actually mentions it, and the generated pages (keybindings, config reference) are built from the same folds the CLI uses.

## Requirements

### Requirement: The help corpus is a registry

Every `docs/help/*.md` page SHALL be embedded via `help::pages::SOURCES` and every `SOURCES` entry SHALL exist on disk; page frontmatter (`id`, `title`, `order`, `parent`, `contexts`, `actions`) MUST reject unknown keys; the keybindings and config-reference pages MUST be generated at runtime and never hand-written.

#### Scenario: Orphan page

- **WHEN** a page is added to `docs/help/` without an `include_str!` in `SOURCES`
- **THEN** `every_help_page_is_registered` fails

### Requirement: Help metadata and navigation recover safely

Folded `actions:` and `contexts:` metadata lists MUST close before the closing
frontmatter fence; a list that reaches the fence unclosed MUST be rejected
without consuming page-body text. TOC recovery MUST report every member of a
parent cycle and promote one member per cycle so that its descendants remain
reachable. The generated config reference MUST render mentions of table
headers literally, without turning them into internal page links.

#### Scenario: Folded metadata reaches the fence

- **WHEN** a folded metadata list has no closing bracket before the closing `---`
- **THEN** parsing reports an unterminated list and leaves the page body intact

#### Scenario: Disconnected parent cycles

- **WHEN** the help registry contains multiple disconnected parent cycles with descendants
- **THEN** it reports each cycle member and keeps every descendant reachable in the TOC

#### Scenario: Table header mention in generated prose

- **WHEN** generated config prose mentions a table header such as `[[actions]]`
- **THEN** the reference renders it literally and the parser creates no page link for it

### Requirement: Help pages render within common terminal widths

Every registered help page, including generated pages, SHALL render at 60 and
100 columns without a panic or a line wider than the requested width. Rendering
MUST preserve every complete heading and the ordered contents and boundaries
of code blocks, wrapping long text rather than clipping it. Generated
keybindings action labels MUST replace control characters with spaces so a
custom action name cannot split a table row or inject markdown. Width checks
MUST measure the rendered segment runs and repeated fill glyphs. Every rendered
internal link MUST resolve to a registered page. Representative index,
environments and troubleshooting rendered body rows SHALL have golden coverage
alongside their heading outlines.

#### Scenario: Render the registered corpus

- **WHEN** the renderer is given every page from the help registry at 60 or
  100 columns
- **THEN** every rendered line fits, full headings and ordered code-block
  contents remain visible, representative body layouts match their goldens,
  and internal links point to registered pages

#### Scenario: Generated references preserve literal keys and following prose

- **WHEN** the effective keymap contains ``Alt-` `` or `Alt-|`
- **THEN** the generated keybindings page renders each complete chord and its
  action label in one intact table row
- **AND** the stable config reference omits `[observe]` tables while preserving
  the prose immediately preceding the next table

#### Scenario: Multiline custom action label stays in one generated row

- **WHEN** a configured `[[actions]]` name contains a line break or other
  control character
- **THEN** the generated keybindings page replaces each control character with
  a space and keeps the label inside one intact two-column table row

### Requirement: Help markdown tables preserve escaped endings and block boundaries

Pipe-table parsing SHALL preserve a trailing backslash and a final escaped pipe
(`\|`) in the last cell. A table SHALL end before any line that opens another
block, including a blockquote containing a pipe.

#### Scenario: Escaped final pipe and trailing backslash

- **WHEN** a table row's final cell ends with a trailing backslash or an escaped pipe
- **THEN** the parser keeps the literal backslash or pipe in that cell

#### Scenario: Following block ends a table

- **WHEN** a pipe-containing blockquote immediately follows a table
- **THEN** the table ends before the blockquote and the quote parses as its own block

### Requirement: Actions, zones and panel contexts are documented

Every bindable action id SHALL be claimed by some non-generated page's `actions:` list and MUST be mentioned in that page's body (by chord, id or a distinctive label word); every `zone:*` context SHALL be claimed by a page; every `panel:*` context SHALL be claimed or pinned in `test/help-context-ratchet.txt`. The action and prose allowlists (`test/help-ratchet.txt`, `test/help-prose-ratchet.txt`) are shrink-only.

#### Scenario: New action without a page

- **WHEN** an `ActionSpec` is added and no page claims its id
- **THEN** the action-docs ratchet fails

#### Scenario: Claimed but unwritten

- **WHEN** a page claims an id its body never mentions
- **THEN** the prose ratchet fails

### Requirement: Help pages drop author comments from rendering and search

Help page bodies SHALL treat a line whose first non-space text is `<!--` as an
author comment opener. A comment MUST be dropped through the first line
containing `-->`, or to the end of the body when unclosed, and MUST NOT appear
in rendered text or help search. A comment line MUST end a paragraph, table or
list run so an adjacent comment is not consumed as a table row or list
continuation. Inside a fenced code block, comment text MUST be preserved
verbatim.

#### Scenario: Standalone and adjacent author comments

- **WHEN** a page has an HTML comment after a paragraph, immediately after a
  table row, or indented immediately after a list item, or an unclosed comment
- **THEN** parsing drops the comment text, keeps the table row and list item
  intact, and the rendered and searched text contains no comment text

#### Scenario: Comment inside fenced code

- **WHEN** an HTML comment appears inside a fenced code block
- **THEN** the code block preserves it verbatim

### Requirement: The native client's help names its own chords

The native client SHALL show the authored pages with each inline-code chord that
is a TUI default for an action replaced by a binding that runs that action under
the keymap in force. An action that no binding reaches, including one whose only
sequence starts with a chord that already runs something else, SHALL be named and
marked `(palette)`, and one the client lacks SHALL be marked `(terminal UI only)`.
A binding's characters SHALL NOT change the markup around it. Fenced code,
unmodified keys other than `F1`, and `Ctrl-C`-style control notation SHALL be left
as authored.

Authored pages SHALL write a chord that names a global action with hyphens or
spaces (`Alt-w`, `Alt-/`, `Alt w`). They SHALL write a key that belongs to one
surface, or that stands for the key press itself, with plus signs (`Alt+w`), and
the client SHALL leave that spelling as authored.

#### Scenario: A page names a chord the client binds elsewhere

- **WHEN** the native client opens a page naming `Ctrl-Space` for the palette
- **THEN** the page and its search excerpt show the client's palette binding

#### Scenario: The user rebinds or unbinds an action

- **WHEN** a user override rebinds `new-worktree` and unbinds `new-project`
- **THEN** pages show the new chord for the first and mark the second `(palette)`

#### Scenario: A surface's own key shares a global chord

- **WHEN** the user rebinds `new-worktree` and opens the Search & Replace page,
  whose whole-word toggle is `Alt+w`
- **THEN** the page still shows `Alt+w` for the toggle

#### Scenario: Another binding shadows the action's sequence

- **WHEN** `new-worktree` is bound to `leader w` and the leader chord itself is
  bound to the palette
- **THEN** pages mark `new-worktree` `(palette)` instead of showing the sequence

### Requirement: Docked Help exposes corpus search

The docked Help section SHALL show a right-aligned search field in its header.
Keyboard focus with `/` SHALL search all registered help pages using the same
search engine and ranker as the F1 overlay. The user SHALL be able to move
through matches and open a result in the docked panel at its matched section.
The F1 overlay SHALL also open each body result at its matched section, even
when multiple headings on the page have the same text. Pressing Enter in the
F1 overlay with no matching results SHALL keep search open with the typed query
intact rather than closing search or discarding the query.

#### Scenario: Search from the docked panel

- **WHEN** the Help section has focus and the user presses `/`
- **THEN** the header field accepts a query, displays matching pages, and Enter
  opens the selected match in the docked Help panel

#### Scenario: Overflowing docked Help query

- **WHEN** the docked panel is narrow and the typed query is wider than the header field
- **THEN** the section label stays visible, the field shows an ellipsis followed by the query's tail and the cursor, and the field shrinks or is omitted before it displaces the label

#### Scenario: F1 overlay search result under a repeated heading

- **WHEN** a body result is under the second of two headings with identical
  text and the user opens it from the F1 overlay
- **THEN** the overlay scrolls to the second heading

#### Scenario: Enter without search results keeps the query

- **WHEN** the F1 overlay search has no matching results and the user presses
  Enter
- **THEN** search stays open with the typed query intact and the current page
  remains open
