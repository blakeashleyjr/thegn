## ADDED Requirements

### Requirement: Device attach is fenced to the device's worktrees and panes

A device policy MAY list the `sessions.attach` capability; the default phone
policy SHALL NOT. For a device credential, HTTP SHALL resolve the target
session's facts before the WebSocket upgrade and SHALL refuse the attach with
403 and an audit record with outcome `device_policy` when the session has no
worktree or its worktree is not one of the device's worktrees. An interactive
device attach SHALL also be refused when the target is not an agent pane and
the policy limits input to agent panes. An observer device attach SHALL follow
the `sessions.snapshot` rule and need no agent pane.

Every upstream frame on a device attach SHALL count against a per-stream rate
budget, and input bytes SHALL be held to the policy's `max_input_bytes`. A
frame that breaks either limit SHALL close the stream with a policy close
frame before its bytes reach the pane. A device attach SHALL resize the pane
only while it is the only attached client: joining a pane other clients hold
SHALL keep the pane's size, and a resize sent while others are attached SHALL
get a `no_scope` error frame without resizing. Revoking the device's pairing
SHALL close its attach stream.

#### Scenario: Device attach outside its worktrees is refused before the upgrade

- **WHEN** a device with `sessions.attach` attaches to a session outside its
  worktrees, interactively or as an observer
- **THEN** HTTP returns 403 before the upgrade and the daemon sees no attach

#### Scenario: Device interactive attach to a shell is refused

- **WHEN** a device whose policy limits input to agent panes attaches
  interactively to a shell pane in one of its worktrees
- **THEN** HTTP returns 403, while an observer attach to the same pane succeeds

#### Scenario: Device attach input over the cap closes the stream

- **WHEN** a device attach sends an input frame larger than its policy's cap
- **THEN** the stream closes with a policy close frame and the input is not sent

#### Scenario: Device attach does not resize a shared pane

- **WHEN** a device attaches to a pane other clients are attached to and sends
  a resize
- **THEN** the attach keeps the pane's size, the resize is refused with a
  `no_scope` error frame, and the pane is resized once the device is alone
