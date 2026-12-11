## ADDED Requirements

### Requirement: Shared SBPL profile writer

The core SBPL writer SHALL render deterministic complete profiles with a
version header, deny-default policy, typed filters, and validated parameter
references. It SHALL reject empty operation lists and unfiltered outbound
network rules.

#### Scenario: A caller renders a complete profile

- **WHEN** a caller supplies ordered rules, a valid tag, and validated
  parameter keys
- **THEN** the writer emits the deny-default header, preserves rule order,
  renders typed filters and parameter references, and returns parameter
  arguments separately for `sandbox-exec`
- **AND** the writer escapes quotes and backslashes, rejects control
  characters and unfiltered outbound rules, and preserves the supplied rule
  order
