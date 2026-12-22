# Add data driven agent presets and split agent homes

## Why

Agent launches need a reviewable contract for preset data, credential binding, and the files an agent can
write or execute. Without that contract, credentials can be tied to repository-controlled config, mutable
agent state can overlap with executable configuration, and nested sandboxes can report stronger isolation
than the outer boundary enforces. This change records the agent preset and home model before implementation.

## What Changes

- Define versioned, data-only agent presets with shipped, user-file, and inline layers; no preset is fetched
  from the network and no per-agent Rust implementation is introduced.
- Require field-level evidence and report-only handling for presets with unverified security fields.
- Keep preset definitions out of repository config and split agent homes into writable state and read-only
  executable configuration, using per-worktree private shadows where required.
- Specify the shared nesting decision, outer-boundary condition for disabling an agent's own sandbox, and
  truthful exposure reporting.
- Make provider login sync take its critical-file list from preset data and add the agent preset help page.

## Non-goals

- Implementing the preset parser, launch engine, verification store, help page, or any other code.
- Changing requirements owned by WS02, including its sealed-profile host-home requirement; this change only
  appends managed-account scenarios to that requirement.
- Specifying sandbox Git pins, Git integrity, terminal channels, host execution, sandbox explanation,
  egress levels, private workspaces, or sandbox escalation.

## Impact

- **Roadmap:** `tasks.md` group BB, “Sandbox + remote programme,” item 763 (the programme group row created
  by WS00-P0-03).
- **Programme items:** WS11-P1-02, P1-03, P1-04, P1-05, P1-06a, P1-06b, P1-06c, P1-07, P1-08, and
  WS11-P2-01, P2-02, P2-03, P2-04, P2-05, P2-06, P2-07, P2-08.
- **Archive:** end of W4, after WS11-P2-06 and P2-07. At archive, rebase any MODIFIED delta on the current
  spec; do not modify the WS02-owned sealed-profile requirement.
- **Schema and runtime:** none in this docs-only change.
