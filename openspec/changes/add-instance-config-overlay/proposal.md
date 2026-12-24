# Share workspace config between instances with a per-instance overlay

Linear: THE-4037

## Why

The dev instance's config was a one-shot copy of the stable config, so it
drifted: a key added to the stable file never reached dev, and the missing
`[project.thegn] repo_path` caused a repeating overlay toast. Both instances
also stored secrets under the one keyring service `thegn`.

## What Changes

- A second instance (one whose `THEGN_CONFIG_DIR` is not the shared config
  dir) with an `overlay.toml` in its config dir reads the shared
  `<config home>/thegn/config.toml` as its base and merges the overlay over it.
  Overlay keys win. Admission, the tolerant loader, `config explain` and the
  theme loader all follow this rule.
- `Config::path()`, the file config writers edit, is the overlay for such an
  instance, so dev writes stay dev-only.
- The keyring service is keyed on the instance: `thegn-dev` for a second
  instance, `thegn` otherwise (including stable opened with
  `THEGN_CHANNEL=dev`).
- `scripts/devel-launch.sh` writes the overlay and migrates an old full dev
  `config.toml` to `config.toml.pre-overlay`, carrying its instance keys and
  printing every key it dropped.

## Non-goals

- Migrating existing dev secrets from service `thegn` to `thegn-dev`.
- Watching the shared file for live reload from the dev instance.
