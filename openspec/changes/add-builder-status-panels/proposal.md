# Builder status in the Hosts and Environments panels

Linear: THE-2758

## Why

A builder's live state (headroom, heartbeat, running work, image state) is
only visible by opening the cursor host's detail block or the CLI. Operators
need the same facts at a glance wherever they look at a builder.

## What Changes

- Each `[host.*]` snapshot carries the latest headroom sample as one line
  (CPUs, load, free and total memory, free disk, running containers), the
  sample's time, and the last leader heartbeat time.
- The System ▸ Hosts cursor detail shows image with its durable state, the
  headroom sample with its age, and the heartbeat age. Rows without a sample
  or heartbeat are omitted.
- Render tests cover the half-width and full-width panel layouts.

## Not in this change

- Down and recovered notifications (needs a transition record per host).
- Status-bar builder summary and System ▸ Environments builder rows.
- Per-builder SSH job queue depth (the admission queue is not persisted;
  running containers stand in for jobs).
