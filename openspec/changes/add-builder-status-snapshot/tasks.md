# Tasks — builder status snapshot (first slice)

## 1. Probe

- [x] 1.1 `HEADROOM_SCRIPT` emits `RUNNING=` and `QUEUED=` from the job
      runner's queue files and run markers.
- [x] 1.2 `host_probe::parse_job_counts` requires both keys.
- [x] 1.3 Contract test: the script reads the runner's state dir and its
      output parses as headroom plus job counts.
- [x] 1.4 `HostRunner::probe_builder_sample` returns the complete sample from
      one bounded headroom-script exec; SSH reaches it through the existing
      ControlMaster.

## 2. State machine and snapshot

- [x] 2.1 `builder_status::state_at`: unknown, up, stale (> 15 s), down (> 60 s).
- [x] 2.2 `BuilderTrack`: record a successful poll; heartbeat age on the
      observer's monotonic clock.
- [x] 2.3 `BuilderSnapshot` JSON, schema version 1.

## 3. Verification

- [x] 3.1 Threshold boundaries, unknown-to-up, recovery from down, and
      clock-backwards saturation.
- [x] 3.2 Exact JSON for a never-polled builder; down row keeps the last sample.
- [x] 3.3 Job-count parser cases and the script contract test.

## 4. Follow-ups

- [ ] 4.1 Schedule recurring polls for each ssh builder on a background task;
      keep one `BuilderTrack` per ssh env in the daemon and call
      `probe_builder_sample` through its ControlMaster.
- [x] 4.2 Expose one-shot status/list/admit through the `thegn builder` CLI.
- [ ] 4.3 Surface stale and down in the UI.
- [ ] 4.4 Decide whether to add the builder's own timestamp as a cross-check
      on the heartbeat (the current design uses the observer's clock only).
- [x] 4.5 Add per-target builder image lifecycle records, derived drift states
      and generation-checked bake completion/failure transitions.

## 5. Doctor status projection (THE-2759)

- [x] 5.1 Report configured hosts' reachability, saved heartbeat, headroom,
      effective image and saved provisioning checkpoint in doctor text and JSON.
- [x] 5.2 Document SSH host setup, provisioning and the current limits of SSH
      builder job policy in the builders help page.
