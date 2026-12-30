## ADDED Requirements

### Requirement: The control API publishes an OpenAPI projection

The control API SHALL publish an OpenAPI 3.1 projection at `docs/api/control/openapi.json`. The projection SHALL be generated from the route registry and registered wire DTOs, expose a shared `ErrorBody` response component and `bearerAuth` and `wsTicket` security schemes, and be snapshot-tested. Nightly CI SHALL validate the document against the vendored OpenAPI 3.1 meta-schema and generate and type-check a TypeScript client.

HTTP query parameters SHALL be projected from the registered query DTO properties. WebSocket client message DTOs SHALL be exposed as `x-thegn-client-message` extensions and SHALL NOT be projected as query parameters. A query-string route with a missing or unusable registered schema SHALL fail projection.

#### Scenario: Route or DTO drift updates the projection

- **WHEN** a control route or registered wire DTO changes
- **THEN** the OpenAPI snapshot test reports drift until the generated projection is refreshed

#### Scenario: Nightly validates a generated client

- **WHEN** the nightly API client CI job runs
- **THEN** it validates the OpenAPI document and type-checks a generated TypeScript client

#### Scenario: WebSocket message is not a query parameter

- **WHEN** a WebSocket route has a registered client message DTO
- **THEN** the operation exposes its schema through `x-thegn-client-message` without adding a query parameter for that DTO

#### Scenario: Query DTO properties become parameters

- **WHEN** an HTTP query route has a registered DTO schema
- **THEN** each DTO property is emitted as a query parameter and a missing schema fails projection
