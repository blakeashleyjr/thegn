# command-authority

## ADDED Requirements

### Requirement: One admission for MCP and the native shell

An MCP `run_command` and a stock shell invocation of the same program SHALL normalise to one command spec and
receive the same receipt key, lifetime and route decision. A shell program MUST stay one opaque unit.

#### Scenario: Same pipeline, two doors

- **WHEN** `cd app && cargo test | tee out` arrives through MCP and through the shell boundary
- **THEN** both receipts carry the same key, lifetime and route, and differ only in source

### Requirement: Lifetimes by command kind

A finite command SHALL be admitted with a deadline (default 30 minutes, at most 6 hours). A service SHALL be
admitted with a readiness window (default 2 minutes) and a TTL (default 1 hour, at most 8 hours).
The receipt key MUST include the admitted lifetime and normalized service ports, so requests that produce
different execution lifetimes or expose different ports cannot alias the same receipt.

#### Scenario: Bounded long build

- **WHEN** `cargo build` is requested with a deadline longer than 6 hours
- **THEN** it is admitted as a finite command with a 6 hour deadline

#### Scenario: Short-launch dev server

- **WHEN** `npm run dev` is started as a service with no readiness window or TTL and leasing is available
- **THEN** it is admitted with a 2 minute readiness window and a 1 hour TTL

#### Scenario: Distinct service requests have distinct receipt keys

- **WHEN** the same service command is requested with different ports or lease bounds
- **THEN** the requests receive different receipt keys; equivalent port sets in a different order receive
  the same key

#### Scenario: Unsupported service

- **WHEN** `start_service` is requested and the provider cannot lease a live environment
- **THEN** admission refuses with `unsupported capability` and nothing is spawned

### Requirement: Route hints are preferences

A route hint SHALL NOT cause a refusal. The receipt MUST record the requested route, the actual route and a
reason when they differ.

#### Scenario: Remote hint without a remote worker

- **WHEN** a command hints `remote` and no remote worker is eligible
- **THEN** it is admitted locally and the receipt records the hint and the reason

### Requirement: Unknown submit never duplicates an effect

After a submit with an unknown result the authority MUST look up the original handle before any fallback.
It SHALL adopt a found handle, fall back only when the lookup authoritatively finds nothing, and hold for
reconciliation when the lookup cannot answer.

#### Scenario: Unknown submit with an unanswered lookup

- **WHEN** a submit result is unknown and the lookup of the original handle cannot answer
- **THEN** the authority holds for reconciliation and neither falls back nor resubmits

#### Scenario: Unknown submit with a found handle

- **WHEN** a submit result is unknown and the lookup finds the original handle
- **THEN** the authority adopts that handle and submits nothing
