# Slack Socket Mode intake adapter

## Why

THE-2734-S1 adds Slack as an event source while keeping the existing polling
inbox independent. Socket Mode avoids a public event endpoint, and explicit
workspace admission plus secret references keep the integration opt-in.

## What Changes

- Add `[inbox.slack_socket]`, disabled by default, with a SecretRef app token,
  bot identity and required workspace allowlist when enabled.
- Open Slack Socket Mode through `apps.connections.open`, accept only secure
  Slack websocket hosts, acknowledge envelopes and normalize allowed mentions
  and thread replies into structured events.
- Suppress bot echoes and repeated Slack event deliveries across reconnects.
- Keep run creation and outbound thread replies outside this adapter.
