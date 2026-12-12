# Builder status snapshot (stale and down states)

## Why

The SSH job runner sends heavy recipes to a remote builder, but nothing says
whether that builder is answering, how loaded it is, or how many jobs wait in
its queue. A builder that stops responding looks the same as an idle one until
a job times out. The owner needs one honest view of each builder, computed the
same way everywhere.

## What changes

- Add `thegn_core::builder_status`: pure state rules plus a synchronous SQLite
  adapter for builder-image records. Storage calls run outside the host event
  loop. A builder is
  `unknown` until a poll succeeds, `up` while its last successful poll is at
  most 15 s old, `stale` after 15 s and `down` after 60 s (both strictly
  greater than). It reads no clock itself and does no I/O.
- Heartbeat age is the observer's monotonic time since the last successful
  poll. The builder's own wall clock is never compared, so builder clock skew
  cannot fake freshness.
- Add `BuilderSnapshot`, JSON schema version 1, one row per builder with the
  state, heartbeat age, and the last headroom sample and job counts.
- Track builder image lifecycle per builder, workspace and platform. Keep the
  last successful key separate from active and failed bake attempts, and derive
  drift state from the desired image key. Persist keys and attempt identities
  in a process-shared store so separate handles observe the same lifecycle;
  completions and failures apply only to the still-active attempt.
- Extend the existing headroom probe script (already run over the ControlMaster
  for every reachable host) to emit `RUNNING=` and `QUEUED=` from the SSH job
  runner's queue files. `thegn_core::host_probe::parse_job_counts` requires
  both keys.

## Not in this change

Scheduling the polls, keeping the tracks in the daemon, and surfacing the
snapshot in the CLI, doctor or UI. Those are follow-ups; this change supplies
the state machine, the probe contract and the schema they will use.

## Impact

- New module `thegn-core::builder_status`; `host_probe` gains `JobCounts` and
  `parse_job_counts`.
- `HEADROOM_SCRIPT` gains a job-queue section. `parse_headroom` ignores the
  new keys, so existing callers are unaffected.
- No config keys, no CLI, no help page changes.
