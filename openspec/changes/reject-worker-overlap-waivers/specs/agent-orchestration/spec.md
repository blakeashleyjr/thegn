## ADDED Requirements

### Requirement: Worker chunk metadata cannot waive scope collisions

During chunk admission, a worker-supplied `overlaps:` entry MUST NOT suppress
file collision checks against an active sibling. A collision can only be
waived through the separate authorized scope-override path; the frontmatter
value itself is descriptive metadata and grants no authority.

#### Scenario: A worker names an active sibling in `overlaps:`

- **WHEN** a chunk declares an active sibling in `overlaps:` and their file
  scopes collide
- **THEN** admission reports the collision unless a separate authorized scope
  override is supplied

### Requirement: Successful chunk dependencies remain satisfied after integration

When resolving `after:` against the governing attempt for a same-stage chunk,
`done`, `merged`, and `landed` statuses MUST count as successful. In particular,
moving an integrated chunk from `merged` to `landed` MUST NOT revoke a satisfied
dependency.

#### Scenario: An integrated prerequisite is landed

- **WHEN** the newest unambiguous same-stage attempt for a prerequisite has
  status `landed`
- **THEN** a dependent chunk's `after:` reference is satisfied
