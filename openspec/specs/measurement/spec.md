# Measurement

## Purpose

The host measures local worktree source and disk usage asynchronously for the
status bar. A missing measurement means unavailable or not yet measured, rather
than a fabricated zero.

## Requirements

### Requirement: LOC counts only source owned by the worktree

The LOC scan SHALL exclude every validated, normalized submodule path and its
descendants by matching repository-relative native path components beneath the
scanned root. A boundary SHALL match only its exact worktree-relative path;
same-named directories elsewhere in the tree MUST remain countable. Matching
MUST preserve native path semantics, including Windows separators and Unix
roots containing non-UTF-8 components.

#### Scenario: A root-level submodule does not hide unrelated source

- **WHEN** `lib` is a submodule and source exists at `src/lib/`
- **THEN** the LOC scan excludes `lib/` and counts `src/lib/`

#### Scenario: A repeated root suffix is unrelated

- **WHEN** the scanned root is `/tmp/wt`, `lib` is a submodule, and source
  exists at `/tmp/wt/mirror/tmp/wt/lib/`
- **THEN** only `/tmp/wt/lib/` is excluded

#### Scenario: Native paths preserve the submodule boundary

- **WHEN** a Windows worktree contains a submodule declared with `.gitmodules`
  path separators and a Unix worktree root contains non-UTF-8 bytes
- **THEN** the exact submodule directory and its descendants remain excluded
  while other source remains measurable
