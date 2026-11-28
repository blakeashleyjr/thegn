# Prove local bwrap user namespace support

## Why

Finding `bwrap` on `PATH` does not prove that the host permits its required
user namespaces. On Ubuntu 24.04 with the AppArmor restriction enabled, backend
selection currently chooses a binary that then fails every pane.

## What changes

- Probe local bwrap with a bounded namespace-creation run and memoize successful
  proof for the process while refreshing negative answers after 30 seconds.
- Classify common sysctl, AppArmor, setuid, and namespace-denial outcomes.
- Route local backend selection and host bwrap callers through the shared probe.
- Show the AppArmor profile remedy in doctor and document Ubuntu 24.04 behavior.

## Non-goals

- Probing remote bwrap hosts with a second SSH round trip.
- Changing sandbox config or weakening the configured isolation floor.
