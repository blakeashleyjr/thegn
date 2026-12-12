# System diagnostics discovery

THE-2536 makes public support diagnostics discoverable from the System screen
and command palette. The current slice routes `keys list`, `keys validate`,
`keys hints`, `logs tail`, and `logs count` to the existing typed System views.
Palette selection navigates in-process and never executes the CLI.

The complete issue remains open: Doctor report presentation and the confirmed,
explicit-destination `doctor bundle` flow still need implementation and isolated
fixtures. See the task ledger and [CLI/UI inventory](../../../docs/cli-ui-inventory.md#the-2536-remaining-work).
