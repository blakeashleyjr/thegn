## MODIFIED Requirements

### Requirement: The binary runs in a resolved release channel

thegn SHALL operate in exactly one release channel — `stable` or `dev` —
resolved once at startup. When the process uses the state root of an installed
instance, the channel MUST be the root `channel` key of that instance's own
`config.toml` when it names a channel, otherwise the instance's default
(stable instance ⇒ `stable`, dev instance ⇒ `dev`). A `THEGN_CHANNEL` that
disagrees with the instance MUST be ignored, logged as a warning and noted by
`thegn doctor`. Profile overlays, `--config`, `--set` and repo overlays MUST
NOT change the channel.

For any other state root, and for a binary built with the `dev` feature on the
stable root, the channel MUST be resolved from `THEGN_CHANNEL` (values
`stable`/`release` or `dev`/`experimental`), then the `channel` key, then the
compiled-in default (the host `dev` Cargo feature ⇒ `dev`, else `stable`). An
unset or unrecognised value MUST fall through to the next source rather than
error. The same resolution MUST apply to the interactive compositor and to
non-interactive CLI verbs so a user sees one consistent view.

#### Scenario: Default stable build

- **WHEN** a binary built without the `dev` feature starts with `THEGN_CHANNEL`
  unset and no `channel` key
- **THEN** the resolved channel is `stable`, unless it runs on the dev
  instance's state root

#### Scenario: Leaked dev variable on the stable instance

- **WHEN** a stable binary starts on the stable instance's state root with
  `THEGN_CHANNEL=dev`
- **THEN** the resolved channel is `stable` and a warning is logged

#### Scenario: Per-instance opt-in

- **WHEN** the stable instance's `config.toml` sets `channel = "dev"`
- **THEN** the resolved channel is `dev`

#### Scenario: Env override wins on a throwaway instance

- **WHEN** any binary starts with `THEGN_CHANNEL=dev` on a state root that
  belongs to no installed instance
- **THEN** the resolved channel is `dev`, and `THEGN_CHANNEL=stable` forces
  `stable` even on a binary built with the `dev` feature
