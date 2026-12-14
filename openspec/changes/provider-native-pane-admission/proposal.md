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
- Keep doctor and isolation-floor reporting explicit about provider trust.
  Doctor defaults to `provider-managed (unverified)` without launch evidence;
  the visible native pane label shows verified or unverified trust from the
  launch admission result. Provider capability reporting remains open. Native
  pane credential forwarding is separately granted by trusted provider account
  and category.

## Scope

This is a conservative launch-admission slice for THE-801. It does not claim
that provider policies are attested. Credential grants cover the native pane
payload categories described by the sandbox requirement.
