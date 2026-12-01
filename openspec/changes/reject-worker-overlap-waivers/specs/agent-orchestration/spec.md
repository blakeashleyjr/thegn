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
