# Publish the config schema

## Why

THE-3989 (SR-31): the config schema existed only as `thegn config schema`
output, so editors could not find it, and nothing checked that a generic
validator agrees with the loader. It did not: the generated `enum` lists
omitted accepted aliases, so the shipped example failed its own schema, and two
defaults embedded the generating user's home directory.

## What Changes

- Commit `docs/api/config-v1.json`, pinned by a snapshot test.
- `thegn config schema` prints the same document: aliases are listed as
  accepted values and path defaults are spelled with `~`.
- The example and starter configs carry a `#:schema` line.
- `just lint` validates both files against the committed schema with taplo.

## Out of scope

- The `config`, `theme` and `keymap` capabilities. Their proposed ids break the
  capability id grammar, so they wait on a naming decision.
