# Add the pure egress policy core contract

## Summary

Specify the policy contract for the pure egress core before the WS04 P1
implementation. The contract defines one host-pattern grammar, checks resolved
destinations after DNS resolution, fixes policy precedence, versions built-in
presets, and prevents `allowlist` from selecting a direct route. P1 changes no
runtime behavior by itself.

The architecture decision D1 assigns the later proxy process to a separate
`thegn-egress` process. B11 fixes the shared vocabulary as
`EgressKind { Enforce, Translate, PortPinned, Offline, Unmanaged }`. B14 keeps
`Network::Allowlist` fail-closed by lowering it to `none` until a datapath
exists, while recording that egress was requested. B15 makes WS04 the owner of
the only egress configuration schema.

## What changes

- Add an `egress-proxy` capability contract for host patterns, destination
  guards, precedence, versioned presets, and fail-closed allowlist behavior.
- Update the sandbox contract for network modes and the repo-overlay clamp
  classifications for egress settings.
- Keep `add-sandbox-policy-engine` independent. WS00-P0-04 rewrites that
  change onto `tools.run` and launch admission; this change neither supersedes
  nor withdraws it.

## Impact

- **Roadmap:** `tasks.md` acceptance criteria 363 (per-container firewall),
  364 (egress presets), 366 (single auditable egress point), 372 (block/allow
  lists), and AJ 434 (egress consolidation and audit).
- **Programme items:** WS04-P1-01 through WS04-P1-09 implement this contract.
- **Preset vocabulary:** the built-in versioned identifiers are `agent@1`,
  `development@1`, and `unrestricted@1`. User-facing names are `offline`
  (`network = "none"`), `agent`, `development`, `custom:<name>`,
  `unrestricted`, and `direct` (`nat`/`host`, interactive panes only).

## Non-goals

- Implementing the policy core, proxy process, or datapath.
- Defining how the host-pattern module is built or how the proxy runs.
- The WS04 P2, P3, or P4 changes.
- Rewriting `add-sandbox-policy-engine`; WS00-P0-04 owns that work.
