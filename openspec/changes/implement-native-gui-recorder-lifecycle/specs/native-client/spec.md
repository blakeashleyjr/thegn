## ADDED Requirements

### Requirement: Native recorder action has a visible, playable lifecycle

The native `toggle-recorder` action SHALL record the composed UI frame stream as
an asciicast v2 file. Starting SHALL create a new file without overwriting an
earlier recording. Stopping SHALL flush and finalize the file before showing a
success status with its path. Start, frame-write and finalization failures
SHALL be shown to the user and MUST NOT be reported as success.

#### Scenario: Start and finalize from the native action

- **WHEN** the user starts recording, renders a frame and stops recording
- **THEN** the action finalizes a playable asciicast containing the rendered
  frame and reports the saved path

#### Scenario: Recorder start fails

- **WHEN** the recordings directory cannot be opened for a new cast
- **THEN** the action shows the start failure and does not claim that recording
  began

#### Scenario: Frame write fails

- **WHEN** a composed frame cannot be written
- **THEN** recording stops and the UI reports the failure and whether a partial
  cast was removed

#### Scenario: Repeat start and stop

- **WHEN** the user starts and stops recording twice
- **THEN** both casts are finalized, each contains only its own frames, and the
  second start does not truncate the first cast
