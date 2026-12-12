# Evaluation: Jcode Cloud

## Decision

Defer a native Thegn sandbox provider. Keep a harness-linked Jcode Cloud
session integration as a possible future use case if Jcode is adopted as a
Thegn harness. Reopen native provider evaluation when Jcode documents a
supported external lifecycle and billing contract.

## Evidence reviewed on 2026-12-12

- The [official pricing page](https://jcode.sh/pricing) advertises Jcode Cloud
  for cloud sessions. A $10 monthly plan currently includes 50 cloud
  machine-hours and $40 of monthly inference credit; hours scale by 50 for
  each additional $10 of plan value. This supersedes the issue brief's $20
  inference-credit figure.
- The pricing page explains an extra usage limit for inference after included
  credit, but not for cloud machine-hours. It does not publish a marginal
  compute-hour price or state how cloud use is billed after included hours.
- The [official Jcode docs](https://jcode.sh/docs) document provider login,
  local daemon operation, and connecting to a daemon over SSH. The [SDK
  reference](https://jcode.sh/sdk) documents local instance launch and session
  management; its remote mode attaches to a running Jcode daemon. Neither
  documents an external API for leasing Jcode Cloud VMs.
- The [Jcode product page](https://jcode.sh/) establishes that the product is
  an agent harness and links to the cloud plan. The VM access, endpoint,
  execution and release contracts were not described in the official pages
  reviewed.

## Evaluation against provider requirements

| Requirement | Finding |
| --- | --- |
| Create a VM without Jcode | No documented supported method found. |
| Address the VM independently | No public VM identifier or connection endpoint contract found. |
| Execute arbitrary workload through Thegn | No external execution API documented; cloud sessions are presented as a Jcode product feature. |
| Release the VM | No external teardown operation or lifecycle contract documented. |
| Authenticate a non-Jcode client | No VM-control credential or authentication flow documented. Account sign-in on the pricing page does not establish API authentication. |
| Pay beyond included cloud hours | No cloud overage rule, hard limit, or marginal machine-hour price documented. |

## Limits and confidence

This is a vendor-documentation review, not a live account or VM test. Absence
from the reviewed public docs does not prove a private or unpublished API does
not exist. The documented plan supports evaluating Jcode as a harness-linked
cloud-session experience, but the exact move/sync/teardown workflow was not
verified. Do not implement an adapter against an inferred or private API.

The provider-specific record and revisit trigger are in
[`docs/audits/provider-catalogue.md`](../../../docs/audits/provider-catalogue.md).
