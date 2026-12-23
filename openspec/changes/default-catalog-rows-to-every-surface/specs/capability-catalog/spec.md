## ADDED Requirements

### Requirement: Catalog rows default to every surface

A catalog row SHALL reach every surface unless it states why not. A row that
claims fewer than all of the declarable surfaces (`Http`, `Grpc`, `Cli`,
`Mcp`) MUST carry a non-empty `restricted_because` reason, and a row that
claims all of them MUST NOT carry one. The `Plugin` surface SHALL NOT be
declared per row: a row is plugin-reachable when it has a generic HTTP route
and is not admin-scoped, not streaming (except the event feed, which is
bridged to plugins as `on_event` notifications), and not named in the
reasoned plugin exclusion list. Each plugin `host.call` SHALL still be checked
against the plugin's granted scopes with `required_scope(verb)`.

#### Scenario: A narrowed row states its reason

- **WHEN** the catalog tests inspect every row
- **THEN** each row claiming fewer than every declarable surface has a
  `restricted_because` reason and no other row has one

#### Scenario: A new row reaches plugins and MCP by default

- **WHEN** a row is built with the default constructor for a non-admin,
  non-streaming verb
- **THEN** its surfaces include `Mcp` and `Plugin`

#### Scenario: Read-only views and actions reach plugins and MCP

- **WHEN** a plugin or MCP client with the required scope calls `views.get`,
  `actions.list`, `actions.invoke` or `hello`
- **THEN** the call is dispatched, and a caller without the scope is refused
  naming the scope

#### Scenario: Excluded rows name their reason

- **WHEN** a plugin calls `merge.add`, `daemon.shutdown`, a `pairings.*`
  capability or `auth.ws_ticket`
- **THEN** the call is refused, and `thegn api coverage --json` lists the
  capability with its plugin exclusion reason under `restricted`
