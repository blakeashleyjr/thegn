Verdict: done

## Fixed

- `crates/thegn-core/src/harness.rs`: `codex_provider_sandbox_command` now removes Codex's long `--config` / `--config=` sandbox overrides and attached short `-sVALUE` sandbox flags, while it keeps unrelated `-c=...` config overrides; the pre-existing attached `-csandbox_mode=...` and `-c=sandbox_mode=...` removals still apply. `shell_words_with_spans` now treats unquoted shell operators (`| & ; < > ( )`) as token boundaries, so selector removal no longer deletes attached redirections or separators. `codex_provider_sandbox_rewrites_config_forms_and_keeps_other_config` and `codex_provider_sandbox_preserves_attached_redirections_and_prompt` cover these.
- `crates/thegn-core/src/help/markdown.rs`: `table_cells` stripped a trailing escaped `\|` as an outer pipe and dropped a trailing backslash, so final cells lost literal characters; `escaped_final_pipe_and_trailing_backslash_stay_in_the_cell` covers the cell parser. The escape-parity check now uses `is_multiple_of(2)` to satisfy Clippy's `manual_is_multiple_of` lint.
- `crates/thegn-core/src/help/markdown.rs`: the table row loop consumed any following line containing `|`, including a blockquote or other block start, instead of ending the table; `table_stops_before_another_block_with_a_pipe` covers block precedence after a table.
- `openspec/specs/help/spec.md`: added the markdown-table requirement and scenarios for preserving a trailing backslash or final escaped pipe and ending a table before a pipe-containing blockquote.

## Tests

Static expectations from reading the code; the lane did not execute any tests.

- `harness::tests::codex_provider_sandbox_rewrites_config_forms_and_keeps_other_config`: before the fix, `--config 'sandbox_mode=...'`, `--config=...`, and `-sdanger-full-access` left a conflicting sandbox selector, and unrelated `-c=model_reasoning_effort=high` was deleted; after the fix the sandbox selectors are replaced and unrelated configs remain. The attached `-csandbox_mode=...` and `-c=sandbox_mode=...` cases already passed before the fix and protect existing behavior.
- `harness::tests::codex_provider_sandbox_preserves_attached_redirections_and_prompt`: before operator tokenization, `-sread-only>run.log` and `--config 'sandbox_mode="read-only"'>run.log` were removed whole, losing `>run.log`; after the fix both rewrite to `codex exec -c 'sandbox_mode="danger-full-access"' >run.log pwd`, preserving the selector replacement, redirection, and prompt.
- `markdown::tests::escaped_final_pipe_and_trailing_backslash_stay_in_the_cell`: before the fix, trailing `\` and final escaped `\|` cells lost characters; after the fix the cell parser keeps them.
- `markdown::tests::table_stops_before_another_block_with_a_pipe`: before the fix, a following quote line containing `|` became a table row; after the fix it parses as a separate quote block.

## Findings

### Help config-reference headings can expose a table-header wikilink when the title has a backtick

Severity: low. `crates/thegn-core/src/help/config_ref.rs:314`.

A quoted TOML table header such as `["x` [[actions]]"]` becomes the Markdown heading ``## `["x` [[actions]]"]` ``. The backtick in the header closes the code span early, so the inline parser turns `[[actions]]` into a `LinkTarget::Page` instead of rendering it literally, violating the generated-reference guarantee and adding a dangling/internal link. Suggested fix: render the title with a code span that cannot be closed by its content (for example a double-backtick span when the title contains a backtick, with a safe fallback when it contains two), or otherwise neutralize inline markup in the title.

### Prose mentions can escape escaping by spanning two lines of a paragraph

Severity: low. `crates/thegn-core/src/help/config_ref.rs:27`.

`escape_wikilinks` runs per physical line, but Markdown joins consecutive prose lines into one paragraph before inline parsing. A generated comment block containing `# see [[actions` on one line and `# ]]` on the next yields the paragraph text `see [[actions ]]`, which parses as a page link to `actions` even though neither line was wrapped. Suggested fix: escape mentions over a whole contiguous prose paragraph (or escape every unclosed `[[` at line ends) using the same parser probe.

### Provider-VM Codex sandbox rewrite is skipped when an environment override wraps the command in `/bin/sh -lc`

Severity: medium. `crates/thegn-host/src/agent.rs:7991-8006` (called at line 8013), interacting with `crates/thegn-core/src/harness.rs:583`.

For a remote placement with a nonempty `extras.env`, `compose_spec` wraps the command as `cd <cwd> && exec env K=V /bin/sh -lc '<cmd>'` (with the optional `cd` when a working directory is also set), putting the whole command inside one shell-quoted argument before calling `codex.provider_sandbox_command(&cmd)`. The tokenizer then sees `/bin/sh`, `-lc`, and the quoted command as one word, finds no `codex exec` pair, and silently returns `None`, leaving Codex's nested sandbox enabled on a confirmed provider VM. A working-directory override alone produces `cd <cwd> && { codex exec ...; }`, which leaves the `codex` and `exec` tokens visible and does not fail this way. Suggested fix: apply the provider sandbox rewrite before composing the remote shell wrapper, or have the harness unwrap a recognized `/bin/sh -lc` command.

## Checked

- Read `crates/thegn-core/src/harness.rs`, `heal.rs`, `heavy_gate.rs`, and all of `help/{mod,frontmatter,markdown,registry,config_ref}.rs` plus the relevant callers/tests; heal backoff indexing, heavy-gate policy, frontmatter folding/duplicates, registry validation/TOC cycle recovery, and config-reference section extraction looked sound.
- Checked Codex rewrite spans/removal ordering, the new shell-operator token boundaries, markdown table cell/row parsing, and the updated help spec requirements.
- Ran the lane ratchet script: no `ERROR` mentions the changed files; the script reports 716 pre-existing unrelated stale-ratchet errors across the integration branch.
- Did not edit `CHANGELOG.md`, `Cargo.lock`, or version numbers; did not run cargo/rustc/just/nix builds or tests per lane rules.
