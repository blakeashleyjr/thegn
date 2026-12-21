# Add cloud workers

Linear: THE-2874 (THE-2873, THE-2877)

## Why

Agent-only cloud providers run work remotely but do not expose a shell, PTY,
SSH connection, or port-forward target. Treating them as ordinary provider
sandboxes would route shell commands to an invalid transport or accidentally
run them on the host.

## What changes

- Add a substrate-free worker contract to `thegn-core`: capabilities, billing
  class, lifecycle states and legal transitions, events, worker specs, result
  artifacts, and typed stable errors.
- Add `Placement::AgentOnly { provider }` with a shared refusal message for
  every shell, PTY, SSH, and port operation.
- Add worker routing and spend/headroom limits under `[workers]`; metered
  routing is disabled by default.
- Keep cloud workers behind the experimental `Feature::CloudWorkers` gate
  until the Claude Cloud adapter is integrated and two live runs on different
  days pass on the owner's account. Stable builds hide agent-only kinds using
  the standard channel message until that proof is recorded.
- Specify provider routing, worker lifecycle, durable recovery, roster
  projection, diagnostics, and capability behavior. Provider integrations and
  provider kind additions remain separate issues.
- Codex Cloud and OpenAI Agents are agent-only kinds (THE-2887); provider I/O
  adapters remain separate issues.

## Impact

The AI-free workspace shell remains usable without a provider or model. Core
owns only pure policy and data types; provider I/O stays outside the event loop
and outside `thegn-core`. The runtime adds additive SQLite ledger and event
tables; blocking database work stays on the blocking pool.

## OpenSpec

- `sandbox`: agent-only placements refuse shell-dependent operations with one
  typed message.
- `capability-catalog`: worker spawn/status/cancel/results are explicit,
  capability-gated operations.
- `diagnostics`: worker state transitions and stable error codes are
  inspectable without exposing provider credentials.
