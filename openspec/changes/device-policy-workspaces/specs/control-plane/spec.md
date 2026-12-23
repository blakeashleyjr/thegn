## MODIFIED Requirements

### Requirement: Device credentials are verified and policy-checked over HTTP

After a control token's secret is verified, a row with a device kind SHALL
carry a parseable stored device policy and its stored bound peer into the
authorization context. Missing or invalid policy SHALL reject the credential
as unauthorized, including when the request also has a same-UID Unix peer.
Device credentials SHALL take precedence over implicit local Admin when
presented, SHALL never receive implicit local Admin, and SHALL never be Lead-
confined by their label or listener. `AuthCtx::local_admin()` and ordinary
token rows SHALL have no device context. At the HTTP authorization gate, the
required scope SHALL be checked first, followed by the stored device policy.
A policy refusal SHALL return HTTP 403 with the policy refusal text and emit
an audit record with outcome `device_policy` before any handler action. A
missing scope SHALL retain the existing `no_scope` outcome. Device policy
checks the routed verb and the decoded request shape; PTY input length SHALL
include the appended Enter byte. A device credential presented from a local
peer or over TCP SHALL be refused with the text `invalid or revoked token`,
exactly as for an unknown bearer so the daemon does not reveal which bearers
are valid device tokens, emitting one audit record with outcome
`device_policy` before scope is checked, implicit Admin is granted, or any
handler action runs. Ordinary and Lead tokens are unaffected. Session and
worktree target restrictions are specified by M-POL-6. `actions.invoke`, which
authorizes outside the shared gate, SHALL apply the same device policy check
and refusal, both directly and in the durable idempotency middleware before a
key is claimed. A device credential SHALL NOT mint a WebSocket ticket (a
ticket carries no peer to bind). Device `git.*` verbs SHALL be limited to the
worktrees in the device policy, and the cross-worktree `views.*` and `events`
feeds SHALL be refused to device credentials.

When a policy names workspaces, authentication SHALL add every registered
worktree whose stored repository root exactly matches a named workspace to its
effective worktree allowlist. Workspace paths SHALL use the existing exact path
comparison after trailing slashes are removed, without canonicalization or
prefix matching. If the registry lookup fails, only explicitly named worktrees
SHALL remain allowed.

#### Scenario: Device policy permits an in-scope HTTP verb

- **WHEN** a device bearer has a valid secret, a parseable stored policy, the
  required scope, and the policy allows the routed verb
- **THEN** HTTP allows the request and authentication loads the policy and
  bound peer into the authorization context

#### Scenario: A policy refusal is returned and audited before dispatch

- **WHEN** a scoped device bearer requests a verb that its policy refuses
- **THEN** HTTP returns 403 with the refusal text, emits one
  `thegn::control::audit` record with outcome `device_policy`, and does not
  invoke the handler action

#### Scenario: Scope remains required for policy-allowed verbs

- **WHEN** a device policy allows a verb but its bearer lacks the required
  scope
- **THEN** HTTP rejects the request with the existing `no_scope` audit
  outcome before checking device policy

#### Scenario: The default phone policy allows identity and session listing

- **WHEN** a phone bearer with read scope requests `me` or `sessions.list`
- **THEN** HTTP allows both requests under the default phone policy

#### Scenario: The default phone policy refuses session opening, killing and pairing

- **WHEN** a phone bearer with admin scope requests `sessions.open`,
  `sessions.kill`, or pairing issuance
- **THEN** HTTP refuses each request under device policy and dispatches no
  handler action

#### Scenario: Device input limits include Enter

- **WHEN** a phone sends decoded PTY input whose size equals the stored cap
  after Enter is appended
- **THEN** HTTP allows the request, while input one byte above the cap is
  refused before dispatch

#### Scenario: Device policy is missing or corrupt

- **WHEN** a device bearer has no policy or its policy cannot be parsed
- **THEN** HTTP authentication returns the existing unauthorized response,
  even for a same-UID Unix peer

#### Scenario: Device credentials are presented on a local transport

- **WHEN** a device bearer is presented with a matching local peer
- **THEN** the bearer is evaluated as a credential, never as implicit Admin,
  and is refused with a `device_policy` audit record before granting scope

#### Scenario: Tokenless same-UID local access remains available

- **WHEN** a same-UID Unix peer sends no bearer credential
- **THEN** existing implicit local Admin and local-only management behavior
  remain available

#### Scenario: A device sees a worktree registered after pairing

- **WHEN** a device policy names a workspace and the daemon registry contains
  a worktree with that exact repository root
- **THEN** session and worktree operations admit that registered worktree

#### Scenario: A device cannot see a worktree under another repository root

- **WHEN** a device policy names one workspace and a target worktree is
  registered under another root, including a sibling prefix path
- **THEN** the worktree remains refused with the device policy error
