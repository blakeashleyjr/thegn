## MODIFIED Requirements

### Requirement: The binary runs in a resolved release channel

thegn SHALL operate in exactly one release channel — `stable` or `dev` —
resolved once at startup. When the process uses the state root of an installed
instance, the channel MUST be the root `channel` key of that instance's own
`config.toml` when it names a channel, otherwise the instance's default
(stable instance ⇒ `stable`, dev instance ⇒ `dev`). A `THEGN_CHANNEL` that
disagrees with the instance MUST be ignored, logged as a warning and noted by
`thegn doctor`, including when the variable matches the instance's default but
the instance's config selects the other channel. The instance's `config.toml`
MUST be the one that instance owns, not whichever config directory the
environment names, and the instance MUST be recognised through symlinked state
roots. The compiled-in default MUST NOT override an installed instance, so a
binary built with the `dev` feature on the stable root runs `stable` unless that
instance's config opts in. Profile overlays, `--config`, `--set` and repo
overlays MUST NOT change the channel. The ignored variable MUST be reported on
stderr by every CLI verb that does not own its stderr stream, including refused
and read-only verbs.

For any other state root, the channel MUST be resolved from `THEGN_CHANNEL` (values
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

#### Scenario: Dev-feature binary on the stable instance

- **WHEN** a binary built with the `dev` feature starts on the stable instance's
  state root with no `channel` key
- **THEN** the resolved channel is `stable`

#### Scenario: Config from another instance

- **WHEN** the process uses the stable state root while `THEGN_CONFIG_DIR` names
  the dev instance's config directory, which sets `channel = "dev"`
- **THEN** the resolved channel is `stable`, because the stable instance's own
  `config.toml` is read

#### Scenario: Variable disagrees with the configured channel

- **WHEN** the dev instance's `config.toml` sets `channel = "stable"` and
  `THEGN_CHANNEL=dev` is set
- **THEN** the resolved channel is `stable` and the variable is reported as
  ignored

#### Scenario: Per-instance opt-in

- **WHEN** the stable instance's `config.toml` sets `channel = "dev"`
- **THEN** the resolved channel is `dev`

#### Scenario: Env override wins on a throwaway instance

- **WHEN** any binary starts with `THEGN_CHANNEL=dev` on a state root that
  belongs to no installed instance
- **THEN** the resolved channel is `dev`, and `THEGN_CHANNEL=stable` forces
  `stable` even on a binary built with the `dev` feature

### Requirement: Experimental subsystems are disabled in the stable channel

In the `stable` channel thegn SHALL neutralise every experimental subsystem at
config load so an experimental key left in a user's config is inert rather than
half-active. The gated set includes the Lead meta agent (`[lead]`). The
retired `[llm_proxy]` and `[observe]` keys are ignored by the config loader and
are not channel clamps. Lead remains experimental, with the
explicit `[lead] preview = true` opt-in preserved on stable. Remote offload
graduated to the stable channel (THE-2633): remote worktrees
(`[sandbox.remote]`, SSH and Kubernetes `[env.*]` placements), every
execution-provider env, the managed host pool (`[host.*]`), and the placement
engine (`[placement]`) MUST NOT be clamped in stable. SSH placements referencing
a `[host.<alias>]` table MUST retain the SSH connection settings needed for env
resolution. These remote surfaces remain a preview pending paid live
verification of Sprites and Vercel on a stable binary; Kubernetes and other
providers have no recorded live verification. Observe remains experimental until its screen is redesigned, so
stable MUST hide its app tab, palette entry points, tab-switch shortcut, and
help entry points. Voice mode
(`[voice]`) is stable and opt-in: it MUST NOT be clamped, and defaults to
disabled. Issue trackers (`[issues]`: Linear/Jira/Kaneo/GitHub) and GitHub
PR/issue viewing MUST remain available in both channels, and the `[[agents]]`
launcher list (which includes the plain-shell entry) MUST NOT be cleared. In
the `dev` channel the clamp MUST be a no-op.

#### Scenario: Stable clamps experimental toggles

- **WHEN** a stable binary loads a config with `[lead] preview = false`
- **THEN** Lead is disabled, and a one-line status note reports which features
  were disabled; obsolete `[llm_proxy]` and `[observe]` tables are ignored by
  the config loader

#### Scenario: Explicit Lead preview remains available on stable

- **WHEN** a stable binary loads `[lead] preview = true`
- **THEN** the Lead configuration is preserved as an explicit preview opt-in

#### Scenario: Stable keeps remote offload config

- **WHEN** a stable binary loads a config with `[placement] enabled = true`,
  `[sandbox.remote] host = "box"`, a `[host.<alias>]` table, and `[env.*]`
  entries using `ssh`, `k8s` and any `provider` placement
- **THEN** every one of those reads back unchanged and none of the remote,
  providers or placement features is reported as disabled

#### Scenario: Observe has no stable-channel entry points

- **GIVEN** the app tab strip contains only the built-in Work tab
- **WHEN** a stable binary loads `[observe] enabled = true`
- **THEN** the obsolete table is ignored, Observe's app tab and palette
  navigation are absent, and the second-tab shortcut is not claimed

#### Scenario: Observe remains available on dev

- **WHEN** a dev binary loads `[observe] enabled = true`
- **THEN** the Observe app tab remains available

#### Scenario: Dev honours experimental toggles

- **WHEN** a dev-channel process (the dev instance, an instance whose config
  sets `channel = "dev"`, or `THEGN_CHANNEL=dev` on a throwaway state root)
  loads that same config
- **THEN** every toggle is honoured unchanged

#### Scenario: Linear trackers remain available in stable

- **WHEN** a stable binary loads `[issues] providers = ["linear", "github", "kaneo"]`
- **THEN** the resolved providers remain `["linear", "github", "kaneo"]`


### Requirement: Experimental CLI verbs are refused in the stable channel

thegn SHALL refuse the experimental `lead` verb in the stable channel with a
clear error naming the feature and how to enable it (the dev instance,
`thegn --instance dev`, or `channel = "dev"` in the instance's `config.toml`;
`THEGN_CHANNEL=dev` only on a state root that belongs to no installed
instance), rather than silently doing nothing. In the `dev` channel
the verb MUST run normally. The `proxy`, `agent` and `kaneo` verbs are not
channel-gated. Verbs gated on a graduated feature — `host`, `placement`, and,
when built with the `iroh` feature, `serve --iroh-direct` and `pair direct`
(remote offload, THE-2633) — MUST run in both channels.

#### Scenario: A gated verb in the stable build

- **WHEN** the user runs `thegn lead` in the stable channel
- **THEN** the command exits with an error explaining it is a dev-channel
  feature and how to enable it
