# Design

The SBPL writer lives in `thegn-core/src/seatbelt_sbpl.rs` and has no target
conditionals or platform dependencies. It owns a closed operation table,
complete deny-default profiles, ordered rules, typed filters, validated
parameter keys, literal escaping, and deterministic output. It rejects empty
operation lists and unfiltered `network-outbound` rules at serialization time.

The plugin policy renders its base grants, path grants, and network rules
through the shared writer. Full-profile golden fixtures pin the escaped path
form, write grants, and both network modes. A Linux syntax lint checks the
writer's emitted SBPL subset without claiming to replace macOS validation.

The full pane policy is deliberately gated on the WS05-P0-06 evidence record.
That record chooses behavior for parameterized profiles, tty access,
firmlink spellings, home links, and IP-only network rules. Path planning and
`SandboxSpec` lowering must not encode those choices before the record exists.
