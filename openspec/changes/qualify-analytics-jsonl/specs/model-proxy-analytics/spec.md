# Model proxy analytics export

## Requirement: Versioned metadata JSONL contract

The core SHALL provide a versioned JSONL usage row containing the canonical
request ID, event time, protocol, route, authorized attribution labels, model
and backend, token counters, cost and provenance, receipt quality, outcome,
error classification, duration, and time to first byte. The row MUST NOT
contain prompt, message, tool argument, or response content. Unknown cost MUST
be null and MUST NOT be represented as zero. Failed/incomplete requests MUST
remain distinguishable from complete receipts.

The serializer MUST be pure: it MUST NOT open network connections, enable a
sink, read the database, or authorize a scope. It MUST take the canonical
persisted request ID from the loaded receipt and reject an unpersisted row.
Callers MUST enforce authorization and scope before serialization.

#### Scenario: Unknown receipt stays unknown

- **WHEN** a metadata receipt has unknown cost provenance
- **THEN** JSONL emits `cost_usd: null` and `receipt_status: "unknown"`

#### Scenario: Incomplete request stays distinguishable

- **WHEN** a metadata receipt has an all-failed outcome
- **THEN** JSONL emits `receipt_status: "partial"`

#### Scenario: Redacted row round trips

- **WHEN** a caller serializes and parses a version 1 metadata row
- **THEN** the schema version, canonical ID, counters, and cost provenance
  remain available without content fields
