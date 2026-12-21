# Lane feeder

Add a tracker-backed lane feeder that renders briefs, persists attempts and
holds, and fills the durable lane queue with bounded dependency and follow-up
handling.

The pure selection policy and body sanitizer are implemented. Host-side
tracker access, durable state, template rendering, CLI and control surfaces,
and follow-up handling remain to be delivered.

## Why

The durable lane queue needs a shared, testable policy for deciding which open
tracker issues are eligible and how they are ordered. Tracker text also needs a
bounded, terminal-safe path into an agent brief.

## Scope

- Select issues in configured active statuses while excluding unresolved
  blockers, attempted, held, branched, and actively dispatched identities.
- Filter candidates by key prefix, include/exclude labels, and title pattern.
- Sort by configured launch label, priority, and issue recency.
- Bound and sanitize issue body text before prompt construction.
- Persist attempt and hold records; render briefs and insert queue rows safely.
- Support dependency bases, rejected-lane requeue, follow-up passes, and
  bounded queue refill.

## Out of scope

- Changes to tracker account binding or provider pagination outside the feeder
  integration required to read complete blocker relations.
