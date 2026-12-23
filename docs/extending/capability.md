# Add a host capability (control API / MCP tool / plugin host verb)

Every external door projects `thegn_core::capability::CATALOG`
(`openspec/specs/capability-catalog`).

1. **Verb**: add a `Verb` variant in `crates/thegn-core/src/control.rs`, its
   scope in `required_scope`, and the variant in `Verb::ALL`.
2. **Catalog row** in `crates/thegn-core/src/capability.rs`: stable
   `<domain>.<action>` id, the verb, a one-line summary, and the surfaces it
   belongs on (`SurfaceSet::ALL`, `OPERATOR` for admin, `STREAMING` for
   attach-style feeds).
3. **`ControlApi` method** (`crates/thegn-svc/src/control/mod.rs`; default to
   `Unimplemented` if transport-only impls can't serve it) and its
   `DaemonService` implementation (off the render loop — DB on
   `spawn_blocking`).
4. **Surfaces**: an HTTP route in `control/routes.rs` (the router is built
   from the table) **plus its row in the shared route table**
   (`for_each_control_route!` in `crates/thegn-proto/src/control_routes.rs`:
   builder name, path parameters, method, `cap`, path, request and reply).
   That one row generates `API_CALLS`, the daemon's `ROUTE_TYPES` and the typed
   `thegn_client::api` builder. `api_calls_mirror_routes` fails without it; with
   it, `thegn api call` and the CLI surface (`cli_control_caps()` derives from
   the table) work with zero client code. Then add the MCP tool
   - `MCP_STATE_CAPS`. **Plugins need no per-verb code** — a non-streaming row
     listing `Surface::Plugin` is dispatched generically off the `API_CALLS`
     spine (`plugin_host_call_caps()` is derived from the catalog). Anything you
     do not implement yet is a `SURFACE_GAPS` entry with a reason **and a
     matching `<id>\t<surface>\t<reason>` line in
     `test/surface-gaps-ratchet.txt`** (`just ratchet-update` regenerates the
     file, reason column included, from the table) — that allowlist is
     shrink-only (`ratchet_pins_surface_gaps`): adding an excuse fails until the
     file grows a line, burning one means deleting its line, and an empty table
     is pinned empty. Every gap also needs a row in `GAP_DISPOSITIONS` (a typed
     `GapDisposition`: `Deferred { review }` names the issue that owns it), and
     `just ratchet-update` regenerates docs/api/surface-gaps.md;
     `gap_dispositions_cover_every_gap_exactly` and
     `surface_gaps_doc_matches_the_table` fail otherwise. A surface a
     capability is _deliberately never_ exposed on (e.g. admin verbs off
     MCP/plugin) is expressed by narrowing the row's surface set, never by an
     excuse. A routed-but-inert row marks itself with `stub: Some(reason)` so
     `thegn api coverage` counts it apart.
5. **Wire schema**: new wire types derive `schemars::JsonSchema`, join
   `tests/control_schema.rs`'s list, and the snapshot is regenerated
   (`THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-svc --test
control_schema`). Changes are additive within `/v1` unless an accepted
   compatibility decision removes an operation that never had a success path.
6. **Scope test** in `control/tests.rs`: under-scoped calls are rejected
   before the API runs.
7. **Docs**: the route table in `docs/superpowers/specs/control-api.md`.
8. **GUI action routing**: when a GUI `UiAction` changes daemon state, map it
   through a typed `NetCmd`/`thegn-client` operation backed by a capability
   catalog route. Keep `test/action-routes.tsv` in 1:1 correspondence with the
   action specs. **Every routed row has a typed `thegn-client` entry point**,
   whether or not the GUI calls it: the shared route table generates it, and
   `every_routed_capability_has_exactly_one_typed_builder` compares the set with
   the daemon's. Put the request and reply DTOs in `thegn-proto` so the builder
   can name them. `typed_request_and_reply_types_match_route_types` pins the few
   that are still untyped, and that list only shrinks. The GUI source ratchet
   rejects `/v1/` URL literals outside tests.

**Gates:** `every_verb_has_exactly_one_row`, `admin_caps_never_reach_mcp_or_plugin`,
`gaps_are_real_and_unique`, the four per-surface `coverage_problems`
tests (missing route, stale gap, unknown id all fail),
`api_calls_mirror_routes`, and the `control_schema` snapshot.
