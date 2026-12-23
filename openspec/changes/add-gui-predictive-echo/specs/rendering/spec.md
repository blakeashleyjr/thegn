## ADDED Requirements

### Requirement: The graphical client predicts printable input on eligible remote panes

The graphical client SHALL predict printable input on remote panes under the
same latency, echo-confirmation, alternate-screen, and application-mode gates as
the TUI. Predicted cells SHALL be dimmed and SHALL clear when the matching
authoritative server echo arrives.

#### Scenario: Delayed echo shows dimmed predictions that clear on echo

- **WHEN** a pane has a confirmed prompt row and its measured round-trip exceeds
  the prediction threshold
- **AND** the user types printable input while the server echo is delayed
- **THEN** the graphical client shows the predicted cells dimmed at the cursor
- **AND** the predictions clear when the server echo arrives

#### Scenario: No-echo prompt never predicts

- **WHEN** a prompt does not echo input and has not confirmed a prior key by
  advancing the cursor with matching text
- **THEN** the graphical client does not show predicted cells
