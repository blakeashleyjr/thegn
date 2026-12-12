# THE-2991 remote launch persistence

## Why

An SSH pane could launch without a persistence tool, even though detaching
would kill it. Doctor also missed named-host SSH environments, and SSH probe
output could be misread from a banner or partial record.

## What Changes

- Refuse SSH pane launch with an actionable warning when neither the selected
  mosh transport nor its SSH fallback can preserve the pane.
- Resolve doctor SSH preflights through the same host binding used by launch.
- Quote the SSH probe command and accept only a complete probe record.
- Keep provider bridge lifecycle behavior documented and covered by fake
  provider tests.

## Impact

- Sandbox requirement: SSH persistence preflight and refusal.
- Issue: THE-2991, Sandbox & Remote 01: Truth and fixes.
