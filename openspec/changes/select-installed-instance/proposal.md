# Select and execute an installed thegn instance safely

Linear: THE-2977

## Why

The CLI now supports selecting stable or dev before startup and running a
command with an instance-scoped environment. The implementation needs one
shared resolver contract and safe handoff semantics so selectors, hooks and
credential cleanup cannot drift across entry points.

## What Changes

- Resolve installation paths and the instance environment through the core
  contract, with host discovery for the stable executable.
- Bind stable config and state roots, preserve the caller's runtime directory,
  and keep dev-only migration behavior scoped to dev.
- Run `instance exec` operands as a program plus native argv, with no implicit
  shell fallback, and report unavailable selected binaries as exit 3.
- Reject schema-mismatched selected commands before migration and allow the
  selector alongside global options while refusing duplicates before handoff.
- Apply the profile credential cleanup policy to both child execution and
  `instance env --unset`.

## Non-goals

- Add new instance names or configurable instance roots.
- Change release installation or Home Manager package behavior.
