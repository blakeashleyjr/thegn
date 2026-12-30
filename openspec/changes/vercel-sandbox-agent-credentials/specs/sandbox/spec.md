# Sandbox

## ADDED Requirements

### Requirement: Model credentials default to none

thegn SHALL send no model credential into a Vercel sandbox unless the user's
own config sets `model_credentials = "upload"` for that env.

#### Scenario: Default sends nothing

- **WHEN** a vercel env does not set `model_credentials`
- **THEN** no login file is uploaded and doctor prints the `none` disclosure

### Requirement: Upload is narrow and explicit

In `upload` mode thegn MUST upload only in a terminal or headless session
opened by a user action, only after egress is narrowed to the model hosts and
the env's allowed domains, only to a tmpfs directory, with dir mode 0700 and
file mode 0600, and MUST NOT upload in capture mode, the reaper, provisioning,
doctor, fleet or any read.

#### Scenario: Allowed domains are host patterns

- **WHEN** `[env.<name>.sandbox] network_allow` (falling back to `[sandbox] network_allow`) holds `x.com`, `=y.com`, `*.z.com`, `w.com:443` or `*`
- **THEN** the narrowed list carries `x.com` and `*.x.com`, `y.com` and `*.z.com`, and drops the port-suffixed and catch-all entries

#### Scenario: Egress narrowing fails

- **WHEN** the egress policy cannot be applied, including when a block inside an allowed `*.x.com` cannot be expressed or the blocks leave the agent no model host
- **THEN** nothing is uploaded

#### Scenario: A blocked host stays blocked during a login

- **WHEN** `network_allow = ["api.x.com"]` and `network_block = ["x.com"]`
- **THEN** the narrowed list carries neither `api.x.com` nor `*.api.x.com`

#### Scenario: Not a tmpfs

- **WHEN** `/dev/shm` is not a tmpfs or a file mode check fails
- **THEN** the upload is refused and the directory is removed

### Requirement: Unsupported modes are refused

thegn MUST refuse `proxy` and `inject` for vercel with distinct messages, and
MUST refuse any value but `none` on a non-vercel kind.

#### Scenario: Proxy refused

- **WHEN** a vercel env sets `model_credentials = "proxy"`
- **THEN** provider admission refuses it

### Requirement: OIDC doctor expiry is never reported as zero minutes while valid

When an OIDC token is still valid but has less than one minute remaining,
`thegn doctor` SHALL describe its expiry as `under 1m` rather than `0m`.

#### Scenario: A valid OIDC token has under one minute remaining

- **WHEN** doctor describes an OIDC token with 1 through 59 seconds remaining
- **THEN** it reports `OIDC, expires in under 1m`

### Requirement: Orphan reap is a dry run by default

`thegn env reap --provider vercel` SHALL list orphans without deleting, and
`--apply` MUST delete only sandboxes tagged for this controller, with no ledger
record, that pass the tag proof, and MUST refuse on a partial listing.

#### Scenario: Apply without a tty

- **WHEN** `--apply` runs with no tty and no `--yes`
- **THEN** it refuses

### Requirement: Unpulled marker

thegn SHALL write an unpulled marker when a terminal session opens and again
when it ends, and MUST clear it on a successful `thegn env pull` or after a confirmed sandbox deletion
through `env down`, `wt rm`, or `env reap --apply`.

#### Scenario: Closing the pane keeps the marker and ends the command

- **WHEN** the bridge of an open terminal session receives SIGTERM, whatever
  `model_credentials` is
- **THEN** the sandbox stays marked, and in stream mode the bridge sends a kill
  for the remote command before it exits

#### Scenario: A stalled request does not delay the close

- **WHEN** the bridge receives SIGTERM while a stdin write or the log request
  of a running stream-mode command is unanswered
- **THEN** it sends the kill at once instead of waiting for that request

#### Scenario: Closing the pane after a pull

- **WHEN** a pull cleared the marker during the session and the bridge then
  receives SIGTERM
- **THEN** the sandbox is marked again before the bridge waits for the remote
  exit

#### Scenario: Pull clears it

- **WHEN** `thegn env pull` succeeds for a marked sandbox
- **THEN** the marker is removed and `results not pulled` disappears

#### Scenario: Deleting a sandbox clears its unpulled marker

- **WHEN** `env down`, `wt rm`, or `env reap --apply` confirms a Vercel sandbox
  is gone
- **THEN** the sandbox's marker is removed
