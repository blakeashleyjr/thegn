# Existing scoped control origin

Linear: THE-2541 (Client API & Remote Access).

## Why

The control client already accepts an explicit address and bearer token, but
the compositor's daemon-backed panes and attach-on-open probes still discover
or start the local daemon. That splits a selected remote origin across client
operations.

## What changes

- Bind daemon-backed pane and attach operations to the existing
  `THEGN_CONTROL_ADDR` and `THEGN_CONTROL_TOKEN` pair when both are non-empty.
- Do not discover or start a local daemon when the scoped peer is selected.
- Preserve the default local daemon route when no complete pair is present.
- Keep the credential in compositor memory, outside child pane arguments,
  environment, and logs.
