Verdict: implementation-ready

## Fixed

- `crates/thegn-core/src/harness.rs`: `codex_provider_sandbox_command` ignored Codex's long `--config` / `--config=` sandbox override forms and attached short `-sVALUE` forms, leaving conflicting sandbox modes, and it also removed unrelated `-c=...` config overrides; `codex_provider_sandbox_rewrites_config_forms_and_keeps_other_config` covers all of these.
- `crates/thegn-core/src/help/markdown.rs`: `table_cells` stripped a trailing escaped `\|` as an outer pipe and dropped a trailing backslash, so final cells lost literal characters; `escaped_final_pipe_and_trailing_backslash_stay_in_the_cell` covers the cell parser.
- `crates/thegn-core/src/help/markdown.rs`: the table row loop consumed any following line containing `|`, including a blockquote or other block start, instead of ending the table; `table_stops_before_another_block_with_a_pipe` covers block precedence after a table.

## Tests

- `harness::tests::codex_provider_sandbox_rewrites_config_forms_and_keeps_other_config`: fails before the fix for `--config 'sandbox_mode=...'`, `--config=...`, attached `-c...`, attached `-s...`, and `-c=<unrelated>`, passes after.
- `markdown::tests::escaped_final_pipe_and_trailing_backslash_stay_in_the_cell`: fails before the fix for trailing `\` and final escaped `\|` cells, passes after.
- `markdown::tests::table_stops_before_another_block_with_a_pipe`: fails before the fix because a following quote line containing `|` became a table row, passes after.

## Findings

### Help config-reference headings can expose a table-header wikilink when the title has a backtick

Severity: low. `crates/thegn-core/src/help/config_ref.rs:314`.

A quoted TOML table header such as `["x` [[actions]]"]` becomes the Markdown heading ``## `["x` [[actions]]"]` ``. The backtick in the header closes the code span early, so the inline parser turns `[[actions]]` into a `LinkTarget::Page` instead of rendering it literally, violating the generated-reference guarantee and adding a dangling/internal link. Suggested fix: render the title with a code span that cannot be closed by its content (for example a double-backtick span when the title contains a backtick, with a safe fallback when it contains two), or otherwise neutralize inline markup in the title.

### Prose mentions can escape escaping by spanning two lines of a paragraph

Severity: low. `crates/thegn-core/src/help/config_ref.rs:27`.

`escape_wikilinks` runs per physical line, but Markdown joins consecutive prose lines into one paragraph before inline parsing. A generated comment block containing `# see [[actions` on one line and `# ]]` on the next yields the paragraph text `see [[actions ]]`, which parses as a page link to `actions` even though neither line was wrapped. Suggested fix: escape mentions over a whole contiguous prose paragraph (or escape every unclosed `[[` at line ends) using the same parser probe.

### Provider-VM Codex sandbox rewrite is skipped after shell wrapping

Severity: medium. `crates/thegn-host/src/agent.rs:7989` (called at line 8013), interacting with `crates/thegn-core/src/harness.rs:583`.

For a remote placement, `compose_spec` wraps `cmd` in `cd ... && ... /bin/sh -lc '<cmd>'` when `extras.working_directory` or `extras.env` is non-empty, and only afterwards calls `codex.provider_sandbox_command(&cmd)`. A provider-VM launch whose command is `codex exec ...` with a target working directory or env override is therefore shell-quoted into one `ShellWord`, so the harness finds no `codex exec` word pair and silently returns `None`: nested Codex sandboxing is left enabled on a confirmed provider VM. Suggested fix: compute/apply the provider sandbox rewrite before composing the remote shell wrapper, or have the harness unwrap a recognized `/bin/sh -lc` command.

## Checked

- Read `crates/thegn-core/src/harness.rs`, `heal.rs`, `heavy_gate.rs`, and all of `help/{mod,frontmatter,markdown,registry,config_ref}.rs` plus the relevant callers/tests; heal backoff indexing, heavy-gate policy, frontmatter folding/duplicates, registry validation/TOC cycle recovery, and config-reference section extraction looked sound.
- Checked Codex rewrite spans/removal ordering, markdown table cell/row parsing, and the current help ratchet/spec requirements.
- Ran the lane ratchet script: the changed files produce no `ERROR`; the script reports many pre-existing unrelated stale-ratchet/new-violation errors elsewhere in this integration branch.
- Did not edit `CHANGELOG.md`, `Cargo.lock`, or version numbers; did not run cargo/rustc/just/nix builds or tests per lane rules.
