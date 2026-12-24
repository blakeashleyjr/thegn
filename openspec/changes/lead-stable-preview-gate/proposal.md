# Lead stable preview gate

Linear: THE-4043.

## Why

`thegn lead` was refused on stable before config loaded, so the setup's login pane failed and the
advertised `thegn lead pause|resume|status` kill switch was unusable, while the config clamp kept
`[lead]` when `preview = true`.

## What Changes

One predicate, `thegn_core::channel::lead_enabled(config, channel)`, drives the config clamp and the
sidebar readiness reason. The `lead` verb is no longer channel-refused; `lead login` refuses on the
effective config, and `lead pause|resume|status` run on every channel. Docs drop the
`THEGN_CHANNEL=dev` workaround.
