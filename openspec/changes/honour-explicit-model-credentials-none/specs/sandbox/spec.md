# Sandbox

## ADDED Requirements

### Requirement: Explicit none withholds model credentials on every provider

On a provider env other than Vercel or Sprites, an explicit
`model_credentials = "none"` MUST withhold the fixed model credential variables
and the agent login files from the sandbox. An env that leaves the key unset
SHALL keep the existing forwarding behaviour.

#### Scenario: Explicit none on a Fly env

- **WHEN** a Fly env sets `model_credentials = "none"`
- **THEN** provisioning, pane and repo exec environments omit the model credential variables, and the agent login upload and resync are skipped, even when `[sandbox.home] agents` lists agents

#### Scenario: Unset key on a Fly env

- **WHEN** a Fly env leaves `model_credentials` unset
- **THEN** model credential variables and agent logins are forwarded as before
