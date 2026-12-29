# The exact source the package build depends on.
#
# This is an ALLOWLIST, and that is the whole point. It used to be a denylist
# (drop `target/`, `result/`, `.direnv/`, `.git/`), which meant every unrelated
# file fed the derivation hash: a CHANGELOG tweak, a workflow edit, an openspec
# change, a new muse spec. Each of those forced a full rebuild of ~600
# dependency crates plus `thegn` plus the musl bridge — the better part of an
# hour of CI for a docs commit, even with a warm store cache. Measured: touching
# `README.md` produced a different `.drv`.
#
# Everything cargo compiles, or the binary `include_str!`s, must be listed here.
# The non-obvious entries are load-bearing:
#   - `README.md`                     ← crates/thegn-host/src/cmd/mcp.rs
#   - `extensions/skills/mq/SKILL.md` ← crates/thegn-host/src/mq_assets.rs
#   - `config/**`                     ← thegn-core file_manager/yazi.rs + help/config_ref.rs
#   - `docs/help/**`, `docs/cli.md`   ← thegn-host help pages
#   - `docs/api/**`                   ← thegn-core tests/plugin_api_wire.rs snapshot
#   - `LICENSE-MIT`, `LICENSE-APACHE` ← installed package license texts
#   - `instance-layout.txt`           ← crates/thegn-core/src/instance.rs
#
# If you add an `include_str!` that reaches outside `crates/`, add its path here
# or the sandboxed build fails with a missing file. Prefer whole directories
# over individual files so a new sibling doesn't silently break the build.
#
# An `include_*!` reached only from `#[cfg(test)]` code goes in `testRoots`, not
# `roots` (test/nix_metadata_test.py enforces both).
{
  lib,
  # Also keep `testRoots`, for checks that compile test code.
  withTests ? false,
}: let
  roots = [
    "Cargo.toml"
    "Cargo.lock"
    "LICENSE-MIT"
    "LICENSE-APACHE"
    ".cargo"
    "crates"
    "vendor/termwiz" # Cargo.toml patches termwiz to this path dependency.
    "vendor/alacritty_terminal" # Likewise alacritty_terminal (wasm-portable `pty` feature).
    "config"
    "extensions"
    "nix/batteries.nix"
    "docs/help"
    "docs/cli.md"
    "docs/api"
    "README.md"
    "examples/plugins"
    "test/fixtures/automation/autopilot_issue_matched.json"
    "test/network-dependency-ratchet.txt"
    "test/surface-gaps-ratchet.txt"
    "test/action-routes.tsv" # crates/thegn-proto/src/action_authz.rs include_str!
    "test/tui-default-chords.tsv" # GUI keymap parity and host-side generated-table ratchet.
    "test/mutating-verbs.tsv" # crates/thegn-svc/src/control/routes.rs include_str!
    "test/api-bypass-ratchet.txt"
    "test/frontend-db-ratchet.txt"
    "test/frontend-git-ratchet.txt"
    "test/cli-direct-connect-ratchet.txt"
    "test/gui-direct-io-ratchet.txt"
    "test/gui-route-literal-ratchet.txt"
    "instance-layout.txt" # crates/thegn-core/src/instance.rs include_str!
  ];
  # Read only by `#[cfg(test)]` code. The package build (doCheck = false) never
  # compiles that code, so these stay OUT of the package hash: delivery/*.json
  # alone changes hundreds of times a month. `checks.clippy` compiles
  # --all-targets and opts in with `withTests = true`.
  testRoots = [
    "delivery/index.json"
    "delivery/issues.json"
    "docs/extending/plugin.md"
    "docs/superpowers/specs/control-api.md"
    "examples/plugins"
    "test/fixtures/automation/autopilot_issue_matched.json"
    "test/network-dependency-ratchet.txt"
    "test/support" # `#[path]` test modules in thegn-svc and thegn-host
    "test/surface-gaps-ratchet.txt"
    "test/view-invalidation-ratchet.txt"
  ];
  allRoots = roots ++ lib.optionals withTests testRoots;
  # Keep a path when it IS an allowed root, lives under one, or is a parent on
  # the way to one — nix has to descend `docs/` to reach `docs/help`.
  keep = rel:
    lib.any (
      r:
        rel
        == r
        || lib.hasPrefix (r + "/") rel
        || lib.hasPrefix (rel + "/") r
    )
    allRoots;
in
  root:
    lib.cleanSourceWith {
      src = root;
      name = "thegn-source";
      filter = path: _type: keep (lib.removePrefix (toString root + "/") (toString path));
    }
