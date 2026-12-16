---
id: search-replace
title: Search & Replace
order: 10
actions: [search-replace-open]
---

# Search & Replace

Project-wide find **and change**. `Ctrl-Shift-H` opens the Search & Replace
surface — a focusable overlay, not a panel — for the active worktree. The
JetBrains keymap preset also opens it with `Ctrl-Shift-F`. It streams
matches as you type and applies replacements through one guarded, atomic write
path with a per-match preview.

| Key            | Action                                             |
| -------------- | -------------------------------------------------- |
| `Ctrl-Shift-H` | open the Search & Replace surface                  |
| `Tab`          | move between the **search** and **replace** fields |
| `↑` / `↓`      | move the selection through the results             |
| `Ctrl-t`       | toggle the selected match (or whole file) on/off   |
| `↵`            | apply the selected replacements                    |
| `Ctrl-o`       | open the selected match in `$EDITOR` at its line   |
| `Esc`          | close                                              |

You can also reach it from the command palette (the **Search & Replace** row),
which seeds it with your current `/` Content-mode query.

## Options

Toggle with `Alt` chords while the surface is open:

| Chord   | Option                                                                       |
| ------- | ---------------------------------------------------------------------------- |
| `Alt-r` | **regex** mode — capture groups `$1`, `${2}`, `$0` expand in the replacement |
| `Alt-c` | **case**-sensitive match                                                     |
| `Alt-w` | **whole-word** match                                                         |
| `Alt-s` | **structural** (AST) mode — needs `ast-grep` on `PATH`                       |
| `Alt-h` | include **hidden** files                                                     |
| `Alt-i` | ignore `.gitignore` (**no-ignore**)                                          |

Literal mode folds ASCII letters only when case-sensitive matching is off.
Literal whole-word boundaries always use ASCII `\w` characters, regardless of
the case option. Regex mode uses the regex engine's Unicode case folding and
word boundaries.

`.git/` is always excluded, symlinks out of the worktree are never followed, and
results are bounded by `[search] max_results` (a `truncated` marker shows when
the cap is exceeded). Structural search also has a 5,000 match provider bound;
when that bound is exceeded, `--apply` is refused and the query must be narrowed.

## Applying safely

Each match snapshots the line it sat on. When you apply, every file is re-read
and any match whose line **changed since the scan** is skipped and reported
(never clobbered) — so a concurrent agent edit can't be lost. Writes are
atomic (temp-then-rename, permissions preserved). A symlinked path is refused
before it is read, including a link introduced after the scan; its referent is
left untouched. On Unix the temporary copy is owner-only until its original
permissions are restored. A read-only file is reported per-file and the rest of
the batch still applies. Invalid or overlapping edit spans are reported
separately from drift. Deselected matches are left byte-identical.

## Structural rewrites

`Alt-s` selects AST mode. The overlay currently hands structural searches off to
the CLI; run `thegn search --structural` with the pattern and language options
shown by `thegn search --help`. ast-grep only **computes** matches and
replacement text (argv-only, JSON) — every write still goes through thegn's
guarded path. When the binary is absent the structural mode says so and
literal/regex search is unaffected (`thegn doctor` shows the probe).

## Headless (`thegn search`)

The same engine drives a CLI verb for scripting:

```text
thegn search <pattern> [--regex] [--case] [--word] [--glob '*.rs'] [--json]
thegn search <pattern> --replace '<tpl>'            # prints a plan (dry run)
thegn search <pattern> --replace '<tpl>' --apply    # writes via the guarded path
thegn search '<ast-pattern>' --structural --lang rust --replace '<rw>' --apply
```

`search.query` needs the read scope; `search.replace` needs write.

When more matches exist than `--max` (default `[search] max_results`) allows,
the output is marked `(truncated)` and `--apply` is refused rather than
replacing only the first matches — re-run with `--max 0` (no cap) or a larger
`--max` to replace every match.
Filesystem walk and read errors are counted in the CLI output, and the results
are marked as potentially incomplete.
Structural results have a separate 5,000 match provider bound that `--max 0`
cannot raise; narrow the structural query when that limit is reported. For
structural JSON queries, the array stays on stdout and a truncation notice goes
to stderr.
