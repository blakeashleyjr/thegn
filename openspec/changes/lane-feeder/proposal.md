# Lane feeder

Add deterministic, substrate-free lane candidate selection and safe tracker
body handling as the foundation for feeding the durable lane queue.

The initial delivery is the pure selection policy. Host-side tracker access,
queue writes, holds, templates, CLI operations, and follow-up passes remain
subsequent slices.

## Why

The durable lane queue needs a shared, testable policy for deciding which open
tracker issues are eligible and how they are ordered. Tracker text also needs a
bounded, terminal-safe path into an agent brief.

## Scope

- Select active, unblocked issues while excluding attempted, held, branched,
  and actively dispatched issue identities.
- Filter candidates by key prefix and configured include/exclude labels.
- Sort by launch label, tracker priority, and newest update.
- Bound and sanitize issue body text before prompt construction.

## Out of scope

- Tracker provider calls and pagination.
- Durable hold and attempt records.
- Brief templates, `fleet lanes feed`, and dry-run output.
- Dependency bases, reviewer findings, and follow-up passes.
