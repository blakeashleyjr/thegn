# system-monitor Specification Delta

## Modified Requirements

### Requirement: Client performance sampling follows UI-owned placement

The UI host SHALL own the client-local performance sampler behind its internal
client capability layer. The layer SHALL resolve `[client.scope].perf_monitor`
using the active host relation supplied by the UI. It SHALL create a sampler
only when visible, unpaused demand selects the client. Existing samplers SHALL
park while hidden or paused. Close or loss of local placement SHALL request
worker stop and retain the handle until the worker exits. Completion SHALL wake
the UI so replacement can start promptly, and the UI SHALL NOT wait for a
running worker. A same-host server selection SHALL preserve the co-resident UI
route, with only one sampler on that host. A remote-only selection on a distinct
host SHALL create no local sampler.

#### Scenario: Hidden or paused client monitor has no initial worker

- **WHEN** the client monitor is hidden or paused before first visible demand
  and placement selects the client
- **THEN** no client performance handle or worker is created
- **AND** first visible, unpaused demand creates one worker

#### Scenario: Replacement waits for retirement

- **WHEN** local placement returns while the previous worker is still retiring
- **THEN** no replacement worker starts until the previous worker exits
- **AND** worker completion wakes the UI to resume visible demand promptly
