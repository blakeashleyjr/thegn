## ADDED Requirements

### Requirement: Touch gestures accept only finite coordinates

The shared touch reducer MUST ignore a contact snapshot if any contact
coordinate is not finite. The reducer MUST NOT emit a gesture from that
snapshot or replace its previous valid snapshot.

#### Scenario: A non-finite contact arrives during a held gesture

- **WHEN** a touch snapshot contains a NaN or infinite coordinate
- **THEN** the reducer emits no gesture and retains its previous valid state

### Requirement: Pinch gestures avoid degenerate scales

The shared touch reducer MUST NOT emit a zero or non-finite pinch scale. It
MUST NOT emit a pinch scale when the previous or current contact separation is
at or below its small separation threshold.

#### Scenario: Contacts coincide during a pinch

- **WHEN** two contacts reach zero or near-zero separation
- **THEN** the reducer emits no pinch scale for that frame

#### Scenario: Finite coordinates overflow the distance calculation

- **WHEN** finite coordinates produce an infinite distance and a zero scale
- **THEN** the reducer emits no pinch scale for that frame

### Requirement: Standalone input survives a run ending

The standalone harness MUST return unconsumed terminal events queued when a
run ends or fails to the bounded pending queue for a later run. Events routed
after the harness detaches MUST also be parked for a later run.

#### Scenario: A run exits with queued input

- **WHEN** the event loop exits or tile construction fails while input events
  remain queued
- **THEN** a later standalone run replays those events
