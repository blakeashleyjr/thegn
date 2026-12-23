//! The generated keybindings help page: the *effective* keymap — the core
//! registry, `[keybinds]` rebinds, custom `[[actions]]`, the host action
//! specs, and the zone-local key tables — rendered as markdown at
//! registry-build time, so the page always shows the user's real chords.
//!
//! The binding set comes from [`crate::keymap_merge::collect`], the same fold
//! `thegn keys list` prints. That shared source is the point: this page used
//! to build from `thegn_core::keymap::effective` alone, which carries only the
//! legacy `BUILTINS` table, so it omitted ~89 of ~123 actions — `palette`,
//! `zoom`, `quit`, both splits, every `media-*` — while `help.md` promised it
//! could "never drift".

use crate::keymap_merge::{Binding, Source, collect, zones};
use std::fmt::Write as _;

/// Expand authored `{{keys:<section>}}` lines from the tables the panel uses.
pub fn expand_keys_directives(src: &str) -> String {
    src.lines()
        .map(|line| {
            let Some(key) = line
                .strip_prefix("{{keys:")
                .and_then(|s| s.strip_suffix("}}"))
            else {
                return line.to_string();
            };
            let Some(section) = crate::panel::Section::from_key(key) else {
                return line.to_string();
            };
            let pairs: Vec<(String, String)> = if let Some(view) = section.home_view() {
                crate::panel::gitui::context_keys(view)
                    .into_iter()
                    .map(|k| (k.chord.to_string(), k.label.to_string()))
                    .collect()
            } else {
                crate::panel::section_keys::section_keys(section)
                    .iter()
                    .map(|k| (k.chord.to_string(), k.label.to_string()))
                    .collect()
            };
            format!(
                "Keys: {}",
                pairs
                    .iter()
                    .map(|(c, l)| format!("{} {}", code(c), escape(l)))
                    .collect::<Vec<_>>()
                    .join(" · ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Section heading for a zone key from the fold.
fn zone_heading(zone: &str) -> String {
    match zone {
        "global" => "Everywhere".to_string(),
        "center" => "Terminal (center)".to_string(),
        "sidebar" => "Sidebar".to_string(),
        "panel" => "Panel".to_string(),
        "masthead" => "Masthead".to_string(),
        "statusbar" => "Status bar / drawer".to_string(),
        "bars" => "Bars".to_string(),
        // `panel:<section-key>` — the section's own row-mode keys.
        other => match other.strip_prefix("panel:") {
            Some(section) => format!("Panel · {section}"),
            None => other.to_string(),
        },
    }
}

/// Escape a label for safe embedding in the help markdown subset: backticks
/// would open code spans, `[[` would open links, and a bare `|` would split
/// the table cell it sits in. A line break or other control character (a
/// custom `[[actions]]` name is free text) would end the table row and spill
/// the rest of the label into the page as markdown, so each becomes a space.
fn escape(label: &str) -> String {
    label
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .replace('`', "'")
        .replace("[[", "[ [")
        .replace('|', "\\|")
}

/// A chord as a code span. A backtick key (the default ``Alt-` ``) cannot
/// sit in a single-backtick span, so it gets the double-backtick form.
fn code(chord: &str) -> String {
    if chord.contains('`') {
        format!("`` {chord} ``")
    } else {
        format!("`{chord}`")
    }
}

/// One table row: the chords, then the action label. A `|` key is escaped so
/// it cannot split the cell (the table splitter unescapes it before inline
/// parsing, so the code span still shows a bare `|`).
fn row(b: &Binding) -> String {
    let chords: Vec<String> = b
        .chords
        .iter()
        .map(|c| code(c).replace('|', "\\|"))
        .collect();
    format!("| {} | {} |\n", chords.join(" / "), escape(&b.label))
}

/// The two-column table header.
const HEAD: &str = "\n| Key | Action |\n| --- | --- |\n";

/// Build the full page source (frontmatter + markdown) for `cfg`.
pub fn keybindings_page(cfg: &thegn_core::config::Config) -> String {
    let bindings = collect(cfg);

    let mut out = String::from(
        "---\nid: keybindings\ntitle: Keybindings\norder: 35\ngenerated: true\n\
         ---\n\n\
         # Keybindings\n\n\
         Your **effective** keymap: the built-in defaults, `[keybinds]` rebinds, \
         custom `[[actions]]`, and the keys each zone handles itself — exactly as \
         they resolve right now. Rebind any row by id in `[keybinds]` — see \
         [[configuration]]. This is the same set `thegn keys list` prints.\n",
    );

    // Chorded bindings, grouped by zone in the fold's own order.
    for zone in zones(&bindings) {
        let rows: Vec<&Binding> = bindings
            .iter()
            .filter(|b| b.zone == zone && !b.palette_only() && b.source != Source::Config)
            .collect();
        if rows.is_empty() {
            continue;
        }
        let zone_local = rows.iter().any(|b| b.source == Source::ZoneTable);
        writeln!(out, "\n## {}", zone_heading(&zone)).expect("writing to String cannot fail");
        out.push_str(HEAD);
        for b in rows {
            out.push_str(&row(b));
        }
        // Zone-local keys aren't in the registry, so they can't be rebound.
        if zone_local {
            out.push_str(
                "\nSome keys here are handled by the focused zone itself rather than \
                 the registry, and are not rebindable today.\n",
            );
        }
    }

    let palette_only: Vec<&Binding> = bindings
        .iter()
        .filter(|b| b.palette_only() && b.source != Source::Config)
        .collect();
    if !palette_only.is_empty() {
        out.push_str(
            "\n## Palette-only\n\nNo default chord — run from the [[command-palette]] \
             or bind in `[keybinds]` by id.\n\n\
             | Action | Id |\n| --- | --- |\n",
        );
        for b in palette_only {
            writeln!(out, "| {} | `{}` |", escape(&b.label), b.id)
                .expect("writing to String cannot fail");
        }
    }

    let custom: Vec<&Binding> = bindings
        .iter()
        .filter(|b| b.source == Source::Config)
        .collect();
    if !custom.is_empty() {
        out.push_str("\n## Your actions\n\nFrom `[[actions]]` in your config.\n");
        out.push_str(HEAD);
        for b in custom {
            out.push_str(&row(b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> String {
        keybindings_page(&thegn_core::config::Config::default())
    }

    #[test]
    fn default_config_page_has_the_essentials() {
        let src = page();
        assert!(src.contains("`Alt-w`"), "default new-worktree chord");
        assert!(src.contains("New worktree"));
        assert!(src.contains("## Everywhere"));
        assert!(src.contains("## Palette-only"));
        assert!(
            !src.contains("## Your actions"),
            "no custom actions by default"
        );
    }

    /// **The regression gate.** Every bindable action the fold knows about must
    /// appear on the page. This is what would have caught the page rendering
    /// only the 34-entry legacy `BUILTINS` table while ~89 host actions —
    /// `palette`, `zoom`, `quit`, the splits — were silently missing.
    #[test]
    fn page_lists_every_bindable_action() {
        let cfg = thegn_core::config::Config::default();
        let src = keybindings_page(&cfg);
        let bindings = collect(&cfg);
        let missing: Vec<&str> = bindings
            .iter()
            .filter(|b| !src.contains(&escape(&b.label)))
            .map(|b| b.id.as_str())
            .collect();
        assert!(
            missing.is_empty(),
            "actions missing from the generated page: {missing:?}"
        );
    }

    /// Host-only actions specifically — the ones the old builder dropped.
    #[test]
    fn host_only_actions_are_rendered() {
        let src = page();
        for id in ["palette", "zoom", "quit", "split-down", "split-right"] {
            let label = crate::keymap::action_spec(id)
                .map(|s| s.label)
                .unwrap_or_else(|| panic!("{id} is a real spec"));
            assert!(src.contains(label), "`{id}` ({label}) on the page");
        }
    }

    #[test]
    fn page_parses_cleanly_through_the_help_model() {
        let src = page();
        let (meta, body) = thegn_core::help::frontmatter::parse(&src).expect("valid frontmatter");
        assert_eq!(meta.id, "keybindings");
        assert!(meta.generated);
        let blocks = thegn_core::help::markdown::parse(body);
        // Internal links may only point at pages that exist.
        for t in thegn_core::help::markdown::links(&blocks) {
            if let thegn_core::help::LinkTarget::Page(id) = t {
                assert!(
                    ["configuration", "command-palette"].contains(&id.as_str()),
                    "unexpected link target {id}"
                );
            }
        }
    }

    #[test]
    fn rebinds_show_up() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.keybinds
            .insert("new-worktree".to_string(), "Ctrl Alt u".to_string());
        let src = keybindings_page(&cfg);
        assert!(src.contains("`Ctrl-Alt-u`"), "{src}");
        assert!(!src.contains("| `Alt-w` | New worktree |"));
    }

    #[test]
    fn escape_neutralizes_markup() {
        assert_eq!(escape("run `rm -rf`"), "run 'rm -rf'");
        assert_eq!(escape("open [[x]]"), "open [ [x]]");
        assert_eq!(escape("a | b"), "a \\| b", "a pipe can't split a cell");
        assert_eq!(
            escape("a\nb\r\tc"),
            "a b  c",
            "a line break can't end a row"
        );
    }

    /// A custom action named with a line break must stay one table row, not
    /// spill its tail into the page as a heading.
    #[test]
    fn multiline_custom_action_name_keeps_its_row_intact() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.actions.push(thegn_core::config::CustomAction {
            name: "deploy\n# Injected".into(),
            key: "Ctrl Alt r".into(),
            run: Some("true".into()),
            action: None,
            params: Default::default(),
            menu: true,
            hint: None,
        });
        let src = keybindings_page(&cfg);
        let r = parsed_row(&src, "deploy # Injected");
        assert_eq!(r.len(), 2);
        let (_, body) = thegn_core::help::frontmatter::parse(&src).unwrap();
        assert!(
            !body
                .lines()
                .any(|line| line == "# Injected" || line.starts_with("# Injected ")),
            "{body}"
        );
    }

    /// The page's tables must survive the markdown subset as tables, not
    /// degrade to prose.
    #[test]
    fn sections_render_as_real_tables() {
        let src = page();
        let (_, body) = thegn_core::help::frontmatter::parse(&src).unwrap();
        let blocks = thegn_core::help::markdown::parse(body);
        let tables = blocks
            .iter()
            .filter(|b| matches!(b, thegn_core::help::markdown::Block::Table { .. }))
            .count();
        assert!(tables >= 2, "expected several tables, got {tables}");
        // Every row is two columns wide.
        for b in &blocks {
            if let thegn_core::help::markdown::Block::Table { header, rows } = b {
                assert_eq!(header.len(), 2, "two-column tables");
                assert!(rows.iter().all(|r| r.len() == 2));
            }
        }
    }

    fn label_of(cfg: &thegn_core::config::Config, id: &str) -> String {
        collect(cfg)
            .into_iter()
            .find(|b| b.id == id)
            .unwrap_or_else(|| panic!("{id} is bound"))
            .label
    }

    /// The parsed table row whose label is `label`, as (chord cell, label cell).
    fn parsed_row(src: &str, label: &str) -> Vec<Vec<thegn_core::help::markdown::Inline>> {
        let (_, body) = thegn_core::help::frontmatter::parse(src).unwrap();
        thegn_core::help::markdown::parse(body)
            .into_iter()
            .filter_map(|b| match b {
                thegn_core::help::markdown::Block::Table { rows, .. } => Some(rows),
                _ => None,
            })
            .flatten()
            .find(|r| thegn_core::help::markdown::plain(&r[1]) == label)
            .unwrap_or_else(|| panic!("no row labelled {label:?}"))
    }

    /// The default `Alt-`+backtick chord (toggle-region) must render as one
    /// code span, not `Alt-` in code plus a stray backtick.
    #[test]
    fn backtick_chord_renders_as_one_code_span() {
        use thegn_core::help::markdown::Inline;
        let src = page();
        let label = label_of(&thegn_core::config::Config::default(), "toggle-region");
        let r = parsed_row(&src, &label);
        assert_eq!(r[0], vec![Inline::Code("Alt-`".to_string())], "{r:?}");
    }

    /// A `|` key must not split the table cell and swallow the action label.
    #[test]
    fn pipe_chord_keeps_its_row_intact() {
        use thegn_core::help::markdown::Inline;
        let mut cfg = thegn_core::config::Config::default();
        cfg.keybinds
            .insert("new-worktree".to_string(), "Alt |".to_string());
        let src = keybindings_page(&cfg);
        let label = label_of(&cfg, "new-worktree");
        let r = parsed_row(&src, &label);
        assert_eq!(r[0], vec![Inline::Code("Alt-|".to_string())], "{r:?}");
    }

    #[test]
    fn zone_headings_cover_the_fold() {
        assert_eq!(zone_heading("global"), "Everywhere");
        assert_eq!(zone_heading("panel:merge"), "Panel · merge");
        assert_eq!(zone_heading("mystery"), "mystery");
    }

    #[test]
    fn keys_directives_use_section_tables() {
        let logs = expand_keys_directives("{{keys:logs}}");
        assert!(logs.contains("`w` export"), "{logs}");
        let changes = expand_keys_directives("{{keys:changes}}");
        assert!(changes.contains("stage"), "git context table: {changes}");
    }

    #[test]
    fn every_keys_directive_names_a_section() {
        for src in crate::help::pages::SOURCES {
            for line in src.lines().filter(|line| line.starts_with("{{keys:")) {
                let key = line
                    .strip_prefix("{{keys:")
                    .and_then(|s| s.strip_suffix("}}"));
                assert!(
                    key.and_then(crate::panel::Section::from_key).is_some(),
                    "unknown directive: {line}"
                );
            }
        }
        assert_eq!(
            expand_keys_directives("{{keys:not-a-section}}"),
            "{{keys:not-a-section}}"
        );
    }
}
