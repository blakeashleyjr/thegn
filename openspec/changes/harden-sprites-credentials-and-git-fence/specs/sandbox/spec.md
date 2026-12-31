# Sandbox

## ADDED Requirements

### Requirement: Sprites model credentials are an explicit grant

thegn SHALL accept `model_credentials` of `none` or `upload` for Sprites and refuse
`proxy` and `inject`. Under `none` it MUST NOT send the fixed model credential variables
or agent login files into the sandbox. An env that leaves the key unset SHALL ask once per
project and provider on the first interactive launch, and forward only after approval. With
no UI and no remembered answer it MUST withhold, never block, and print the same one-line hint.

#### Scenario: Sprites none withholds

- **WHEN** a sprites env sets `model_credentials = "none"`
- **THEN** provisioning, pane and repo exec environments omit the model credential variables, the agent login step and resync are skipped, and one line names what was withheld

#### Scenario: Upload sends

- **WHEN** a sprites env sets `model_credentials = "upload"`
- **THEN** the default Claude login is copied from the host login home into the
  actual sprite user's home
- **AND** a selected Claude entry with `CLAUDE_CONFIG_DIR` gets its credential
  copied to a separate sprite-local home and launched with that home
- **AND** the host's absolute profile path is never used as the remote profile

#### Scenario: Claude credential sync fails visibly

- **WHEN** the selected Claude credential is missing, unreadable, unusable,
  expired, or cannot be written to the sprite
- **THEN** the "Sync agent logins" provisioning step fails with the affected
  credential and a safe reason, without exposing token values
- **AND** cached-sprite credential refresh failures are visible on launch
- **AND** failures uploading optional settings or unrelated harness config do
  not prevent the remaining best-effort config sync

#### Scenario: Unset asks once per project

- **WHEN** a sprites env leaves `model_credentials` unset and no answer is remembered and a UI is active
- **THEN** the launch pauses and one menu names the agents and fixed model credential variables, without reading their values
- **AND** "forward and remember" forwards them and stores the answer, "not now" withholds for this launch only, and "never" withholds and stores that answer
- **AND** a later launch on the same project and provider reuses the stored answer without asking

#### Scenario: Unset headless withholds

- **WHEN** a sprites env leaves `model_credentials` unset and no answer is remembered and no UI is active
- **THEN** provisioning withholds the credentials, skips the login step and resync, and prints one line naming what was withheld and the `model_credentials` key

### Requirement: Sprites destroy is done only on proof

After an accepted DELETE thegn SHALL poll the sprite every 2 seconds for up to 30 seconds
until a definite 404 before revoking custody and forgetting the record.

#### Scenario: Destroy proof

- **WHEN** the sprite still answers after 30 seconds
- **THEN** the record is kept and destroy returns an error

### Requirement: Provider exec has an overall deadline

`run_exec` SHALL fail after 31 minutes and Sprites SHALL send `Close`. When a
Sprites one-shot exec times out and its session id is known, thegn SHALL send one
kill for that session, bounded to 10 seconds. The timeout error SHALL say whether
the remote process was stopped or may still be running. A provisioning step
timeout SHALL use the same path.

#### Scenario: Exec deadline

- **WHEN** an exec runs past the deadline
- **THEN** it returns a timeout error and the session is closed

#### Scenario: Timed-out exec with a known session

- **WHEN** a Sprites exec or provisioning step times out after its session id was announced
- **THEN** one kill is sent for that session and the error says the remote process was stopped

#### Scenario: Timed-out exec that cannot be stopped

- **WHEN** no session id was announced, or the kill fails or takes over 10 seconds
- **THEN** the timeout error is still returned and says the remote process may still be running

### Requirement: Close resolves before it forgets

Closing a worktree SHALL capture its location, repo root and env before deleting the row.

#### Scenario: Close snapshot

- **WHEN** a worktree is closed
- **THEN** the background close and auto-checkpoint use the captured snapshot

### Requirement: An unchanged sprite gets no automatic close checkpoint

With `auto_checkpoint` enabled, closing a worktree SHALL NOT checkpoint its
sprite when the last automatic checkpoint is still listed and a complete sweep
of the sprite finds nothing changed since it, ignoring temporary files, `/run`
and `/var/log`. If any part of that check fails or is inconclusive, or the
configured workdir is under an ignored path, thegn SHALL create the checkpoint.
thegn SHALL record the id of each automatic checkpoint,
and `thegn env snapshots` SHALL mark recorded ones as automatic.

#### Scenario: Idle closes do not accumulate checkpoints

- **WHEN** a sprite's worktree is closed several times with no change after the
  first automatic checkpoint
- **THEN** no further checkpoint is created

#### Scenario: The change check is inconclusive

- **WHEN** the checkpoint list or the sweep fails, or the sprite was restored to
  another checkpoint
- **THEN** the close creates a checkpoint

#### Scenario: A user checkpoint is not marked

- **WHEN** `thegn env snapshots` lists a checkpoint thegn did not record
- **THEN** it is shown without the automatic mark

### Requirement: Search is literal by default

Search SHALL match literally with smart case, ranked by match quality then recency, and
fuzzy matching SHALL be toggled with `Alt+f`.

#### Scenario: Search literal

- **WHEN** the overlay opens and the user types a query
- **THEN** matches are literal substrings and the footer offers `Alt+f fuzzy`
