# Publish an OpenAPI projection of the control API

## Why

The committed control wire schema describes DTOs and route cells, but it is not an OpenAPI document. Client generators need a standard contract with operations, auth schemes, and reusable errors.

## What Changes

- Generate a deterministic OpenAPI 3.1 snapshot from the control route registry and 2020-12 DTO schemas.
- Publish shared `ErrorBody`, bearer token, and WebSocket ticket components.
- Validate the snapshot and type-check a generated TypeScript client in nightly or manually dispatched CI.

## Out of scope

- Replacing `docs/api/control-v1.json` or changing the Rust API schema command.
- Committing generated TypeScript or generating Swift and Kotlin clients.
