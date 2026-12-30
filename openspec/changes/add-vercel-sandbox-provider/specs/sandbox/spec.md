# Sandbox

## ADDED Requirements

### Requirement: Vercel is a registered remote sandbox kind

thegn SHALL accept `provider = "vercel"` with required `team_id` and
`project_id`, and MUST report ssh as unreached, checkpoints as unsupported and
`host_cache` and `connect = "ssh"` as refused for it.

#### Scenario: Unsupported options are refused

- **WHEN** a vercel environment sets `host_cache = true`
- **THEN** provider admission refuses it

### Requirement: Credentials never enter a Vercel sandbox

For a credential-free kind thegn MUST seed the repo as a host-built git bundle,
MUST NOT forward a git token or origin URL, and MUST NOT run the agent-config,
dotfiles, atuin or home-closure steps. The create body MUST NOT carry secrets.

#### Scenario: Provisioning strips credential steps

- **WHEN** a plan for a vercel environment contains a dotfiles step
- **THEN** the step is removed from the plan and the applier refuses it if present

### Requirement: Keep-alive only for a live bridge or a provisioning exec

thegn SHALL extend a Vercel session timeout only from a live interactive
`vercel-exec` bridge process or a running provisioning exec, capped by the
lifetime ceiling, and MUST NOT run any keep-alive timer or wake source
otherwise. A capture-mode exec MUST NOT extend the session, however long it
runs. A plan-ceiling refusal SHALL suppress further extension
attempts for that session and SHALL warn once for that session. A replacement
session SHALL be eligible for extension again. If extend reports the session
gone (HTTP 404 or 410), a running exec SHALL end with that error. Other 4xx
responses SHALL stop extending with one warning.

#### Scenario: Idle sandbox stops

- **WHEN** no interactive bridge is live and no provisioning exec is running
- **THEN** thegn sends no keep-alive traffic, and the session times out and
  stops

#### Scenario: Slow capture read

- **WHEN** a git or fs read in a new process outlasts the keep-alive interval
- **THEN** thegn sends no extend request

#### Scenario: Long provisioning exec

- **WHEN** a provisioning exec is running and under 10 minutes of the session remain at a check
- **THEN** thegn extends the session once for that check

### Requirement: Reads never resume a stopped sandbox

Capture-mode exec MUST NOT resume a stopped sandbox; it SHALL exit 75 with
"vercel sandbox stopped". Only an interactive TTY session resumes.

#### Scenario: Chrome read on a stopped sandbox

- **WHEN** a git or fs read runs against a stopped sandbox
- **THEN** it exits 75 and no compute is started

### Requirement: Lost detached stream logs trigger best-effort cleanup

When a detached stream command's log reader is lost before a command exit is
confirmed, thegn SHALL attempt to kill the command. During Close handling, if
the log stream is lost, or ends without a command exit being confirmed after
SIGTERM, thegn SHALL attempt SIGKILL. A log stream that ends cleanly and whose
exit wait returns a confirmed status needs no SIGKILL.

#### Scenario: Close races with log loss

- **WHEN** Close sends SIGTERM and the log reader then reports an error or
  closes without an exit frame
- **THEN** thegn attempts SIGKILL for the detached command

#### Scenario: Clean end after Close with a confirmed exit

- **WHEN** Close sends SIGTERM and the log stream then ends cleanly with an
  exit wait that confirms a status
- **THEN** thegn forwards that status and sends no SIGKILL

#### Scenario: Clean end after Close with an unconfirmed exit

- **WHEN** Close sends SIGTERM and the log stream then ends cleanly, but the
  exit wait fails or returns no status
- **THEN** thegn forwards the unknown-status sentinel and attempts SIGKILL

### Requirement: Caps and lifetime stop-then-delete

`max_instances` SHALL default to 2 and `max_lifetime_secs` to 24 hours. When
configured Vercel environments have one unambiguous team/project scope, the
reaper MUST stop the session at the lifetime ceiling and mark it expired, and
SHALL delete the sandbox only after the 7 day grace period or when its worktree
is gone. If environments sharing credentials and lifetime settings differ by
team or project, the automatic reaper MUST refuse the pass before provider
access or ledger changes; the lifetime ceiling is unenforced until the scope is
unambiguous.

#### Scenario: Lifetime reaper refuses mixed Vercel scopes

- **WHEN** configured Vercel envs share credentials and lifetime settings but
  differ by team or project
- **THEN** the automatic reaper quarantines the provider kind before provider
  access or ledger changes, and does not apply the lifetime ceiling
  If `createdAt` is absent or nonpositive, age is unknown: terminal resume is
  allowed, and the reaper skips lifetime enforcement because it cannot establish
  that the ceiling has been reached.

#### Scenario: Expired sandbox keeps its work

- **WHEN** a sandbox passes its lifetime ceiling
- **THEN** it is stopped, not deleted, and `thegn doctor` lists it with a `thegn env pull` hint

### Requirement: Vercel destroy validates the ledger before teardown

An explicit Vercel destroy SHALL read the name's ledger record strictly before
any sandbox DELETE or snapshot cleanup. When the record names another provider
kind, or another nonempty account fingerprint, the destroy MUST refuse and
preserve the record (and its known_hosts pin); an unreadable or malformed
record MUST also refuse instead of counting as absent. A same-provider record
with an empty (legacy) account fingerprint, and a controller-tagged sandbox
with no ledger record, remain eligible for teardown. After successful cleanup,
retirement MUST remove only the exact record captured before cleanup, so a
replacement published meanwhile survives even if its provider or account
differs.

#### Scenario: Explicit destroy refuses a foreign or unprovable record

- **WHEN** an explicit Vercel destroy finds a ledger record for the name that
  belongs to another provider or another Vercel account, or the record is
  unreadable or malformed
- **THEN** it is refused before any sandbox DELETE or snapshot cleanup, and the
  record survives
- **AND** an absent sandbox with no ledger record stays a no-op, while a
  same-provider legacy empty-account record remains eligible

#### Scenario: Vercel cleanup preserves a replacement record

- **WHEN** a replacement ledger record is published for the name after
  cleanup captures the checked record
- **THEN** successful cleanup removes only the exact captured record and the
  replacement survives
