//! `thegn search` — workspace-wide search & replace from the CLI (THE-5).
//!
//! The headless projection of the `search.query` / `search.replace` catalog
//! rows. Query mode prints matches (JSON with `--json`); `--replace <tpl>`
//! prints a plan (dry run, scooter's `--no-tui` analogue); adding `--apply`
//! performs the replacement through the SAME guarded write path
//! (`crate::search_apply::apply`) the overlay uses. `--structural` routes
//! through the ast-grep seam (rewrites still land via the guarded path).

use anyhow::bail;
use thegn_core::outln;
use thegn_core::search_replace::{
    Edit, FileApplyResult, SearchMode, SearchSpec, SpanEdit, StructuralMatch, StructuralSpec,
    WalkFilter, render_after_line,
};
use thegn_core::terminal_text::display_text;

use crate::search_apply::{self, FileEdits};

/// `thegn search <pattern> [flags]`.
#[derive(clap::Args, Clone, Debug)]
pub struct Args {
    /// The search pattern (literal by default; a regex with `--regex`; an
    /// ast-grep AST pattern with `--structural`).
    pub pattern: String,
    /// Interpret the pattern as a regex (capture groups expand in `--replace`).
    #[arg(long)]
    pub regex: bool,
    /// Case-sensitive match (default: case-insensitive).
    #[arg(long, short = 's')]
    pub case: bool,
    /// Whole-word match only.
    #[arg(long, short = 'w')]
    pub word: bool,
    /// Include-glob (repeatable). If any are given, only matching paths search.
    #[arg(long = "glob", short = 'g')]
    pub glob: Vec<String>,
    /// Exclude-glob (repeatable). Always wins over includes.
    #[arg(long = "exclude", short = 'x')]
    pub exclude: Vec<String>,
    /// Descend hidden files/dirs (dotfiles).
    #[arg(long)]
    pub hidden: bool,
    /// Do not honor `.gitignore` (`.git/` is still excluded).
    #[arg(long = "no-ignore")]
    pub no_ignore: bool,
    /// Structural (AST) search via the ast-grep seam.
    #[arg(long = "structural", visible_alias = "sg")]
    pub structural: bool,
    /// Language for structural search (`rust`, `ts`, …). Empty ⇒ inferred.
    #[arg(long, default_value = "")]
    pub lang: String,
    /// Replacement template. Prints a plan (dry run) unless `--apply` is given.
    #[arg(long)]
    pub replace: Option<String>,
    /// Actually write the replacement (through the guarded path). Requires
    /// `--replace`.
    #[arg(long, requires = "replace")]
    pub apply: bool,
    /// Machine-readable JSON output (query mode).
    #[arg(long)]
    pub json: bool,
    /// Cap on results / matches (default: `[search] max_results`).
    #[arg(long)]
    pub max: Option<usize>,
    /// The worktree to search (default: `$THEGN_WORKTREE` / the cwd's git root).
    #[arg(long)]
    pub path: Option<String>,
}

pub fn run(cfg: &thegn_core::config::Config, args: Args) -> anyhow::Result<()> {
    let root = super::resolve_worktree(args.path.clone());
    let max = args.max.unwrap_or(cfg.search.max_results);
    let filter = WalkFilter {
        include_globs: args.glob.clone(),
        exclude_globs: args.exclude.clone(),
        respect_gitignore: !args.no_ignore && cfg.search.respect_gitignore,
        include_hidden: args.hidden || cfg.search.include_hidden,
    };

    if args.structural {
        run_structural(cfg, &root, &args, max)
    } else {
        run_textual(&root, &args, &filter, max)
    }
}

// ── Textual tier ────────────────────────────────────────────────────────────

