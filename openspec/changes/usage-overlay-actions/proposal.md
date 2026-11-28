# Usage overlay actions and account visibility

Linear: THE-2782

## Why

Live Claude usage currently requires editing config by hand, and test credential
homes make the overlay and badge noisy. The badge also lacks a provider label
when only one provider is visible.

## What Changes

- Add an in-overlay, default-no confirmation before enabling live usage fetch;
  affirmative consent is written through the checked config writer and starts
  an immediate usage refresh.
- Add `[usage] hidden` labels and home paths, defaulting to an empty list, with a
  session-only `t` toggle to reveal hidden accounts in the overlay.
- Exclude hidden accounts from the overlay and statusbar badge, and label a
  single-provider badge with the provider name.

## Impact

- Config, user help, environment overlay ratchet, and Home Manager disposition
  change for the new presentation preference.
- No provider polling or event-loop I/O policy changes; the config write and
  usage gather stay on blocking workers.
