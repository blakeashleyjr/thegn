Verdict: done

Security hunt over `crates/thegn-core/src/config_theme.rs`, `config_ui.rs` and
`config_tests_coverage.rs` on `tg/lanes-base`. One confirmed test-time
trust-boundary defect was fixed; one documented-versus-actual mismatch is
reported below.

## Fixed

- `crates/thegn-core/src/config_tests.rs:1010` (`tmpdir` helper used by
  `config_tests.rs` and `config_tests_coverage.rs`): the helper built a
  predictable `tg-cfg-<pid>-<tag>` path under the shared system temp directory,
  deleted it best-effort and then called `create_dir_all`, so another local
  user could pre-create that path with a `c.toml` symlink and make fixture
  writes truncate a file owned by the test user. `tmpdir` now uses
  `tempfile::Builder::new().prefix(...).tempdir().unwrap().keep()` to
  atomically create a fresh private (0700), randomly named directory, keeping
  the existing `PathBuf` return type and per-test cleanup. Regression test:
  `tmpdir_same_tag_creates_distinct_dirs` requests two directories with the
  same tag, writes a sentinel in the first, and asserts the paths differ and
  the sentinel survives the second creation.

## Findings

### Harness-worktree sidebar settings are parsed and documented but have no effect
- Severity: low
- Where: `crates/thegn-core/src/config_ui.rs:11-16` (`HarnessWorktrees`), `:26`
  (`[sidebar] harness_worktrees`), `:416-419` (`[ui] sidebar_harness_worktree_patterns`);
  matcher at `crates/thegn-core/src/agent_worktree.rs:14`; example at
  `config/config.toml.example:277-280`.
- How it goes wrong: set `[sidebar] harness_worktrees = "hide"` and
  `[ui] sidebar_harness_worktree_patterns = ["branch:agent/pi-*"]`. Both load without a
  warning, but nothing reads them: `rg` finds no use of `.harness_worktrees`,
  `sidebar_harness_worktree_patterns` or `agent_worktree::matches` outside the config
  module, its tests, the schema pins and the matcher's own tests. `SidebarDisplay::from_config`
  (`crates/thegn-host/src/sidebar_view.rs:137-168`) copies `emphasize` and
  `inactive_workspaces` from `[sidebar]` but not `harness_worktrees`. Harness worktrees the
  user asked to hide stay listed, and the field doc ("Group detected harness worktrees, hide
  them, or show them inline", default `group`) describes behaviour that does not exist.
  The implementation and documentation work is already tracked in
  `openspec/changes/group-harness-worktrees/tasks.md:5-10`, so no duplicate issue is needed
  unless that change is dropped.
- Suggested fix: wire `agent_worktree::matches` into the host sidebar row build (classify
  rows, then apply group/hide/show the way `sidebar_external_worktrees` does) as part of
  `group-harness-worktrees`, or, until that lands, drop the two keys from the example
  config and mark them reserved so `config validate` reports them.

## Checked

`config_theme.rs` (all `config_enum!` types, `ThemeColors`, `ThemeHues`), `config_ui.rs`
(every enum, `parse_entry`, `DetailField`, `UiConfig` and its resolvers) and
`config_tests_coverage.rs`, with these callers, and found them sound: `[ui]`/`[theme]`
cannot be set from a repo-root `.thegn.*` overlay (`RepoConfigFile` in `config_repo.rs` has
no such sections), so every value here comes from the user's own config, env or `--set`;
free-form strings (`sidebar_icon_*`, badge templates, `sidebar_other_group_label`, plugin
field text) are sanitised at the paint boundary (`seg.rs:203` `chrome_safe_text`, plus
`display_cell` on labels and badges); theme colours only reach the palette through
`theme_resolve::parse_hex_rgb` (hex digits only); enum and detail-field warnings
debug-escape the value and go through the bounded, de-duplicated `config_diagnostics` sink;
`plugin:<id>/<field>` ids are length- and charset-limited and only compared for equality,
never used as a path; `sidebar_width` and `sidebar_wide_ratio` are clamped in
`layout::set_sidebar_width_cfg` (NaN falls back to the default); `sidebar_finished_pipeline_days`
is widened to `i64` before multiplying; `ui.language` is parsed as a locale tag, not a path;
the `expand_env_ref` file-secret tests cover world-readable, hard-linked and oversized files
and use `tempfile` directories with no real host names. After this pass, `tmpdir` also uses
`tempfile` for fresh private randomly named directories.
