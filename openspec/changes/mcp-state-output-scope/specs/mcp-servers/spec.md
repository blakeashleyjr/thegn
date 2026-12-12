## ADDED Requirements

### Requirement: MCP state output stays scoped and shape-stable

The MCP state server SHALL scope applicable state reads to the worktree resolved when the server starts. `worktrees.list` SHALL remain an inventory exception. Session wait and snapshot reads SHALL verify that the target is a member of the serving worktree before reading output. Authorized state writes SHALL continue through daemon authorization without being rejected by the read-scope gate.

State payloads SHALL be redacted before any representation is returned, including both rendered text and encoded ANSI snapshots. A payload exceeding the fixed 64 KiB encoded result limit SHALL be marked `truncated: true` while preserving its documented JSON paths and field types. Truncation SHALL remove complete rows or format-aware units and SHALL keep processing bounded for large rosters.

State-fetch errors SHALL preserve stable control error classes in JSON-RPC error codes. Unknown tool names SHALL return `-32601`, while known tools hidden by policy SHALL return `-32001`.

#### Scenario: Session output cannot cross worktree boundary

- **WHEN** a wait or snapshot call names a session outside the serving worktree
- **THEN** the server rejects the call before reading session output

#### Scenario: Truncation preserves payload contract

- **WHEN** a list-shaped state response exceeds the fixed encoded result limit
- **THEN** the response keeps the same list path and field types, marks itself truncated, and remains valid JSON
