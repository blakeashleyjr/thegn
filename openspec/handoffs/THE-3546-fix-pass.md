# THE-3546 fix-pass handoff

## Review decisions

The follow-up findings reproduce against the reviewed source. Background
containment now depends on the selected wrapper argv containing the shared
`--slice=thegn.slice` option. A nice-only wrapper, unchanged argv, or a
systemd scope outside that slice is reported as outside containment. LSP
required mode gates the launch before any best-effort warning is emitted.

`memory_total` percentages now follow systemd's canonical integer parser
(valid nonzero values from `1%` through `100%`; `0%` remains the disable value).
Bare byte counts must parse as `u64`. Repo byte limits are denied against a
trusted percentage ceiling because their sizes are incomparable, and the
trusted value stays in the effective limits. Explicit memory disable clears
the sticky runtime property with `MemoryHigh=infinity`, even if no other cap
is enabled.

The LSP spec and help text now describe best-effort launch outside the slice
and refusal when containment is required. The outside-slice warning follows
the containment gate.

## Regression coverage

- `background_wrapper_reports_only_shared_slice_membership_as_wrapped`
- `resolve_memory_total_normalizes_for_systemd_and_disables`
- `systemd_mem_arg_passes_a_bare_byte_count`
- `byte_clamp_accepts_two_letter_suffixes_and_explains_percent`
- `explicit_memory_total_disable_resets_sticky_memory_high_alone`

These prove wrapper selection reports actual slice membership, systemd
percentage/byte syntax is bounded, incomparable repo requests retain the
trusted ceiling and emit a denial, and explicit disable resets sticky runtime
state.

## Verification and references

`git diff --check` passed. The requested ratchet script reported ignored-result
violations in unchanged `crates/thegn-core/src/git_memo.rs` and
`crates/thegn-metrics/src/cpu_freq.rs`. No build or test commands were run due
to the lane restriction; central compilation and test execution remain
outstanding.

The per-worktree handoff path was absent from the supplied context, and
`thegn info` failed because stored hosts were unavailable. `just agent-context`
was not run because this lane prohibits `just`; this file is the repository
fallback. AgentMemory is not exposed as a tool in this session, so no memory
record could be written. The earlier implementation commit is
`2954aff015` (current fix-pass edits are uncommitted as required).

Source paths: `crates/thegn-core/src/sandbox_cpucap.rs`,
`crates/thegn-core/src/config_resolve.rs`,
`crates/thegn-host/src/handlers/startup.rs`,
`crates/thegn-host/src/lsp.rs`, `openspec/specs/lsp/spec.md`, and
`docs/help/configuration.md`.
