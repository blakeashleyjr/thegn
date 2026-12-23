# Halt records abandoned lanes

Linear: THE-4052.

## Why

`thegn lead pause` killed automation and Lead-opened sessions while their roster rows were still
active. The exit observer then parked each row `waiting_human`, so after a resume every issue was
still taken. Nothing could restart the lanes, and a headless Lead turn ran on to its own timeout.

## What Changes

- `automations.halt` abandons the active rows of every session it is about to kill, before the kill,
  with a fixed note that marks the row resumable. It also cancels a running headless Lead turn.
- `thegn lead resume --relaunch` revives marked rows through the transport retry's launch path:
  exact resume by native session id, else a cold start of the stage.
- A headless Lead turn re-checks the pause flag before it starts and watches it while it runs, so a
  turn in the UI process stops too.

## Decisions

- The marker is the row's newest note, not a new status or column. Any later note spends it.
- The status transition table is unchanged. One fenced database call is the only way from
  `abandoned` back to an active status.
- Only active rows dispatched after the halt block a revival. Chunk siblings of one issue ran side
  by side before the halt and are all restored.
- A failed relaunch puts the row back as halted instead of parking it, so the issue stays free and
  the command can be repeated.
- `automations.pause`, which a Lead may call, gains no argument.

## Impact

Specs: cli. Code: `db_dispatch.rs`, `daemon/lead_caps/{halt,automations_pause}.rs`,
`daemon/pipeline_retry.rs`, `lead/wake.rs`, `cmd/lead.rs`.
