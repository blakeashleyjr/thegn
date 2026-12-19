# Design

This change records the WS11 agent preset contract before implementation. It touches no render damage
channel, event-loop wake path, or SQLite schema; no `user_version` bump is needed.

## Preset data and layers

An agent preset is TOML data with `schema = 1`, `id`, `revision`, `[match]`, `[versions]`, `[home]`,
credentials, environment, nesting, and egress facts. It describes launch data; an agent does not require a
Rust implementation. Resolution is ordered: shipped preset, user directory file, then inline
`[agent_preset.<id>]` data. Inline data layers on the resolved preset. A user file replaces a shipped preset
wholesale and therefore MUST name `based_on`; presets are never fetched from a network. Presets apply only
to `[[agents]]` and `[[tools]]` launches, and repositories cannot supply or select preset definitions.

Every security-relevant field carries `evidence = "host" | "vendor" | "secondary" | "unverified"`.
When `verified = false`, a preset with an unverified field is report-only. The report preserves what is
known and does not imply enforcement from a declaration alone.

## Homes and executable configuration (B26)

`[home].state` names writable state subdirectories. `[[home.exec_config]]` names files or directories the
host later executes or loads; those entries are read-only or supplied through a private per-worktree shadow.
The implementation never makes the whole agent home read-write. Validation rejects a writable state or path
entry that contains executable configuration. The host never executes or loads a writable private shadow.
Missing read-only entries get valid host-created placeholders without overwriting existing files, created
once by default (O19). A private shadow is the default when an entry needs private worktree state (O25). If
a missing entry cannot be pinned, the safe fallback is a read-only home. A Landlock-only host grants only
state subdirectories; if executable configuration cannot be protected, it refuses with
`ExecConfigUnprotectable` by default (O20).

This split keeps mutable agent state writable without letting a launched process rewrite host-executed
configuration. It also defines the smallest supported grants for backends that cannot make an individual
entry read-only.

## Repository clamps (B31) and nesting (B32)

Repository clamp classes are concrete: preset definitions (`agent_preset.<id>`), entry preset selectors and
argv-injection keys (`agent_preset`, `agent_preset_inject`), and sandbox preset application mode
(`[sandbox].agent_presets`) are Forbidden; minimum evidence (`[sandbox].agent_preset_min_evidence`) is a
Floor; and nesting (`[sandbox].agent_nesting`) is a Floor subject to the B32 rule below. Repository
configuration can only narrow the effective value according to its class; it cannot declare presets.
`RepoConfigFile` gains no preset field, and `config validate --strict` reports `agent_preset` in a repository
overlay as forbidden because preset data can bind credential paths.

One engine, `plan_agent_launch`, decides nesting, and makes that decision only when the selected outer
backend actually supports nesting. `[sandbox].agent_nesting` accepts `auto | outer-only | both` and defaults
to `auto`. The separate trusted permission `[sandbox.linux].nested_sandbox = "allow"` is required before a
repository request for `both` can take effect. Without it, that repository request resolves to `auto` and
emits a `ClampEvent`. Repository configuration for `[sandbox.linux].nested_sandbox` may request only `deny`.
Nested user namespaces come only from the engine's `nested` output.

## Sandbox posture and reporting (B1)

An agent's own sandbox (for example, Codex's) is disabled only when the outer sandbox is enforced and
verified for the launch. Approval-bypass flags are never injected. The only user nesting knob is
`[sandbox] agent_nesting`.

The launch exposure report states no stronger claim than the backend's enforcement manifest and the
available truth words permit. `standard` remains an accident guard, not a security boundary. In particular,
requested settings, preset declarations, or a selected backend name are not proof of enforcement.

## Login sync and sealed managed-account homes

For a matched preset, the critical files uploaded for provider login sync come from preset data rather than
a hard-coded list. Unmatched agents retain the `harness::HomeSpec.auth_files` fallback. The managed-account
scenarios are appended to WS02's existing “Sealed profiles hide the host HOME” requirement in its owning
change; this change does not add a companion requirement or write a MODIFIED block on that requirement.

## Credentials

The Claude preset may pass `ANTHROPIC_API_KEY` for a non-sealed launch from the launch environment. A sealed
launch removes ambient preset credential passthrough. Sealed API-key credentials require an explicit
trusted entry secret reference through `env:` or `file:` indirection; unsupported credential modes refuse
the launch.

## Alternatives rejected

- Per-agent Rust implementations: preset behavior must remain data-only and extensible without adding code
  for every agent.
- Merging state and executable configuration into one writable home: that would allow launched agents to
  alter files the host later loads or executes.
- Letting a repository define presets or independently enable nested user namespaces: preset definitions
  can bind credentials, and repository input is not trusted to make those grants.
- Disabling the agent sandbox based on request or configuration alone: the outer boundary must be enforced
  and verified first.
- Reporting selected or requested posture as observed enforcement: reports must stay within manifest and
  evidence limits.
