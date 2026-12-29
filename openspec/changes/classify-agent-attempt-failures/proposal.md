# Classify agent attempt failures by harness

Linear: THE-2833

## Why

Agent attempts can stop because of provider limits, expired credentials, missing
models, transport problems, engine deadlines, tool failure storms, context
limits, or crashes. A bounded, evidence-based classification gives retry and
failover policy a reason to act while leaving worker-controlled screen text
insufficient to authorize daemon retries.

## What Changes

- Decode supported harness failure events and prefer terminal limit evidence
  over earlier transport records.
- Request machine-readable output from headless Codex, Claude, and Pi launches.
- Keep attempt timeout and process/session evidence distinct from text
  signatures, and fail closed when process status is unknown.
- Retain existing quota retry behavior through the shared classifier.
- Track the remaining integration and fixture requirements in this active
  change; Rust tests were added but not run in the constrained lane.

## Out of scope

- Capturing real provider failures without access to the Mac capture lanes.
- Authorizing daemon retries from worker-controlled terminal output.
