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
  each month per $10 of plan value. This establishes a hosted, Jcode-oriented
  session offering, not an independently addressable VM service.
- **Lifecycle and access:** no official documentation reviewed describes a
  non-Jcode client creating a VM, receiving a stable VM identifier or network
  endpoint, executing arbitrary commands on it, or releasing it. The current
  Jcode SDK documents local instance launch and session lifecycle; its remote
  connection mode attaches to a user-started Jcode daemon. It does not document
  leasing Jcode Cloud VMs. No public VM control API or authentication scheme
  for one was found.
- **Billing:** current pricing lists $10/month, $40 of monthly inference
  credit, and 50 Jcode Cloud machine-hours; every additional $10 of plan
  corresponds to 50 more machine-hours. This differs from the $20 inference
  credit in the initial issue brief. The page documents an adjustable extra
  usage limit for inference, not cloud compute. It gives no standalone
  marginal sandbox-hour price, cloud overage control, or post-quota billing
  rule.
- **Evidence and limits:** `vendor docs` only; no account, VM, API, or live
  lifecycle verification was performed. Reviewed sources: [Jcode pricing](https://jcode.sh/pricing),
  [Jcode docs](https://jcode.sh/docs), [Jcode SDK](https://jcode.sh/sdk), and
  [Jcode product page](https://jcode.sh/). Pricing and product details can
  change; recheck before reconsidering.
- **Revisit when:** Jcode publishes a supported external API or provider
  integration that documents create/address/execute/release, authentication,
  and billing after included machine-hours. A harness-specific integration
  can be evaluated separately if Jcode becomes a supported Thegn harness.
