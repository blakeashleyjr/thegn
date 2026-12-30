# Sandbox

## ADDED Requirements

### Requirement: Vercel sandboxes deny egress by default

A Vercel sandbox SHALL be created with a deny-all network policy unless the
user's own config sets `egress = "registries"` or `egress = "allow-all"` on its
`[env.<n>.provider]`, and thegn MUST apply the effective policy again each time
it resumes the sandbox. The effective policy is one computation: the provider's
`egress` and `egress_allow`, plus `network_allow`, minus `network_block` (for a
selected Job, plus its toolchain hosts). thegn MUST record the network lists per
sandbox at create, whatever status the create reports, and at admission, so that
a resume from any process on the host sends the same policy. thegn MUST send the
policy only on create, on a resume it made itself and at explicit admission, and
MUST apply it to both the sandbox and its session. It MUST NOT send a policy to a
session it merely finds running, because that session's policy may be narrower on
purpose. A block that a Vercel allow list cannot express MUST be refused.
`registries` allows only the built-in package-registry
and git-host list; `egress_allow` entries add hosts and MUST NOT accept `*` or a
port suffix. A repo overlay MUST NOT be able to set these keys.

#### Scenario: Default denies

- **WHEN** a vercel env sets neither `egress` nor `egress_allow`
- **THEN** the create request carries `networkPolicy` mode `deny-all`

#### Scenario: Resume re-applies the policy

- **WHEN** a stopped sandbox is resumed
- **THEN** the effective policy is sent before the session is handed out, and
  a failure to send it is an error

#### Scenario: A failed re-apply is retried

- **WHEN** sending the policy fails after a resume and the same provider client
  asks for the session again while the sandbox is already running
- **THEN** the effective policy is sent before the session is handed out

#### Scenario: A resume whose answer is lost still gets the policy

- **WHEN** a resume request fails without proving that nothing was resumed, and
  the same provider client later finds the sandbox running
- **THEN** the effective policy is sent before the session is handed out

#### Scenario: A read keeps a login-narrowed policy

- **WHEN** a model-login upload narrowed a sandbox's policy and a new process
  runs a command in the still-running session
- **THEN** no policy request is sent and the narrowed policy stays in place,
  whether the env's `egress` is `deny` or `allow-all`
- **AND** admitting the existing sandbox with unchanged network lists accepts
  the narrowed policy without replacing it

#### Scenario: Network lists survive provision, read and resume

- **WHEN** an env sets `egress = "deny"` and `network_allow = ["example.com"]`
- **THEN** `example.com` is allowed after provisioning, after a read and after a
  resume from a new process, and the sandbox and session policies are equal

#### Scenario: A pending Job sandbox keeps its toolchain hosts

- **WHEN** the create of a selected Job sandbox answers `pending` and the sandbox
  later runs
- **THEN** no policy without the Job's toolchain hosts is ever sent

#### Scenario: Readback is the provider's view

- **WHEN** the network policy PATCH succeeds but GET reports a different policy
- **THEN** verification fails
