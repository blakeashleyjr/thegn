# Workspace status refresh

## Requirements

### Requirement: Idle worktree status refresh is bounded

The host SHALL scan git glyph status only for visible, recently touched,
pane-bearing, or agent-bearing worktrees. Worktrees outside that scope SHALL
keep their last-known cached glyphs and SHALL NOT enter periodic scan batches.
The default busy interval SHALL be 30 seconds and remain overridable with
`THEGN_BG_MODEL_REFRESH_MS`. The process-wide glyph scan pool SHALL run at most
two concurrent scans. Each hydration SHALL submit at most two git glyph scans,
regardless of how many in-scope worktrees are uncached or stale; the active
worktree SHALL be preferred within that budget.

The host SHALL perform fresh branch, glyph, and panel Git reads only for the
active or otherwise admitted worktree, or when a relevant filesystem/ref change
signal invalidates its cached snapshot. A missing observation SHALL remain
unavailable to consumers that make Git-backed decisions; display code MAY use
the registry branch as a labeled fallback. Idle hydration SHALL NOT issue a
fresh branch lookup for every uncached registry row. Worktree discovery SHALL
use the shared `worktrees/` directory metadata as its change signal and SHALL
enumerate per-worktree admin entries only after that signal changes. Signal
gaps SHALL have a bounded recovery check.

#### Scenario: Idle registry branch observations

- **WHEN** repeated model hydrations run without a worktree or ref change
- **THEN** uncached dormant rows SHALL remain unavailable to Git-backed
  decisions and SHALL use cached values or their existing display fallback
- **AND** fresh Git branch work SHALL remain scoped to admitted rows rather
  than growing with the registry

#### Scenario: Worktree metadata changes

- **WHEN** the shared Git `worktrees/` directory metadata changes
- **THEN** discovery SHALL enumerate its entries and refresh newly registered
  worktrees
- **AND** unchanged directory metadata SHALL avoid per-entry admin-file stats

#### Scenario: Large dormant worktree registry

- **WHEN** the host is idle with a registry containing 1,000 worktrees
- **THEN** every scan batch SHALL contain only visible, recently touched,
  pane-bearing, or agent-bearing worktrees
- **AND** other registered worktrees SHALL remain available from cached glyphs
- **AND** concurrent status scans SHALL not exceed two

#### Scenario: Many in-scope rows are stale together

- **WHEN** one hydration sees 1,000 in-scope worktrees without fresh glyphs
- **THEN** it SHALL submit at most two git glyph scans
- **AND** it SHALL include the active worktree when that worktree needs a scan
- **AND** remaining rows SHALL retain their last-known glyphs until later
  hydrations service them

### Requirement: Periodic CI refresh is focused

The host SHALL refresh CI run history only for the focused worktree during
periodic refresh. Background worktrees SHALL continue to use their cached CI
history until focused.

#### Scenario: Focused CI refresh

- **WHEN** a periodic CI refresh is requested
- **THEN** only the focused worktree SHALL trigger a provider refresh

### Requirement: Forge refreshes honor configured cache TTLs

Periodic UI refreshes for pull requests and issue trackers SHALL skip provider
calls while the focused worktree's cache is younger than the configured
`[pr] ttl_secs` or `[issues] ttl_secs`. Explicit issue refreshes SHALL bypass
the cache TTL.

#### Scenario: Focused provider cache remains fresh

- **WHEN** a periodic pull request or issue refresh is requested before its
  configured cache TTL expires
- **THEN** the cached result SHALL be reused without starting another provider
  call
