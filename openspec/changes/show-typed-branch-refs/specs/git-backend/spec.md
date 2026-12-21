### Requirement: Branch rows preserve canonical identity

The Branches panel SHALL list local branches, remote-tracking refs, and tags.
Every row SHALL retain its canonical full refname through filtering and
selection, and local metadata and HEAD state SHALL be joined by canonical local
ref identity. Local branch write actions and selected-local-branch custom
command variables SHALL be unavailable for remote-tracking and tag rows.

#### Scenario: Local branch and tag share a short name

- **WHEN** a checked-out local branch has the same short name as a tag
- **THEN** its upstream, divergence, and HEAD state remain attached to the local
  branch row, and rebase uses the local ref as its revision operand

#### Scenario: Ref metadata cannot be represented safely

- **WHEN** ref output is invalid UTF-8 or exceeds parser bounds
- **THEN** the query fails without constructing lossy or oversized cache rows,
  and the panel retains last-known-good typed rows while reporting partial
  availability

#### Scenario: Annotated tag has no committer date

- **WHEN** a tag object does not provide a direct committer date
- **THEN** the panel omits its age instead of rendering a fabricated epoch age
