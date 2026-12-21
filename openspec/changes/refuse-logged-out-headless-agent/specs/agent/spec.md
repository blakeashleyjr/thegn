### Requirement: Headless remote agent runs explain withheld credentials

`thegn agent run` SHALL refuse before provisioning when a Claude or Codex run
targets a Sprites environment whose `model_credentials` is omitted and the
worktree's project has no remembered "forward" answer for that provider. The
harness checked SHALL be the selected backend's harness when the agent role
has backends, otherwise the effective configured harness used for launch (for
example, an agent named `reviewer` configured with `command = "claude"` and
`harness = "claude"` uses the Claude harness). A quota retry onto another
backend SHALL run the same check for the retry's harness and SHALL skip the
retry, keeping the first attempt's result, when the check refuses or cannot
resolve the effective environment. The refusal
SHALL explain that the run would start logged out, describe
`model_credentials = "upload"` and `login_homes.<agent>` for a dedicated
account, and disclose that upload makes agent login files and model API keys
available in the remote sandbox. The refusal SHALL NOT upload credentials.
For an initial launch refusal, `--json` SHALL emit a typed error object on
stdout.

#### Scenario: Unset Sprites credentials refuse a headless Claude run

- WHEN `thegn agent run --agent claude --env <sprites-env> --json` targets an
  environment with omitted `model_credentials` and no remembered "forward"
  answer for the project and provider
- THEN no provisioning or session launch occurs, and stdout contains a typed
  `model_credentials_required` error with the credential choices and security
  trade-off

#### Scenario: Explicit credential policy is respected

- WHEN a headless remote run targets an environment with
  `model_credentials = "none"` or `model_credentials = "upload"`
- THEN this unset-policy refusal does not apply, and the configured policy
  remains authoritative

#### Scenario: A remembered forward answer lifts the refusal

- WHEN the project answered "forward and remember" for the Sprites provider
  and `thegn agent run --agent claude` targets that environment with omitted
  `model_credentials`
- THEN the run is not refused, and provisioning forwards the credentials as
  the remembered answer directs

#### Scenario: A quota retry onto another harness is checked

- WHEN a `--wait` run on a `pi` backend hits a quota limit and the next
  backend uses the `claude` harness on a Sprites environment with omitted
  `model_credentials` and no remembered "forward" answer
- THEN the retry is skipped with a warning naming the refusal, and the first
  attempt's exit is reported
