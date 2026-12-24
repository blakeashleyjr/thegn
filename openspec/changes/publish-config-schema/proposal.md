# Publish the config schema

## Why

THE-3989 (SR-31): the config schema existed only as `thegn config schema`
output, so editors could not find it, and nothing checked that a generic
validator agrees with the loader. It did not: the generated `enum` lists
omitted accepted aliases, so the shipped example failed its own schema, and two
defaults embedded the generating user's home directory. The MCP endpoint
generated its own copy with the same defects.

## What Changes

- Commit `docs/api/config-v1.json`, pinned by a snapshot test.
- `thegn config schema` prints the same document: aliases are listed as
  accepted values, reserved kinds are left out, and path defaults are spelled
  with `~`.
- The MCP `thegn://config/schema` resource serves the same document, and the
  MCP docs router masks the config it is given instead of trusting its caller.
- The example and starter configs carry a `#:schema` line.
- `just lint` validates both files against the committed schema with taplo.

## Known limit

JSON Schema compares enumerated strings literally. thegn trims and lowercases
them first, so an editor rejects some spellings that thegn accepts, such as
`" OFF "`. The editor guidance says so.

## Not covered: the capabilities

THE-3989 also asks for `config`, `theme` and `keymap` capabilities. No ids are
agreed, so none are added here. The ids in the issue break the capability id
grammar: `config`, `theme` and `keymap` are singular, `set` is a banned synonym,
and `unset`, `schema`, `explain`, `validate` and `reload` are outside the closed
verb set. The violator allowlist only shrinks and ids are never renamed, so the
issue owner has to choose the ids or change the grammar first. Until then the
MCP `get_config` and `explain_config` tools stay outside the catalog.
