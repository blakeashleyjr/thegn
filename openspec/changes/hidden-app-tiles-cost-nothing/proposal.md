# Hidden app tiles cost nothing

## Why

Running app tiles remain alive when another tab is selected. Their hidden state
must not add host-loop work or idle wakeups.

## What Changes

- Pump plugin app tiles only while their tab is visible.
- Exclude hidden plugin app request timeouts from the host poll deadline.
- Gate Observe change hooks by the owning app tab's visibility.

## Impact

- Crates: thegn-host.
- Linear: THE-3058.
