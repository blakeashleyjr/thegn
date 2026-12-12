### Requirement: Headless remote agent runs explain withheld credentials

`thegn agent run` SHALL refuse before provisioning when a Claude or Codex run
targets a Sprites environment whose `model_credentials` is omitted. The refusal
SHALL explain that the run would start logged out, describe
`model_credentials = "upload"` and `login_homes.<agent>` for a dedicated
account, and disclose that upload makes agent login files and model API keys
available in the remote sandbox. The refusal SHALL NOT upload credentials.
With `--json`, the command SHALL emit a typed error object on stdout.

#### Scenario: Unset Sprites credentials refuse a headless Claude run

- WHEN `thegn agent run --agent claude --env <sprites-env> --json` targets an
  environment with omitted `model_credentials`
- THEN no provisioning or session launch occurs, and stdout contains a typed
  `model_credentials_required` error with the credential choices and security
  trade-off

#### Scenario: Explicit credential policy is respected

- WHEN a headless remote run targets an environment with
  `model_credentials = "none"` or `model_credentials = "upload"`
- THEN this unset-policy refusal does not apply, and the configured policy
  remains authoritative
