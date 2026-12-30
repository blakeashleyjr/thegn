# release-channels Specification

## Purpose

TBD - created by archiving change add-release-channels. Update Purpose after archive.

## Requirements

### Requirement: Release preparation stages before changing branch state

`thegn release prepare` SHALL compute and write every changed sibling temp
file before switching to a newly requested release branch. A computation or
staging refusal SHALL leave the checked-out branch and working files
unchanged. After the switch, files SHALL be replaced in order. A replacement
failure SHALL report the release branch, the file that failed, and all files
already replaced so the user can inspect a partial bump.

#### Scenario: Staging fails for a new release branch

- **WHEN** preparing a release for a new branch and any sibling temp file
  cannot be written
- **THEN** the current branch and all working files remain unchanged

#### Scenario: A late replacement fails

- **WHEN** a file replacement fails after the release branch was created
- **THEN** the user-facing diagnostic names the branch and failed file
- **AND** it lists any files already replaced

### Requirement: The binary runs in a resolved release channel

thegn SHALL operate in exactly one release channel — `stable` or `dev` —
resolved once at startup. The channel MUST be resolved from `THEGN_CHANNEL`
(values `stable`/`release` or `dev`/`experimental`) when set, otherwise from the
compiled-in default (the host `dev` Cargo feature ⇒ `dev`, else `stable`). An
unset or unrecognised `THEGN_CHANNEL` MUST fall back to the compiled default
rather than error. The same resolution MUST apply to the interactive compositor
and to non-interactive CLI verbs so a user sees one consistent view.

#### Scenario: Default stable build

- **WHEN** a binary built without the `dev` feature starts with `THEGN_CHANNEL`
  unset
- **THEN** the resolved channel is `stable`

#### Scenario: Env override wins over the compiled default

- **WHEN** any binary starts with `THEGN_CHANNEL=dev`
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

#### Scenario: The Lead footer explains the stable clamp

- **WHEN** the stable channel clamps a configured `[lead]` off
- **THEN** the right panel's pinned Lead footer reads "off on stable" with the
  chord that opens the Lead setup where it fits, and shows no lanes, spawns or
  approvals

#### Scenario: The clamp warning is logged once per config generation

- **WHEN** one process reports the clamp repeatedly for the same config
  generation
- **THEN** the diagnostics log carries one warning naming the disabled features
- **AND** a config that clamps nothing logs no warning
- **AND** a config reload in a running TUI that clamps a feature logs the
  warning for its new generation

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

- **WHEN** a dev binary (or `THEGN_CHANNEL=dev`) loads that same config
- **THEN** every toggle is honoured unchanged

#### Scenario: Linear trackers remain available in stable

- **WHEN** a stable binary loads `[issues] providers = ["linear", "github", "kaneo"]`
- **THEN** the resolved providers remain `["linear", "github", "kaneo"]`

### Requirement: The channel and its allowances are inspectable

`thegn doctor` SHALL report the resolved channel and, for every gated feature,
whether the current channel allows it — in both the human-readable output and
the `--json` output. This is the authoritative answer to "why is this feature
disabled?". Where the channel gates a configured `[lead]`, the Lead readiness
check SHALL also name the config layer that set `lead.preview`, or say that no
layer set it.

#### Scenario: doctor names the layer behind the Lead preview

- **WHEN** the user runs `thegn doctor` on stable with `preview = true` set in
  the selected profile
- **THEN** the Lead channel check passes and names the profile layer

#### Scenario: doctor reports channel availability

- **WHEN** the user runs `thegn doctor` in the stable channel
- **THEN** the output names the channel `stable`, reports Remote, Providers and
  Placement as enabled, and lists the remaining experimental features as
  disabled (dev-only), with a pointer to the dev build

### Requirement: Experimental CLI verbs are refused in the stable channel

thegn SHALL refuse the experimental `lead` verb in the stable channel with a
clear error naming the feature and how to enable it (the dev build or
`THEGN_CHANNEL=dev`), rather than silently doing nothing. In the `dev` channel
the verb MUST run normally. The `proxy`, `agent` and `kaneo` verbs are not
channel-gated. Verbs gated on a graduated feature — `host`, `placement`, and,
when built with the `iroh` feature, `serve --iroh-direct` and `pair direct`
(remote offload, THE-2633) — MUST run in both channels.

#### Scenario: A gated verb in the stable build

- **WHEN** the user runs `thegn lead` in the stable channel
- **THEN** the command exits with an error explaining it is a dev-channel
  feature and how to enable it

### Requirement: Sprites and Vercel environments are available in the stable channel

`thegn job`, `thegn host`, `thegn placement` and `thegn fleet
list|cost|inspect` SHALL NOT be refused in the
stable channel; `thegn fleet` SHALL read only Sprites and Vercel environments
there. These remote surfaces are preview until the paid Sprites and Vercel
live run on a stable binary is complete. The "New
environment…" wizard SHALL offer only the kinds the current channel allows:
`local`, `ssh`, `sprites` and `vercel` on stable (SSH added by `ship-ssh-clientserver-on-stable`).

#### Scenario: Fleet runs on stable

- **WHEN** the user runs `thegn fleet list` in the stable channel
- **THEN** it lists Sprites and Vercel sandboxes and does not exit with the
  dev-channel error

#### Scenario: Wizard offers stable kinds only

- **WHEN** the user opens "New environment…" in the stable channel
- **THEN** the kind cycle contains only `local`, `ssh`, `sprites` and `vercel`
