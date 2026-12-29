### Requirement: Headless remote agent runs explain withheld credentials

`thegn agent run` SHALL refuse before provisioning when the run's harness needs
a model login and the target provider environment's effective model grant does
not supply one. The effective grant SHALL be the provider's own: on Sprites an
omitted `model_credentials` grants nothing unless the worktree's project
remembered "forward" for that provider; on Vercel only `upload` grants a login,
only to the Claude and Codex harnesses, and a remembered answer has no effect;
on every other provider an omitted key grants the logins. An explicit
`model_credentials = "none"` SHALL NOT be refused. A harness outside the closed
registry SHALL NOT be refused. A model key the harness can use SHALL lift the
refusal when an active env bundle supplies it, and the check SHALL NOT run a
secret resolver to decide that. The
harness checked SHALL be the selected backend's harness when the agent role
has backends, otherwise the effective configured harness used for launch (for
example, an agent named `reviewer` configured with `command = "claude"` and
`harness = "claude"` uses the Claude harness). A quota retry onto another
backend SHALL run the same check for the retry's harness and SHALL skip the
retry, keeping the first attempt's result, when the check refuses or cannot
resolve the effective environment. The refusal
SHALL explain that the run would start logged out, name the bundle key and
explicit `none` alternatives, and, where upload would log the harness in,
describe `model_credentials = "upload"`, describe `login_homes.<agent>` for a
dedicated Claude or Codex account, and disclose that upload makes agent login
files and model API keys available in the remote sandbox. The refusal SHALL NOT
upload credentials.
For an initial launch refusal, `--json` SHALL emit a typed error object on
stdout.

#### Scenario: Unset Sprites credentials refuse a headless Claude run

- WHEN `thegn agent run --agent claude --env <sprites-env> --json` targets an
  environment with omitted `model_credentials` and no remembered "forward"
  answer for the project and provider
- THEN no provisioning or session launch occurs, and stdout contains a typed
  `model_credentials_required` error with the credential choices and security
  trade-off

#### Scenario: Unset Vercel credentials refuse a headless Claude run

- WHEN `thegn agent run --agent claude` targets a Vercel environment with
  omitted `model_credentials` and no active bundle supplies a Claude key
- THEN the run is refused before provisioning, even when the project remembered
  a "forward" answer

#### Scenario: Other registered harnesses are checked

- WHEN `thegn agent run --agent pi` targets a Sprites or Vercel environment with
  omitted `model_credentials` and no other route supplies a key
- THEN the run is refused before provisioning

#### Scenario: Explicit none is respected

- WHEN a headless remote run targets an environment with
  `model_credentials = "none"`
- THEN this refusal does not apply, and the run launches without credentials

#### Scenario: Explicit upload covers only the logins it carries

- WHEN a headless run targets an environment with `model_credentials = "upload"`
- THEN it is not refused, except that a harness other than Claude or Codex on
  Vercel is refused with a message that does not suggest `upload`

#### Scenario: A bundle key lifts the refusal

- WHEN an active env bundle sets `ANTHROPIC_API_KEY` and a Vercel environment
  omits `model_credentials`
- THEN a Claude run is not refused, and a Codex run still is

#### Scenario: A remembered forward answer lifts the refusal

- WHEN the project answered "forward and remember" for the Sprites provider
  and `thegn agent run --agent claude` targets that environment with omitted
  `model_credentials`
- THEN the run is not refused, and provisioning forwards the credentials as
  the remembered answer directs

#### Scenario: A quota retry onto another harness is checked

- WHEN a `--wait` run on one backend hits a quota limit and the next backend's
  harness would start logged out in the target environment
- THEN the retry is skipped with a warning naming the refusal, and the first
  attempt's exit is reported
