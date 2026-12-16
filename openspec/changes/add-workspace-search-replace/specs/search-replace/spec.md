# Search & Replace

## ADDED Requirements

### Requirement: Workspace search runs off the event loop, streamed and cancellable

Workspace content search SHALL run on a background worker (never on the event
loop), stream results in bounded batches over a channel with a
`TerminalWaker` pulse per batch, and be cancellable: every query or option
edit MUST supersede the previous search via a generation token, stale batches
MUST be discarded at the drain, and the worker MUST observe cancellation
between batches so an abandoned search stops consuming CPU. The result set
MUST be bounded by `[search] max_results` with an explicit truncation
indicator. Filesystem walk and read errors MUST be counted and surfaced in the
CLI footer or overlay status so a partial result set is not presented as
complete. Individual read failures MUST NOT fail the whole search. An idle
open surface MUST cost nothing (no polling, no ticks).

#### Scenario: Results stream while the user types

- **WHEN** a query is edited mid-search
- **THEN** the previous generation's in-flight batches are discarded, its
  worker stops at the next batch boundary, and only the new generation's
  results render

#### Scenario: Search never blocks the loop

- **WHEN** a search over a large worktree is running
- **THEN** the loop keeps compositing frames, results arrive via channel
  drains on waker pulses, and an idle wake still yields a `Skip` render plan

#### Scenario: Filesystem errors identify incomplete results

- **WHEN** a workspace search encounters an unreadable file or a walk error
- **THEN** the search continues and reports how many filesystem entries were
  skipped because of errors

### Requirement: A dedicated surface previews and selectively applies replacements

thegn SHALL provide a focusable Search & Replace surface with query and
replacement fields, literal and regex modes (regex capture groups expandable
in the replacement), case/whole-word options, glob include/exclude, and
hidden/ignored toggles honoring `[search] respect_gitignore`. Results MUST be
grouped by file with per-match and per-file toggles, each visible match MUST
show a before/after preview rendered without touching the filesystem, an
invalid regex MUST surface as an inline error without starting a search, and
a match row MUST offer an editor-seam handoff opening the file at that line.
Surface state persists for the session only — no database write.

Literal mode SHALL use ASCII `\w` characters for whole-word boundaries
regardless of the case-sensitivity option. With case-sensitive matching
disabled, literal mode SHALL fold ASCII letters only; regex mode SHALL use the
regex engine's Unicode case folding and word boundaries. Glob matching SHALL
memoize repeated suffix states so user-supplied `**` patterns do not cause
exponential backtracking.

#### Scenario: A toggled-off match is not applied

- **WHEN** the user deselects one match in a file and applies
- **THEN** every selected match is replaced and the deselected span is left
  byte-identical

#### Scenario: Capture groups render in the preview

- **WHEN** mode is regex with query `fn (\w+)` and replacement `fn $1_v2`
- **THEN** each match's preview shows the captured name substituted before
  any apply happens

#### Scenario: Literal and regex modes have explicit case semantics

- **WHEN** the user searches for `é` with case sensitivity disabled
- **THEN** literal mode does not match `É`, while regex mode may match it under
  Unicode case folding

#### Scenario: Repeated double-star globs stay bounded

- **WHEN** a long path is checked against a glob with several `**` groups and
  repeated literal suffixes
- **THEN** the matcher evaluates each pattern and path offset state at most once

### Requirement: Replacements apply through one guarded write path

All replacement writes — from the surface, the CLI, and the structural tier —
SHALL go through a single apply path that runs off the event loop and, per
file: validates the provider/scanner pathname before reading it, re-reads the
file, verifies each selected match's recorded content snapshot still holds (a drifted match MUST be skipped and reported, never
applied against changed content), applies edits bottom-up, and writes
atomically (temp-then-rename in place, permissions preserved). The path MUST
confine writes to the worktree root (no symlink escape), refuse symlinks in the
selected path before reading or writing, and MUST always exclude `.git/`. Unix
temporary files MUST be owner-only until target permissions are restored.
Invalid or overlapping spans MUST be counted separately from
matches skipped because the source changed. One file's failure (read-only,
permission denied) MUST be reported per-file without aborting the batch, and
the apply summary MUST be surfaced — never silently swallowed.

#### Scenario: A file changed since the scan is skipped

- **WHEN** a matched line was modified between search and apply
- **THEN** that match is skipped, the report names the file as drifted, and
  the other files' replacements still apply

#### Scenario: An invalid edit span is not reported as drift

