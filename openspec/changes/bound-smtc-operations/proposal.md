# Bound Windows SMTC operations

Linear: THE-496

## Why

Windows SMTC calls can wait inside WinRT `.get()` calls after their Rust callers
time out. Replacing unbounded blocking work with an owned bounded worker limits
resource growth, while callbacks must not perform COM operations synchronously.

## What Changes

- Route SMTC COM work through one serialized worker with bounded admission and
  per-operation deadlines.
- Coalesce callback wakeups in a capacity-one channel and perform current-session
  rebinding on the worker after the callback returns.
- Keep binding changes generation-fenced and external COM calls outside the
  binding mutex.
- Complete cancellation, teardown, and native-Windows seam coverage for hung
  operations and callback/rebind races.
