# Extend the control API

Keep the verb catalog, transports, typed DTOs and docs in lockstep.

1. Add the verb and its scope in `thegn-proto`'s control model and capability
   catalog. A verb with a route needs a route registry row, a row in
   `for_each_control_route!` (`crates/thegn-proto/src/control_routes.rs`, which
   generates `API_CALLS`, `ROUTE_TYPES` and the typed client builder), and
   both HTTP and `ControlHandle` projections. CLI-only verbs need an
   explicit `NoRoute` reason.
2. Add request and reply DTOs with tolerant serde behavior. New fields on an
   existing v1 DTO must be optional or have `#[serde(default)]`; new wire
   enums need an unknown-value fallback when the protocol permits it.
3. Add the route documentation and regenerate the schema and generated routes
   table through the control schema workflow. Do not hand-edit generated
   blocks or `docs/api/control-v1.json`. The OpenAPI projection is at
   `docs/api/control/openapi.json`; regenerate it with `THEGN_UPDATE_SNAPSHOTS=1
   cargo nextest run -p thegn-svc --test control_schema`.
4. If the verb mutates state, add its contract row to `test/mutating-verbs.tsv`:
   audit behavior, view topics it pokes, precondition, idempotency, confirm
   field and long-running behavior. Use `UNKNOWN` only to make an unresolved
   decision fail closed; resolve it before landing.
5. Update `test/error-codes.tsv` only when introducing an accepted error-code
   contract change. Error codes are append-only and every code needs prose in
   `docs/superpowers/specs/control-api.md`.
6. Update `Hello.features` and the feature contract if the GUI gates new
   behavior on an advertised feature string.

**Gates:** the capability/route/route-type/schema tests run in `just test`;
DTO evolution and error-code contracts also run in `just test`. The
daemon-view timer ratchet runs in `just lint`. When changing a gate's pinned
inventory, run the named test or `just ratchet-update` on the coordinator's
box, inspect the generated diff, and keep the allowlist shrink-only.
