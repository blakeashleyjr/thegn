# Sandbox

## ADDED Requirements

### Requirement: Vercel sandboxes deny egress by default

A Vercel sandbox SHALL be created with a deny-all network policy unless the
user's own config sets `egress = "registries"` or `egress = "allow-all"` on its
`[env.<n>.provider]`, and thegn MUST apply the configured policy again each time
the sandbox resumes. Before handing out a running session, thegn MUST apply the
configured policy when that session ID has not been confirmed for the provider,
including when a new provider observes an already-running sandbox or the
observed session ID changes. A confirmed unchanged session ID does not require
an extra policy request. `registries` allows only the built-in package-registry
and git-host list; `egress_allow` entries add hosts and MUST NOT accept `*` or a
port suffix. A repo overlay MUST NOT be able to set these keys.

#### Scenario: Default denies

- **WHEN** a vercel env sets neither `egress` nor `egress_allow`
- **THEN** the create request carries `networkPolicy` mode `deny-all`

#### Scenario: Resume re-applies the policy

- **WHEN** a stopped sandbox is resumed
- **THEN** the configured policy is sent before the session is handed out, and
  a failure to send it is an error

#### Scenario: A failed re-apply is retried

- **WHEN** sending the policy fails after a resume and the same provider client
  asks for the session again while the sandbox is already running
- **THEN** the configured policy is sent before the session is handed out

#### Scenario: An unconfirmed running session gets the configured policy

- **WHEN** a provider observes a running session ID it has not confirmed,
  including through a new provider or after the session ID changes
- **THEN** the configured policy is sent to that session before it is handed out
- **AND** a later lookup of the same confirmed session ID sends no extra policy

#### Scenario: Readback is the provider's view

- **WHEN** the network policy PATCH succeeds but GET reports a different policy
- **THEN** verification fails
