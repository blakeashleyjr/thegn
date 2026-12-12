# Provider catalogue: evaluation records

This catalogue records remote execution candidates that have a concrete
provider fit but need evidence before Thegn adopts a provider integration.
Evidence labels distinguish vendor documentation from live verification.

## Jcode Cloud

- **Reviewed:** 2026-12-12; refreshes the evidence date in THE-2314's brief.
- **Candidate use:** harness-linked hosted agent VM sessions.
- **Decision:** **Defer** a native Thegn sandbox provider. Retain Jcode as a
  possible harness integration if Thegn adopts Jcode as an agent harness.
- **Supported use found:** Jcode advertises Jcode Cloud for cloud sessions and
  cloud agent VMs. Its plan page says subscriptions include 50 machine-hours
  each month per $10 of plan value. The Jcode mobile app documents two
  harness-linked cloud workflows: it can wake the account's cloud machine and
  inspect saved state over authenticated, host-key-pinned SSH; it can also
  continue a synced local conversation in a new cloud session. Continuation
  carries over synced visible conversation text only, not files, running
  processes, tools, hidden reasoning, or provider credentials. These are
  concrete app-mediated workflows, not an independently addressable VM
  service.
- **Lifecycle and access:** the mobile app's SSH inspection is a fixed,
  read-only operation, and conversation continuation uses Jcode's account API
  to transfer visible text into a new cloud session. Neither guide documents
  an independently supported third-party contract to lease or address a VM,
  execute arbitrary workloads, or release/tear it down. The current Jcode SDK
  documents local instance launch and session lifecycle; its remote connection
  mode attaches to a user-started Jcode daemon. It does not document leasing
  Jcode Cloud VMs. The mobile guides describe authentication within the Jcode
  app/account workflow, not credentials or an API contract for an independent
  client.
- **Billing:** current pricing lists $10/month, $40 of monthly inference
  credit, and 50 Jcode Cloud machine-hours; every additional $10 of plan
  corresponds to 50 more machine-hours. This differs from the $20 inference
  credit in the initial issue brief. The page documents an adjustable extra
  usage limit for inference, not cloud compute. It gives no standalone
  marginal sandbox-hour price, cloud overage control, or post-quota billing
  rule. A supported third-party overage billing contract is still absent.
- **Evidence and limits:** `vendor docs` only; no account, VM, API, or live
  lifecycle verification was performed. Reviewed sources: [Jcode pricing](https://jcode.sh/pricing),
  [Jcode docs](https://jcode.sh/docs), [Jcode SDK](https://jcode.sh/sdk),
  [Jcode product page](https://jcode.sh/), [Jcode mobile cloud machine guide](https://github.com/1jehuang/jcode-mobile/blob/main/docs/CLOUD_MACHINE.md#inspect-saved-state),
  and [Jcode mobile synced continuation guide](https://github.com/1jehuang/jcode-mobile/blob/main/docs/SYNCED_CONTINUATION.md#continue-a-synced-local-session-in-cloud).
  Pricing and product details can change; recheck before reconsidering.
- **Revisit when:** Jcode publishes a supported external API or provider
  integration that documents independent VM leasing and addressing, arbitrary
  execution, teardown, authentication, and billing after included
  machine-hours. A harness-specific integration can be evaluated separately
  if Jcode becomes a supported Thegn harness.
