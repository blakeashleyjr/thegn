# Claude Cloud Dispatch

## ADDED Requirements

### Requirement: Claude Cloud dispatch uses an explicit data envelope

The Claude Cloud adapter SHALL dispatch through the installed Claude CLI or a
configured routine trigger URL. CLI execution SHALL use the configured Claude
profile, remove inherited Git repository environment overrides, and run on a
blocking worker. Task brief text SHALL be fenced as untrusted data. Dispatch
results SHALL preserve the returned session id and URL, including when the CLI
also reports a non-fatal branch or bundle notice. Routine credentials SHALL be
typed `SecretRef` values resolved at call time and SHALL NOT be logged.
Routine fire requests SHALL use a 10-second connection timeout and a 60-second
total request timeout. Routine response bodies, including error envelopes,
SHALL be limited to 1 MiB.

#### Scenario: Dispatch a Claude Cloud task

- **WHEN** a caller dispatches a rendered task through Claude Cloud
- **THEN** the adapter returns the created session id and URL and maps
  documented provider failures to stable codes with one-line fixes

#### Scenario: Send a follow-up to a cloud session

- **WHEN** a caller sends a message to an existing cloud session
- **THEN** the adapter passes the message as an argument, preserves the session
  identity in the result, and maps documented send failures

#### Scenario: Refuse an unsafe repository bundle

- **WHEN** bundle upload is disabled and the effective remote is absent,
  non-GitHub, or could not be discovered
- **THEN** dispatch is refused before starting the Claude CLI

#### Scenario: Trigger a routine

- **WHEN** a caller fires a routine using a valid HTTPS trigger URL
- **THEN** the adapter sends the `text` field with the required API headers,
  resolves the token at call time, and returns the session id and URL

#### Scenario: Handle routine authorization and rate failures

- **WHEN** the routine provider returns 401 or 429
- **THEN** the adapter returns a stable safe error and includes the provider's
  retry delay when supplied

#### Scenario: Bound routine fire network and response handling

- **WHEN** a routine fire endpoint does not respond before the request timeout
  or returns a response body larger than 1 MiB
- **THEN** the adapter returns a stable unavailable or invalid-response error
