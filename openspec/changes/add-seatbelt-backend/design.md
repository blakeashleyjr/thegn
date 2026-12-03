# Design

The SBPL writer lives in `thegn-core/src/seatbelt_sbpl.rs` and has no target
conditionals or platform dependencies. It owns a closed operation table,
ordered rules, literal quoting, and deterministic output. It rejects an
unfiltered `network-outbound` rule at serialization time.

The existing plugin policy keeps its base and network rules while delegating
read and write path blocks to this writer. Dynamic paths continue to use the
plugin backend's escaped inline spelling so this refactor does not change
plugin profile behavior.

The full pane policy is deliberately gated on the WS05-P0-06 evidence record.
That record chooses behavior for parameterized profiles, tty access,
firmlink spellings, home links, and IP-only network rules. Path planning and
`SandboxSpec` lowering must not encode those choices before the record exists.
