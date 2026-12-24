# Remote TUI: the System tab (RT-40b, THE-3749)

## Why

A terminal UI attached to a remote service (`--connect` / `THEGN_CONNECT`)
draws the System tab from its own machine: the Sandbox section lists this
machine's containers, and the Share, Forward, Hosts, Environments, Logs,
Notifications and Telemetry sections read this machine's database, logs,
supervisors and processes. Nothing on screen says so, and the Sandbox keys
(stop, restart, logs) run the local container engine against names that came
from somewhere else.

## What changes

- A `containers` view topic (`ContainersView`, feature `containers.v1`)
  publishes the service host's container listing: one cheap engine listing per
  build on the blocking pool, re-listed every 5 s only while subscribed,
  thegn-owned rows first, capped at 500 rows. Workspace data, not user-level.
- A remote TUI subscribes to `containers` and draws the Sandbox section from
  it; the local container ticker's listing is not applied. Locally nothing
  changes (the local ticker lists the service host, because it is this
  machine).
- Every System-tab section declares its locality: served from a service topic
  (Sandbox, Usage) or read from the seat. A remote TUI labels every seat
  section `seat` in the accordion.
- A remote TUI refuses the Sandbox section's stop, restart and logs keys until
  container control is served remotely.

## Not in this change

- `shares.{start,stop}` and `forwards.*` verbs: they need the share and
  forward supervisors to run behind the service (RT-36, THE-3715), which has
  not landed. Share and Forward stay labelled `seat`.
- `toolchain.install` and `repo_trust.*` verbs, and remote container control:
  the Environments section stays labelled `seat` and the Sandbox keys stay
  refused for a remote TUI.
