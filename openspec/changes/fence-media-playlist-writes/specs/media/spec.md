## ADDED Requirements

### Requirement: MPRIS playlist activation targets the listing owner

The host SHALL validate the live playlist capability and host generation
before activation. The MPRIS provider SHALL bind each listed playlist to the
unique D-Bus owner and object path that supplied it, and activation SHALL use
that owner rather than selecting a player again.

#### Scenario: The selected MPRIS owner changes after listing

- **WHEN** a playlist is listed by one unique D-Bus owner and the selected
  player changes before activation
- **THEN** activation SHALL target only the owner that supplied the playlist
  and SHALL NOT send the object path to the replacement owner

### Requirement: mpv queue and transport writes honor the host generation

The host SHALL carry its media generation through mpv queue preflight to the
provider socket write. mpv queue entries without a stable entry ID SHALL NOT
be offered as actionable rows.

#### Scenario: The media generation changes during mpv queue preflight

- **WHEN** mpv returns the queue after its host generation has become stale
- **THEN** the provider SHALL send no playlist-position mutation

The direct mpv socket regression covers its provider-side write fence. The
host-to-mpv queue path still needs an integration regression that pauses
between host preflight and socket dispatch. Native WinRT dispatch verification
also remains a Windows dependency.
