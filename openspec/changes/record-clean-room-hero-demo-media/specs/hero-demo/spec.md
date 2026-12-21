# Hero demo capture and export

## Requirements

### Requirement: Capture a synthetic core-loop session

The opt-in capture workflow SHALL record a pinned public repository in a
throwaway environment and show repository open, worktree tabs, split panes,
sandboxed agent launch, diff review, and merge through the local queue.

#### Scenario: The agent change is available for review

- **WHEN** the capture script selects the configured demo agent
- **THEN** the agent SHALL commit its README change before the review shot
- **AND** the workflow SHALL enqueue the changed worktree and run Integrate
- **AND** the workflow SHALL verify that `main` contains the agent change before
  saving the merge shot

### Requirement: Keep capture state private and bounded

Capture commands SHALL use a throwaway HOME, XDG roots, Git configuration, and
private Muse socket without inheriting caller configuration or credentials.
Fixture files required by a worktree sandbox SHALL be available inside its
mounted repository. Custom pause and snapshot fields SHALL be validated before
they are used.

#### Scenario: Capture is interrupted

- **WHEN** the capture process exits after opening Muse
- **THEN** it SHALL save a trace while the session is open, close the session,
  stop the private Muse server, stop the thegn daemon, and then remove runtime
  state

### Requirement: Export the recorded hero take

The renderer SHALL produce a 15–20 second MP4, WebM, and compressed GIF with
captions, key labels, eased camera movement, highlights, and cursor emphasis
aligned to the visible actions in a real recorded take.

#### Scenario: Evidence is reviewed for delivery

- **WHEN** the hero capture is accepted for delivery
- **THEN** the MP4, WebM, and GIF SHALL be linked from the issue handoff
- **AND** the timeline cues SHALL be checked against the recorded frames
