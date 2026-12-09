# Add a shared Seatbelt SBPL generator

Linear: THE-3025

## Impact

- **Roadmap:** [group BB, item 763](../../../tasks.md#L1655).

## Why

The macOS plugin sandbox currently owns an SBPL string builder in
`thegn-svc`, while pane sandboxing needs a target-independent policy writer in
`thegn-core`. Keeping the writer in core gives Linux builds and tests the same
policy serialization path without adding platform dependencies.

## What changes

1. Add a pure SBPL operation vocabulary, literal handling, deterministic rule
   rendering, and a guard against unfiltered `network-outbound` rules in
   `thegn-core`.
2. Route the complete plugin profile through the core writer while preserving
   its system grants, network behavior, escaped paths, and validation.
3. After the WS05-P0-06 on-device decision record exists, add path resolution,
   `SandboxSpec` lowering, pane tty binding, full network policy, Linux golden
   profiles, and pane launch integration.

The latter work depends on the Seatbelt primitive decisions recorded by
WS05-P0-06. Until that evidence exists, this change only implements the
independent writer foundation.