fn run_textual(
    root: &std::path::Path,
    args: &Args,
    filter: &WalkFilter,
    max: usize,
) -> anyhow::Result<()> {
    let mode = if args.regex {
        SearchMode::Regex
    } else {
        SearchMode::Literal
    };
    let spec = SearchSpec {
        query: args.pattern.clone(),
        mode,
        case_sensitive: args.case,
        whole_word: args.word,
    };
    let (matches, truncated, skipped_errors) =
        crate::search_worker::search_collect(root, &spec, filter, max)
            .map_err(|e| anyhow::anyhow!(e))?;

    let Some(tpl) = &args.replace else {
        // Query mode.
        print_query(&matches, truncated, skipped_errors, args.json)?;
        return Ok(());
    };

    // Replace mode: build line edits grouped by file.
    let mut by_file: std::collections::BTreeMap<String, Vec<Edit>> =
        std::collections::BTreeMap::new();
    for m in &matches {
        by_file
            .entry(m.path.clone())
            .or_default()
            .push(Edit::from_match(m, tpl, mode));
    }

    if !args.apply {
        // Dry run: print the plan with before/after previews.
        print_plan_textual(&matches, tpl, mode, truncated);
        if truncated {
            outln!("{}", truncation_hint(max));
        }
        print_skipped_errors(skipped_errors);
        return Ok(());
    }
    refuse_truncated_apply(truncated, max)?;

    let files: Vec<(String, FileEdits)> = by_file
        .into_iter()
        .map(|(p, e)| (p, FileEdits::Line(e)))
        .collect();
    let report = search_apply::apply(root, files);
    outln!("{}", report.summary_line());
    print_skipped_errors(skipped_errors);
    for f in &report.files {
        if let Some(err) = &f.error {
            outln!("  ! {}: {}", display_text(&f.path), display_text(err));
        }
    }
    Ok(())
}

// ── Structural tier ─────────────────────────────────────────────────────────

fn run_structural(
    cfg: &thegn_core::config::Config,
    root: &std::path::Path,
    args: &Args,
    max: usize,
) -> anyhow::Result<()> {
    let Some(provider) = crate::structural::provider(cfg.search.structural) else {
        bail!(
            "structural search is disabled or unavailable (`[search] structural = \"{}\"`)",
            cfg.search.structural.as_str()
        );
    };
    let spec = StructuralSpec {
        pattern: args.pattern.clone(),
        lang: args.lang.clone(),
        rewrite: args.replace.clone(),
    };

    let matches = if args.replace.is_some() {
        provider
            .rewrite(root, &spec)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
    } else {
        provider
            .search(root, &spec)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
    };
    run_structural_results(root, args, max, matches)
}

fn run_structural_results(
    root: &std::path::Path,
    args: &Args,
    max: usize,
    matches: Vec<thegn_core::search_replace::StructuralMatch>,
) -> anyhow::Result<()> {
    let provider_truncated = matches.len() > crate::structural::MAX_STRUCTURAL_MATCHES;
    let matches: Vec<_> = matches
        .into_iter()
        .take(crate::structural::MAX_STRUCTURAL_MATCHES)
        .collect();
    let (matches, cli_truncated) = cap_matches(matches, max);
    let truncated = provider_truncated || cli_truncated;

    let Some(_tpl) = &args.replace else {
        // Query mode.
        if args.json {
            super::emit_json(&matches)?;
            if truncated {
                thegn_core::msg::write_stderr_line(&structural_truncation_hint(
                    provider_truncated,
                    max,
                ));
            }
        } else {
            for m in &matches {
                let text = m.text.replace('\n', "⏎");
                outln!(
                    "{}:{}: {}",
                    display_text(&m.path),
                    m.line,
                    display_text(&text)
                );
            }
            outln!(
                "{} match(es){}",
                matches.len(),
                if truncated { " (truncated)" } else { "" }
            );
            if truncated {
                outln!("{}", structural_truncation_hint(provider_truncated, max));
            }
        }
        return Ok(());
    };

    if args.apply {
        if provider_truncated {
            return Err(crate::public_refusal(format!(
                concat!(
                    "refusing to --apply: structural results exceeded the {}-match result cap; ",
                    "the provider stops after {} matches, so narrow the query and apply in smaller batches"
                ),
                structural_limit(max),
                crate::structural::MAX_STRUCTURAL_MATCHES
            )));
        }
        refuse_truncated_apply(truncated, max)?;
    }

    if !args.apply {
        for m in &matches {
            if let Some(rep) = &m.replacement {
                let text = m.text.replace('\n', "⏎");
                let replacement = rep.replace('\n', "⏎");
                outln!(
                    "{}:{}: {} → {}",
                    display_text(&m.path),
                    m.line,
                    display_text(&text),
                    display_text(&replacement)
                );
            }
        }
        outln!(
            "{} rewrite(s) planned{} (dry run — pass --apply to write)",
            matches.iter().filter(|m| m.replacement.is_some()).count(),
            if truncated { " (truncated)" } else { "" }
        );
        if truncated {
            outln!("{}", structural_truncation_hint(provider_truncated, max));
        }
        return Ok(());
    }

    let report = apply_structural_matches(root, &matches);
    outln!("{}", report.summary_line());
    for f in &report.files {
        if let Some(err) = &f.error {
            outln!("  ! {}: {}", display_text(&f.path), display_text(err));
        }
    }
    Ok(())
}

