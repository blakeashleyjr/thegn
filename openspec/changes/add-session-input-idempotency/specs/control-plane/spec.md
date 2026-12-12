# Control Plane

## ADDED Requirements

### Requirement: sessions.input honours an Idempotency-Key

The HTTP `POST /v1/sessions/{s}/input` endpoint SHALL accept an optional `Idempotency-Key` header containing
16 to 64 URL-safe characters (`A-Z`, `a-z`, `0-9`, `_` or `-`). Invalid values MUST return `400`. The daemon
SHALL scope keys to the authenticated pairing, session and key value, retain them in memory for ten minutes,
and cap the cache at 1,000 keys by dropping the oldest. A daemon restart MAY forget all retained keys. Local
Unix peers using implicit administration SHALL share the local pairing key space.

#### Scenario: Same key and body is delivered once

- **WHEN** an HTTP client repeats a successful input request with the same pairing, session, key and decoded bytes
- **THEN** the endpoint returns the original success response without writing the bytes again

#### Scenario: Different body conflicts

- **WHEN** an HTTP client reuses a key for the same pairing and session with different decoded bytes
- **THEN** the endpoint returns `409 Conflict` and performs no additional write

#### Scenario: Concurrent duplicate conflicts

- **WHEN** an HTTP client repeats the same key and body while the first request is still in progress
- **THEN** the endpoint returns `409 Conflict` and performs no additional write

#### Scenario: No key preserves existing behavior

- **WHEN** an HTTP client sends input without `Idempotency-Key`
- **THEN** the endpoint follows the existing input behavior and sends every request

#### Scenario: Cache is bounded

- **WHEN** more than 1,000 distinct input keys are remembered
- **THEN** the oldest retained key is dropped

#### Scenario: Keys are scoped to a pairing

- **WHEN** two pairings use the same session and key with the same input bytes
- **THEN** each pairing's request is processed independently

#### Scenario: Invalid key is rejected

- **WHEN** an HTTP client supplies a key shorter than 16 characters, longer than 64 characters, or containing
  a character outside the URL-safe set
- **THEN** the endpoint returns `400 Bad Request` without writing input
