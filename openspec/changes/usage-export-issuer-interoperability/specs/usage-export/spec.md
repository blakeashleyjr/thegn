## ADDED Requirements

### Requirement: Usage export is versioned, local-first and content-free

Usage export SHALL use an explicitly versioned event containing stable event
and receipt IDs, issuer, audience, tenant, profile, issue and expiry times,
metadata-only usage counters, and an optional correction reference. The default
tenant SHALL be `local`. Exported events SHALL carry a zero local billed amount
and SHALL NOT contain prompts, responses, credentials, or inferred admin
grants. Unknown fields SHALL be rejected by the v1 event schema.

#### Scenario: A local event is created

- **WHEN** a caller creates a usage event without selecting a tenant
- **THEN** the event uses tenant `local`, has a zero local billed amount, and
  contains no content or admin grant fields

#### Scenario: A receipt is corrected

- **WHEN** a receiver learns corrected usage for an exported receipt
- **THEN** the correction has a new event and receipt ID and points to the
  superseded receipt without rewriting it

### Requirement: Alternate issuers require explicit scoped trust

A receiver SHALL accept an event only when its issuer is explicitly present in
the receiver's trust bundle, the signature verifies, the audience and tenant
match the receiver's expected values, and the event is within its valid
`issued_at_ms` and `expires_at_ms` interval. Trust in one issuer SHALL NOT imply
trust in another issuer, another audience, another tenant, or any administrative
grant.

#### Scenario: Two fixture issuers interoperate

- **WHEN** two fixture issuers sign valid events and both issuer keys are
  explicitly trusted for the receiver
- **THEN** both events pass only for the matching audience, tenant and
  unexpired interval

#### Scenario: A foreign issuer or scope is presented

- **WHEN** an event comes from an untrusted issuer, wrong audience, wrong
  tenant, modified payload or expired interval
- **THEN** verification rejects it and does not infer foreign administrative
  authority

### Requirement: Per-profile sync consent controls export delivery

Sync SHALL be disabled by default and checked before every send. A confirmed
receipt advances the durable checkpoint idempotently. Disabling a profile SHALL
stop new sends immediately while retaining unsent events locally; re-enabling
sync may resume from the last confirmed checkpoint. A duplicate acknowledgement
or correction replay SHALL NOT double-apply a receipt.

#### Scenario: Sync is disabled for a profile

- **WHEN** a profile's sync consent is disabled with queued events
- **THEN** no event is sent and queued events remain local for possible later
  resumption

#### Scenario: Export resumes and a receipt is corrected

- **WHEN** sync resumes after a confirmed checkpoint and a receipt correction
  is replayed
- **THEN** export continues after the checkpoint and the correction is
  appended once under its new event ID

### Requirement: Optional cloud model routing uses the provider seam

Any future `thegn-cloud` model lane SHALL use the existing model provider seam
and explicit profile configuration. It SHALL be unavailable and make no
hosted calls by default. Local and configured BYOK lanes SHALL remain usable
without an account, sync consent, cloud issuer or hosted control plane.
Account service, pricing and payments require a separate product decision.

#### Scenario: A clean local-only installation starts

- **WHEN** the model proxy is disabled or uses only local/BYOK providers
- **THEN** startup makes no hosted calls and local capabilities do not depend
  on account or usage-export services