/// Fold ast-grep's computed replacements into [`SpanEdit`]s via the file content
/// (snapshot for drift), grouped by file, and apply them through the guarded
/// path. A file that cannot be re-read is reported per-file like any other
/// apply failure; the other files still apply.
fn apply_structural_matches(
    root: &std::path::Path,
    matches: &[StructuralMatch],
) -> thegn_core::search_replace::ApplyReport {
    let mut matches_by_file: std::collections::BTreeMap<&str, Vec<&StructuralMatch>> =
        std::collections::BTreeMap::new();
    for m in matches {
        matches_by_file.entry(m.path.as_str()).or_default().push(m);
    }
    let mut by_file: std::collections::BTreeMap<String, Vec<SpanEdit>> =
        std::collections::BTreeMap::new();
    let mut read_failures: Vec<FileApplyResult> = Vec::new();
    for (path, file_matches) in matches_by_file {
        let abs = root.join(path);
        let content = match std::fs::read_to_string(&abs) {
            Ok(content) => content,
            Err(error) => {
                read_failures.push(FileApplyResult {
                    path: path.to_string(),
                    applied: 0,
                    skipped_drift: 0,
                    skipped_invalid: 0,
                    error: Some(format!("re-reading {path} for structural rewrite: {error}")),
                });
                continue;
            }
        };
        let edits: Vec<SpanEdit> = file_matches
            .into_iter()
            .filter_map(|m| SpanEdit::from_structural(&content, m))
            .collect();
        if !edits.is_empty() {
            by_file.insert(path.to_string(), edits);
        }
    }

    let files: Vec<(String, FileEdits)> = by_file
        .into_iter()
        .map(|(p, e)| (p, FileEdits::Span(e)))
        .collect();
    let mut report = search_apply::apply(root, files);
    for failure in read_failures {
        report.push(failure);
    }
    report
}

// ── Truncation ──────────────────────────────────────────────────────────────

/// Keep the first `max` matches (`0` = unlimited) and say whether any were cut.
fn cap_matches<T>(mut matches: Vec<T>, max: usize) -> (Vec<T>, bool) {
    let truncated = max != 0 && matches.len() > max;
    if truncated {
        matches.truncate(max);
    }
    (matches, truncated)
}

fn structural_limit(max: usize) -> usize {
    if max == 0 {
        crate::structural::MAX_STRUCTURAL_MATCHES
    } else {
        max.min(crate::structural::MAX_STRUCTURAL_MATCHES)
    }
}

fn structural_truncation_hint(provider_truncated: bool, max: usize) -> String {
    if provider_truncated {
        format!(
            concat!(
                "note: structural results capped at {} matches; provider bound is {}, ",
                "so narrow the query to inspect all matches"
            ),
            structural_limit(max),
            crate::structural::MAX_STRUCTURAL_MATCHES
        )
    } else {
        truncation_hint(max)
    }
}

fn truncation_hint(max: usize) -> String {
    format!(
        "note: results capped at {max} (`--max` / `[search] max_results`); pass `--max 0` to see every match"
    )
}

/// `--apply` on a capped result would rewrite only the first `max` matches and
/// silently leave the rest, so it is refused rather than half-applied.
fn refuse_truncated_apply(truncated: bool, max: usize) -> anyhow::Result<()> {
    if truncated {
        return Err(crate::public_refusal(format!(
            "refusing to --apply: more than {max} match(es) and the result was capped at {max} \
             (`--max` / `[search] max_results`), so only part of them would be replaced; \
             re-run with `--max 0` (or a larger `--max`) to replace every match"
        )));
    }
    Ok(())
}

// ── Printing ────────────────────────────────────────────────────────────────

/// One human-readable textual match row, with untrusted path/line made inert.
fn query_match_line(m: &thegn_core::search_replace::Match) -> String {
    format!(
        "{}:{}: {}",
        display_text(&m.path),
        m.line,
        display_text(m.line_text.trim_end()),
    )
}

