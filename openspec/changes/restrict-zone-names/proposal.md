# Restrict ambiguous zone names

## Why

Zone names that assignment interprets as an unassign request cannot be created
or selected as zones. Whitespace-only names also create ambiguous empty names.
Assignment outside a repository must refuse without registering a workspace.

## What Changes

- Specify rejection of whitespace-only zone names and case-insensitive `none`
  for zone creation and rename.
- Specify that assigning a path outside a Git repository leaves the workspace
  registry unchanged.

## Impact

- No flags, configuration, or persisted state change.
- The existing `-` unassign spelling remains reserved.
