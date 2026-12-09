# Diagnostics

## ADDED Requirements

### Requirement: Worker failures have stable codes

Worker lifecycle failures SHALL expose a stable machine-readable code and an
independent safe human-readable message. Diagnostic output MUST NOT include provider
credentials or raw secret material.

#### Scenario: Provider reports a worker failure

- **WHEN** a worker operation fails
- **THEN** diagnostics expose its stable code and safe message independently
  of provider-specific prose