/// One human-readable textual replace preview, with untrusted text made inert.
fn plan_match_preview(
    m: &thegn_core::search_replace::Match,
    tpl: &str,
    mode: SearchMode,
) -> String {
    let before = m.line_text.trim_end();
    let after = render_after_line(m, tpl, mode);
    format!(
        "{}:{}\n  - {}\n  + {}",
        display_text(&m.path),
        m.line,
        display_text(before),
        display_text(after.trim_end()),
    )
}

fn print_query(
    matches: &[thegn_core::search_replace::Match],
    truncated: bool,
    skipped_errors: usize,
    json: bool,
) -> anyhow::Result<()> {
    if json {
        #[derive(serde::Serialize)]
        struct Row<'a> {
            path: &'a str,
            line: usize,
            col: usize,
            text: &'a str,
        }
        let rows: Vec<Row> = matches
            .iter()
            .map(|m| Row {
                path: &m.path,
                line: m.line,
                col: m.byte_start,
                text: &m.line_text,
            })
            .collect();
        super::emit_json(&serde_json::json!({
            "matches": rows,
            "truncated": truncated,
            "skipped_errors": skipped_errors,
        }))?;
        return Ok(());
    }
    for m in matches {
        outln!("{}", query_match_line(m));
    }
    outln!(
        "{} match(es){}{}",
        matches.len(),
        if truncated { " (truncated)" } else { "" },
        if skipped_errors > 0 {
            format!(
                " ({} unreadable/error entries skipped; results may be incomplete)",
                skipped_errors
            )
        } else {
            String::new()
        }
    );
    Ok(())
}

fn print_skipped_errors(skipped_errors: usize) {
    if skipped_errors > 0 {
        outln!(
            "warning: {} unreadable/error entries skipped; results may be incomplete",
            skipped_errors
        );
    }
}

