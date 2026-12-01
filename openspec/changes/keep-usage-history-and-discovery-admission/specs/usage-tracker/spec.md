## Requirements

### Requirement: Record only dated Codex observations

The system SHALL persist a Codex history sample only when the source event has
an observation timestamp. It SHALL still read bounded stored history for every
currently readable window, including a window from an undated Codex event.

#### Scenario: Undated Codex event preserves prior history

- GIVEN a dated Codex sample is stored for a window
- WHEN the readable window is gathered from an event without a usable timestamp
- THEN no new history sample is written
- AND the stored bounded history remains available to the Usage view

### Requirement: Share discovered profile-root admission

Gather and cache-only readers SHALL use the same configured and derived profile
roots for discovered accounts. A discovered account SHALL remain admitted only
when its provider is enabled and its root is currently in scope.

#### Scenario: Enabled provider shares another provider's derived root

- GIVEN profile discovery is enabled and two providers are enabled
- WHEN one provider's active home derives a sibling profile root containing the
  other provider's marked account
- THEN gather and cache-only readers apply the same root admission outcome
- AND provider filtering remains in force
