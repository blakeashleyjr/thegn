## ADDED Requirements

### Requirement: Managed agents do not run optional Git auto maintenance

Managed agent processes SHALL disable Git's optional automatic garbage
collection and maintenance. Explicit Git maintenance commands remain available.

#### Scenario: A managed agent commits with shared refs read-only

- **WHEN** a managed agent commits to a writable lane ref while shared Git
  metadata such as `packed-refs` is read-only
- **THEN** Git's automatic maintenance does not try to rewrite that shared
  metadata
