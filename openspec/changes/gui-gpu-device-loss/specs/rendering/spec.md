## ADDED Requirements

### Requirement: GUI recovers from GPU device loss

The GUI SHALL record uncaptured wgpu errors without aborting the process.
When wgpu reports device loss, the desktop GUI SHALL recreate the device,
surface, and GPU resources on the existing window and redraw the scene. The
browser GUI SHALL tell the user to reload the page. When repeated present
failures stall drawing, the GUI SHALL show a one-time notice that explains how
to retry.

#### Scenario: A lost device rebuilds the renderer on the same window

- **WHEN** wgpu reports that the desktop GPU device was lost
- **THEN** the GUI recreates its GPU resources on the existing window and
  resumes drawing without requiring an application restart

#### Scenario: An uncaptured wgpu error is logged and does not abort

- **WHEN** wgpu reports an uncaptured validation or internal error
- **THEN** the GUI logs the error and continues running

#### Scenario: A present stall shows a notice

- **WHEN** repeated present failures exceed the retry limit
- **THEN** the GUI shows one notice explaining that drawing stopped and that
  moving, resizing, or refocusing the window retries it
