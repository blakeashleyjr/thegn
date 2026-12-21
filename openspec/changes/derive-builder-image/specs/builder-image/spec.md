## ADDED Requirements

### Requirement: Stable builder image derivation

The core SHALL detect the first usable repository artefact according to the
documented source precedence and derive an image key from the source bytes,
source kind, relative path, target platform, and recipe version. Detection
SHALL report other detected artefacts and SHALL NOT follow symlinks when
hashing files. A synthesized source SHALL include the bytes of its detected
language manifests and any present lockfiles in its source digest. A Nix flake
source SHALL include a present `flake.lock`, and a devenv source SHALL include a
present `devenv.lock` and `devenv.yaml`, in its source digest.

#### Scenario: Source or platform changes

- **WHEN** the source file bytes or target platform changes
- **THEN** the derived image key changes

#### Scenario: Synthesized manifest changes

- **WHEN** the bytes of a detected language manifest or present lockfile change
- **THEN** the synthesized image key changes

#### Scenario: Nix lockfile changes

- **WHEN** a Nix flake source's `flake.lock`, or a devenv source's
  `devenv.lock` or `devenv.yaml`, is added or its bytes change
- **THEN** the derived image key changes

#### Scenario: No usable source exists

- **WHEN** the repository has no supported source artefact
- **THEN** detection returns no builder image specification