- **WHEN** an edit span is out of range or overlaps another accepted span on an
  unchanged line
- **THEN** the apply summary counts it as invalid and leaves the drift count at
  zero

#### Scenario: A read-only worktree reports instead of aborting

- **WHEN** apply hits a file it cannot write
- **THEN** that file is reported failed with the reason and the remaining
  files are still processed

#### Scenario: A directory swapped for a symlink after the check cannot redirect the write

- **WHEN** a directory component of a file's path is replaced with a symlink
  pointing outside the worktree after the containment check passed
- **THEN** on Unix the write stays bound to the directory that passed the
  check (the read, temp create and rename go through one descriptor for the
  checked parent directory, opened without following symlinks), and nothing
  outside the worktree is written
- **AND** if the swap happens before that checked directory is opened, that
  file is refused and reported without writing through the symlink

The Unix guarantee is implemented with directory-relative operations. Windows
currently retains path-based temporary-file creation and rename after the
canonical containment and final-component no-follow checks. A parent swap in
that interval can still redirect a write on Windows; parent-handle-relative
replacement is deferred from THE-3534 and remains platform work.

#### Scenario: A selected pathname becomes a symlink before apply

- **WHEN** a regular file selected by the scan is replaced by a symlink before
  its edit is applied
- **THEN** that pathname is refused and the link target remains unchanged

### Requirement: Structural search is an optional provider seam

Structural (AST-pattern) search and rewrite SHALL be a provider seam: an
object-safe trait with a `[search] structural` config kind (`ast-grep`
implemented, `none`, others reserved), caps declaring search and rewrite
support, a `SeamError`-classified error type, and a cheap offline `Probe` in
`thegn doctor`. The ast-grep implementation MUST invoke the vendor CLI
argv-only from its implementation file, fold JSON results into the same match
model, and MUST NOT let the vendor tool write files — structural rewrites
apply only through the guarded write path. Each invocation MUST have a wall
clock timeout, a failing stdout byte cap, and a bounded stderr tail; timeout,
output-limit, and process-supervision failures MUST surface as structural
provider errors. An absent binary MUST degrade as `NotInstalled`: the
structural mode explains what is missing while the textual tiers keep working.

#### Scenario: Structural rewrite goes through the guarded path

- **WHEN** an ast-grep pattern with a rewrite is applied
- **THEN** ast-grep only computes matches and replacement text, and the
  guarded apply path performs every write with its drift and atomicity rules

#### Scenario: Missing ast-grep degrades to textual search

- **WHEN** `[search] structural = "ast-grep"` but the binary is not on PATH
- **THEN** structural mode reports the missing binary, literal/regex search
  is unaffected, and `thegn doctor` shows the probe as unavailable

#### Scenario: Structural vendor output is bounded

- **WHEN** ast-grep hangs or emits more JSON than the configured process cap
- **THEN** the invocation is terminated and structural search returns an
  explanatory provider error without retaining unbounded output

### Requirement: Search and replace project the capability catalog

Externally invokable search operations SHALL be `thegn_core::capability::CATALOG`
rows gated by `required_scope(verb)`: `search.query` (read scope; the
`thegn search` CLI verb with JSON output) and `search.replace` (write scope;
`thegn search --replace` prints a plan, `--apply` performs it through the
guarded write path). No surface may carry a second policy table; the MCP
projection of `search.replace` follows the write-MCP scope-gating work and is
recorded as a listed gap until it lands.

#### Scenario: Headless replace without apply is a dry run

- **WHEN** `thegn search --replace <tpl>` runs without `--apply`
- **THEN** the plan (files, match counts, previews) prints and no file is
  modified

#### Scenario: Headless apply refuses a truncated result

- **WHEN** `thegn search --replace <tpl> --apply` (textual or `--structural`)
  finds more matches than `--max` / `[search] max_results`
- **THEN** no file is modified and the command fails naming the cap and
  `--max 0` for a CLI result cap; the structural provider cap is named and
  requires narrowing the query. Dry-run and query output mark the result
  `(truncated)`.

#### Scenario: Structural JSON identifies a bounded result

- **WHEN** structural JSON query results exceed the CLI or provider limit
- **THEN** the bounded JSON array remains on stdout and stderr identifies the
  limit and signals truncation

#### Scenario: Apply requires the write scope

- **WHEN** a caller holding only the read scope invokes the
  `search.replace` verb
- **THEN** the operation is refused by the scope check shared with every
  other catalog surface
