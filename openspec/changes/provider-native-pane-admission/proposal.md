# Provider-native pane admission

## Why

Native provider exec panes do not carry a launch-time attestation for the
selected sandbox's effective policy. A hostname rule can therefore appear in
configuration without being enforced by the sandbox attached to the pane.

## What Changes

- Refuse native provider exec when the effective sandbox has active hostname
  allow/block rules, before provider construction, upload, or credential
  forwarding.
- Keep provider-native pane use available when no unsupported explicit network
  or isolation promise is configured.
- Track provider capability reporting, immutable effective-policy identity,
  and per-provider grants for credential forwarding as remaining work.

## Scope

This is a conservative launch-admission slice for THE-801. It does not claim
that provider policies are attested or that credential grants cover all
passthrough environment variables.
