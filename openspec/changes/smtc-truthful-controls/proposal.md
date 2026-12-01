# Truthful Windows SMTC controls

Linear: THE-495

## Why

The Windows SMTC adapter must preserve player refusals and unknown state rather
than reporting success or issuing controls from fabricated timeline values.

## What Changes

- Rejected SMTC `Try*Async` operations remain errors; unsupported volume and
  playlist operations return `Unsupported`.
- Relative seek requires a valid observed position, validates any known end,
  clamps backward underflow, and rejects values outside WinRT's signed tick
  range or forward overflow.
- Manager, session, and subscription failures remain visible, and session
  capabilities default disabled when a control flag cannot be read.

## Follow-up

Deterministic native-Windows tests with a controllable SMTC session seam remain
necessary to exercise every WinRT operation and registration failure. The
Mac build bridge cannot provide native-Windows execution evidence.
