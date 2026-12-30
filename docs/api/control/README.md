# OpenAPI schema

`oas-3.1.schema.json` is vendored from <https://spec.openapis.org/oas/3.1/schema/2022-10-07> (2022-10-07).
Refresh it with `curl -fsSL https://spec.openapis.org/oas/3.1/schema/2022-10-07 -o docs/api/control/oas-3.1.schema.json`.

`openapi.json` is generated from the control route registry and wire DTOs. Regenerate it with `THEGN_UPDATE_SNAPSHOTS=1 cargo nextest run -p thegn-svc --test control_schema`.
