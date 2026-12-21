# macOS app launcher

## ADDED Requirements

### Requirement: macOS offers a rehearsed batteries-included artifact

The macOS app builder SHALL offer an explicit batteries mode that places the
Thegn binary, explicitly supplied Alacritty executable, and Fira Code Nerd Font
inside the app bundle. Before promotion, it SHALL stage an enabled Darwin
executable and its release identity through the shared verifier, which SHALL
authenticate the release manifest and attestation against the pinned Thegn
repository, current tag, and expected source commit. It SHALL generate
Alacritty and Fontconfig configuration that references the bundled font,
create the user's writable Alacritty config only when absent, and launch the
bundled terminal without relying on PATH or a system font installation.
Release packaging SHALL pass a clean-host launch rehearsal before publication.

#### Scenario: Finder launch uses bundled components

- **WHEN** a user opens an app produced in batteries mode
- **THEN** its launcher starts bundled Alacritty with a generated writable
  config and exposes the bundled font and Thegn binary without requiring PATH
  or a system font installation

#### Scenario: Existing Alacritty config is preserved

- **WHEN** the user already has an Alacritty configuration
- **THEN** the artifact uses its own writable generated copy and does not
  overwrite the user's file

#### Scenario: Existing per-app config is preserved

- **WHEN** the user already has the generated per-app Alacritty config
- **THEN** the launcher leaves that file unchanged

#### Scenario: Invalid or non-Darwin release input preserves the existing app

- **WHEN** the builder receives an absent, unauthenticated, modified, or
  non-Darwin release input
- **THEN** it refuses before promotion and leaves the existing app unchanged
