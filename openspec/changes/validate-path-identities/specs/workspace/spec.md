## ADDED Requirements

### Requirement: Admit externally supplied names before normalization

The CLI, control API, and MCP SHALL reject malformed worktree, branch,
environment, and agent names before trimming, slugification, prefixing,
configuration lookup, repository probes, or process launch. Branch names may be
hierarchical when the caller uses a literal branch, and must satisfy Git ref
rules. Git revision expressions must reject option-position hazards while
retaining supported revision syntax. Actual path fields retain path validation
and are not subject to name rules.

#### Scenario: Unsafe raw name is rejected

- **WHEN** a caller supplies a name with traversal, an absolute path, a leading
  dash, a control character, or a value beyond the byte limit
- **THEN** the request is refused before normalization or process launch

#### Scenario: Hierarchical literal branch is accepted

- **WHEN** a caller supplies a valid hierarchical Git branch name to a mode
  that uses the literal branch
- **THEN** its separators and exact name are preserved

#### Scenario: Revision syntax remains supported

- **WHEN** a caller supplies a supported non-option Git revision expression
- **THEN** shared operand validation preserves the expression for Git to resolve
