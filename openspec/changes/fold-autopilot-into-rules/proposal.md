# Fold autopilot into rules

## Why

`[autopilot]` ran as a separate UI-process supervisor outside the rule budgets
and kill switch. THE-2196 expresses it as an automation rule.

## What Changes

- New config-only action `autopilot.run` (`issue_matched` only, capped at
  `review`; a Lead-authored rule naming it is refused). Its lane claims also
  count against the shared concurrent-lane and daily-spawn budgets.
- An enabled `[autopilot]` repo synthesizes an `autopilot:<repo>` rule.
- Budget refusals leave eligible issues available for a later tracker refresh;
  the configured `max_attempts` bound automatic recovery.