fn print_plan_textual(
    matches: &[thegn_core::search_replace::Match],
    tpl: &str,
    mode: SearchMode,
    truncated: bool,
) {
    let mut files = std::collections::BTreeSet::new();
    for m in matches {
        files.insert(m.path.clone());
        outln!("{}", plan_match_preview(m, tpl, mode));
    }
    outln!(
        "plan: {} replacement(s) across {} file(s){} — dry run, pass --apply to write",
        matches.len(),
        files.len(),
        if truncated { " (truncated)" } else { "" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pattern: &str, replace: &str, apply: bool, max: usize) -> Args {
        Args {
            pattern: pattern.into(),
            regex: false,
            case: true,
            word: false,
            glob: Vec::new(),
            exclude: Vec::new(),
            hidden: false,
            no_ignore: true,
            structural: false,
            lang: String::new(),
            replace: Some(replace.into()),
            apply,
            json: false,
            max: Some(max),
            path: None,
        }
    }

    fn filter() -> WalkFilter {
        WalkFilter {
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            respect_gitignore: false,
            include_hidden: false,
        }
    }

    #[test]
    fn cap_matches_reports_truncation_only_when_something_was_cut() {
        assert_eq!(cap_matches(vec![1, 2, 3], 2), (vec![1, 2], true));
        assert_eq!(cap_matches(vec![1, 2], 2), (vec![1, 2], false));
        assert_eq!(cap_matches(vec![1, 2, 3], 0), (vec![1, 2, 3], false));
    }

    #[test]
    fn human_match_output_neutralizes_terminal_controls() {
        let m = thegn_core::search_replace::Match {
            path: "src/\u{1b}]52;c;cHduZWQ=\u{7}.rs".into(),
            line: 1,
            byte_start: 0,
            byte_end: 3,
            line_text: "foo\u{1b}[31m\u{202e}".into(),
            content_hash: 0,
            captures: vec![],
        };
        let line = query_match_line(&m);
        assert!(!line.contains('\u{1b}'), "{line:?}");
        assert!(!line.contains('\u{7}'), "{line:?}");
        assert!(!line.contains('\u{202e}'), "{line:?}");
        assert!(line.contains("foo"), "{line:?}");

        let preview = plan_match_preview(&m, "bar", SearchMode::Literal);
        assert!(!preview.contains('\u{1b}'), "{preview:?}");
        assert!(!preview.contains('\u{7}'), "{preview:?}");
        assert!(!preview.contains('\u{202e}'), "{preview:?}");
    }

    #[test]
    fn textual_apply_refuses_a_truncated_result_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "foo\nfoo\nfoo\n").unwrap();
        let err = run_textual(dir.path(), &args("foo", "bar", true, 1), &filter(), 1).unwrap_err();
        assert!(err.to_string().contains("--max 0"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "foo\nfoo\nfoo\n");
    }

    #[test]
    fn textual_apply_with_no_cap_replaces_every_match() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "foo\nfoo\nfoo\n").unwrap();
        run_textual(dir.path(), &args("foo", "bar", true, 0), &filter(), 0).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "bar\nbar\nbar\n");
    }

    #[test]
    fn textual_apply_allows_exactly_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "foo\n").unwrap();
        run_textual(dir.path(), &args("foo", "bar", true, 1), &filter(), 1).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "bar\n");
    }

    #[test]
    fn structural_apply_refuses_provider_truncation_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "foo\n").unwrap();
        let mut command = args("foo", "bar", true, 0);
        command.structural = true;
        let matches = (0..=crate::structural::MAX_STRUCTURAL_MATCHES)
            .map(|line| thegn_core::search_replace::StructuralMatch {
                path: "a.rs".into(),
                line,
                byte_start: 0,
                byte_end: 3,
                text: "foo".into(),
                replacement: Some("bar".into()),
            })
            .collect();

        let error = run_structural_results(dir.path(), &command, 0, matches).unwrap_err();
        assert!(
            error.to_string().contains("5000-match result cap"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), "foo\n");
    }

    #[test]
    fn structural_dry_run_does_not_read_matched_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "foo\n").unwrap();
        let mut command = args("foo", "qux", false, 0);
        command.structural = true;
        let matches = vec![
            StructuralMatch {
                path: "a.rs".into(),
                line: 1,
                byte_start: 0,
                byte_end: 3,
                text: "foo".into(),
                replacement: Some("qux".into()),
            },
            StructuralMatch {
                path: "missing.rs".into(),
                line: 1,
                byte_start: 0,
                byte_end: 3,
                text: "foo".into(),
                replacement: Some("qux".into()),
            },
        ];
        run_structural_results(dir.path(), &command, 0, matches).unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "foo\n");
    }

    #[test]
    fn structural_apply_reports_a_read_failure_and_applies_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "foo\nbar\n").unwrap();
        let matches = vec![
            StructuralMatch {
                path: "a.rs".into(),
                line: 1,
                byte_start: 0,
                byte_end: 3,
                text: "foo".into(),
                replacement: Some("qux".into()),
            },
            StructuralMatch {
                path: "missing.rs".into(),
                line: 1,
                byte_start: 0,
                byte_end: 3,
                text: "foo".into(),
                replacement: Some("qux".into()),
            },
        ];
        let report = apply_structural_matches(dir.path(), &matches);
        assert_eq!(report.files_failed(), 1);
        assert_eq!(report.total_applied(), 1);
        let applied = report
            .files
            .iter()
            .find(|f| f.path == "a.rs")
            .expect("a.rs result");
        assert_eq!(applied.applied, 1);
        assert!(applied.error.is_none());
        let failed = report
            .files
            .iter()
            .find(|f| f.path == "missing.rs")
            .expect("missing.rs result");
        assert_eq!(failed.applied, 0);
        let error = failed.error.as_deref().expect("missing.rs read error");
        let prefix = "re-reading missing.rs for structural rewrite: ";
        assert!(error.starts_with(prefix), "{error}");
        assert!(error.len() > prefix.len(), "{error}");
        assert_eq!(std::fs::read_to_string(file).unwrap(), "qux\nbar\n");
    }

    #[test]
    fn apply_without_replace_is_rejected_not_run_as_a_query() {
        // `--apply` alone used to fall through to query mode and exit 0, so a
        // script that forgot `--replace` believed it had written something.
        use clap::Parser as _;

        let error = match crate::Cli::try_parse_from(["thegn", "search", "foo", "--apply"]) {
            Ok(_) => panic!("--apply without --replace must not parse"),
            Err(error) => error,
        };
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(
            crate::Cli::try_parse_from(["thegn", "search", "foo", "--replace", "bar", "--apply"])
                .is_ok()
        );
        assert!(crate::Cli::try_parse_from(["thegn", "search", "foo"]).is_ok());
    }
}
