## ADDED Requirements

### Requirement: Stable builder image derivation

The core SHALL detect the first usable repository artefact according to the
documented source precedence and derive an image key from the source bytes,
source kind, relative path, target platform, and recipe version. Detection
SHALL report other detected artefacts and SHALL NOT follow symlinks when
hashing files.

#### Scenario: Source or platform changes

- **WHEN** the source file bytes or target platform changes
- **THEN** the derived image key changes

#### Scenario: No usable source exists

- **WHEN** the repository has no supported source artefact
- **THEN** detection returns no builder image specification
