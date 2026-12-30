# The source of the native GUI package (`.#thegn-gui`): the `gui/` cargo
# workspace plus exactly what it path-depends on.
#
# A SEPARATE filter from `nix/source.nix`, on purpose, in both directions:
# `gui/` is not in that allowlist, so GUI edits never rebuild `thegn`; and the
# TUI's `docs/`, `config/`, `extensions/` and the rest of `crates/` are not here,
# so editing them never rebuilds the GUI.
#
# What cargo needs to see:
#   - `gui/**`                       the workspace (minus tests/web, below)
#   - `Cargo.toml` (repo root)       the ROOT workspace manifest. The four
#                                    path-depended crates write `version.workspace
#                                    = true` / `dep.workspace = true`, which cargo
#                                    resolves by walking up to this file.
#   - `crates/thegn-{proto,ui-core,term,client,media}`
#   - `vendor/alacritty_terminal`    `[patch.crates-io]` in gui/Cargo.toml
#   - `docs/help`                    the TUI's help pages, embedded by
#                                    `surfaces/help_pages.rs` (`include_str!`)
#   - `test/action-routes.tsv`       `thegn-proto`'s `action_authz` (the one shared
#                                    action -> verb route table) `include_str!`s it
#                                    in non-test code
#   - `test/tui-default-chords.tsv`  the TUI's default chords, which the help
#                                    rewrites to the GUI's (`actions/tui.rs`)
# Nothing else in those crates `include_str!`s from outside itself outside
# `#[cfg(test)]` (checked), and the bundled fonts are under
# `gui/thegn-gfx/fonts`, so there is no further entry to list. If a non-test
# `include_*!` ever reaches outside these roots, add its path here.
#
# Dropped from the hash: `tests/` directories (goldens are megabytes and the
# package does not run them), `gui/web` (the wasm shell, built by
# gui/web/build.sh) and the docs/lint files at the top of `gui/`.
{
  lib,
  # Keep `gui/web` (index.html + build.sh), which the browser bundle build needs.
  withWeb ? false,
}: let
  roots = [
    "Cargo.toml"
    "gui"
    "crates/thegn-proto"
    "crates/thegn-ui-core"
    "crates/thegn-term"
    "crates/thegn-client"
    "crates/thegn-media"
    "vendor/alacritty_terminal"
    "test/action-routes.tsv"
    "test/tui-default-chords.tsv"
    "docs/help"
  ];
  dropped = rel:
    lib.any (re: builtins.match re rel != null) ([
        "gui/target(/.*)?"
        "gui/[^/]*\\.md"
        "gui/deny\\.toml"
        "gui/\\.gitignore"
        ".*/tests(/.*)?"
      ]
      ++ lib.optional (!withWeb) "gui/web(/.*)?");
  # Keep a path when it IS a root, lives under one, or is a parent on the way
  # to one (nix has to descend `crates/` to reach `crates/thegn-term`).
  keep = rel:
    !(dropped rel)
    && lib.any (
      r:
        rel
        == r
        || lib.hasPrefix (r + "/") rel
        || lib.hasPrefix (rel + "/") r
    )
    roots;
in
  root:
    lib.cleanSourceWith {
      src = root;
      name = "thegn-gui-source";
      filter = path: _type: keep (lib.removePrefix (toString root + "/") (toString path));
    }
