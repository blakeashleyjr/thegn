//! `thegn keys` — inspect and check the resolved keybindings without launching
//! the compositor.
//!
//! `config/config.toml.example` has pointed users at `thegn keys list` /
//! `thegn keys validate` since the registry was written, and the startup
//! conflict banner (`run.rs`) tells them to run `tg keys validate` — but the
//! subcommand did not exist. This is it.
//!
//! Three views, all reading the same sources the running UI does, so what this
//! prints is what the UI will do:
//!
//! - `list` — every binding: the core registry (after `[keybinds]` overrides
//!   and `[[actions]]`), the host `ACTION_SPECS`, and the zone-local key tables
//!   that live outside both (today: the sidebar).
//! - `validate` — `detect_collisions` over the effective registry; exits
//!   non-zero when anything clashes, so it is usable in a pre-commit hook.
//! - `hints` — exactly the `(chord, label)` pairs a zone's hint strip renders,
//!   for checking that a key actually surfaces.

use anyhow::Result;
use clap::Subcommand;
use std::path::Path;
use thegn_core::config::Config;
use thegn_core::keymap::{self, Collision};
use thegn_core::outln;
use thegn_core::pipeline_report::{is_format_control, json_terminal_safe};

#[derive(Subcommand, Clone)]
pub enum Action {
    /// List the effective keybindings, grouped by where they apply.
    List {
        /// Only bindings for this zone (`global`, `center`, `sidebar`,
        /// `panel`, `masthead`, `statusbar`).
        #[arg(long)]
        zone: Option<String>,
        /// Emit machine-readable JSON instead of the text table.
        #[arg(long)]
        json: bool,
    },
    /// Check for chord collisions and reserved-chord overrides. Exits non-zero
    /// if any are found.
    Validate,
    /// Print the hint strip a zone shows, as the UI would render it.
    Hints {
        /// Which zone's hints to print (default: `sidebar`).
        #[arg(long, default_value = "sidebar")]
        zone: String,
    },
}

pub fn run_with_context(
    cfg: &Config,
    action: &Action,
    repo_root: Option<&std::path::Path>,
    slug: Option<&str>,
) -> Result<()> {
    let layers = cfg.effective_keybinds(repo_root, slug);
    match action {
        Action::List { zone, json } => list(cfg, &layers, zone.as_deref(), *json),
        Action::Validate => validate(cfg, &layers),
        Action::Hints { zone } => hints(cfg, &layers, zone),
    }
}

pub fn run_cli(cfg: &Config, action: &Action, cwd: Option<&Path>) -> Result<()> {
    let repo_root = cwd.and_then(thegn_core::repo::toplevel);
    let root = repo_root.as_deref();
    let slug = root.and_then(|path| {
        let db = thegn_core::db::Db::open_read_only_current()
            .ok()
            .flatten()?;
        thegn_core::store::WorkspaceStore::repo_slug_lookup(&db, &path.to_string_lossy())
            .ok()
            .flatten()
    });
    run_with_context(cfg, action, root, slug.as_deref())
}

/// One printable binding. A flattened [`crate::keymap_merge::Binding`]: the
/// chord column shows every chord, separated by ` / `, or `—` for palette-only
/// actions.
struct Row {
    chord: String,
    id: String,
    label: String,
    zone: String,
    source: &'static str,
}

/// Every binding, from the shared fold in `crate::keymap_merge` — the same
/// set the generated Keybindings help page renders, so the CLI and the in-app
/// page can never disagree.
#[cfg(test)]
fn collect(cfg: &Config) -> Vec<Row> {
    let layers = cfg.effective_keybinds(None, None);
    collect_with_layers(cfg, &layers)
}

fn collect_with_layers(cfg: &Config, layers: &[thegn_core::config::KeybindConfig]) -> Vec<Row> {
    crate::keymap_merge::collect_with_layers(cfg, layers)
        .into_iter()
        .map(|b| Row {
            // Palette-only actions have no chord but are still bindable — list
            // them so users can see the id they'd put in `[keybinds]`. Keep
            // every default chord on multi-chord host specs visible as well.
            chord: display_chords(&b.chords),
            id: b.id,
            label: b.label,
            zone: b.zone,
            source: b.source.as_str(),
        })
        .collect()
}

fn display_chords(chords: &[String]) -> String {
    if chords.is_empty() {
        "—".to_string()
    } else {
        chords
            .iter()
            .map(|chord| {
                chord
                    .chars()
                    .map(|c| {
                        if c.is_control() || is_format_control(c) {
                            c.escape_default().to_string()
                        } else {
                            c.to_string()
                        }
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

fn rows_json(rows: &[Row]) -> serde_json::Result<String> {
    let arr: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "chord": r.chord,
                "id": r.id,
                "label": r.label,
                "zone": r.zone,
                "source": r.source,
            })
        })
        .collect();
    let pretty = serde_json::to_string_pretty(&arr)?;
    Ok(json_terminal_safe(&pretty).into_owned())
}

fn list_row_line(row: &Row, chord_w: usize, id_w: usize) -> String {
    format!(
        "  {:<chord_w$}  {:<id_w$}  {}  [{}]",
        safe(&row.chord),
        safe(&row.id),
        safe(&row.label),
        row.source
    )
}

fn list(
    cfg: &Config,
    layers: &[thegn_core::config::KeybindConfig],
    zone: Option<&str>,
    json: bool,
) -> Result<()> {
    let rows: Vec<Row> = collect_with_layers(cfg, layers)
        .into_iter()
        .filter(|r| zone.is_none_or(|z| r.zone == z))
        .collect();

    if json {
        outln!("{}", rows_json(&rows)?);
        return Ok(());
    }

    if rows.is_empty() {
        outln!("no bindings match");
        return Ok(());
    }
    let chord_w = rows
        .iter()
        .map(|r| r.chord.chars().count())
        .max()
        .unwrap_or(0);
    let id_w = rows.iter().map(|r| r.id.chars().count()).max().unwrap_or(0);
    let mut current = String::new();
    for r in &rows {
        if r.zone != current {
            outln!("");
            outln!("── {} ──", safe(&r.zone));
            current = r.zone.clone();
        }
        outln!("{}", list_row_line(r, chord_w, id_w));
    }
    outln!("");
    outln!("{} binding(s). Rebind by id in [keybinds].", rows.len());
    outln!("zone-table entries are handled by the focused zone and are not rebindable.");
    Ok(())
}

/// Warn about `Super`/`Cmd` chords, which parse and validate cleanly but can
/// never fire on macOS.
///
/// Terminal emulators there reserve Cmd for the application menu and do not
/// forward it as a modifier, so a user who binds `cmd-k` gets a chord that
/// parses, survives `keys validate`, shows up in `keys list`, and then silently
/// does nothing — the worst kind of "unbound", because every signal says it
/// worked. Nothing in thegn binds Super by default; this is purely about user
/// rebinds.
fn super_chords(actions: &[thegn_core::keymap::Resolved]) -> Vec<(String, String)> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    actions
        .iter()
        .flat_map(|a| {
            a.chords
                .iter()
                .filter(|c| c.to_kdl().contains("Super"))
                .map(move |c| (c.to_kdl().to_string(), a.id.clone()))
        })
        .collect()
}

/// A chord or action id made inert for the terminal. A chord's key may be any
/// single character, and a repo's `.thegn.*` overlay (untrusted) can bind one:
/// an ESC, a C1 control or a bidi override must not reach the tty raw.
fn safe(value: &str) -> String {
    thegn_core::msg::terminal_safe(value).into_owned()
}

/// The lines `validate` prints for each collision.
fn collision_lines(collisions: &[Collision]) -> Vec<String> {
    collisions
        .iter()
        .map(|c| match c {
            Collision::Duplicate { chord, ids } => format!(
                "✗ {} is bound to {} actions: {}",
                safe(chord),
                ids.len(),
                safe(&ids.join(", "))
            ),
            Collision::Reserved { chord, id } => format!(
                "✗ {} is bound to {}, which starts with a terminal-reserved key",
                safe(id),
                safe(chord)
            ),
        })
        .collect()
}

fn validate(cfg: &Config, layers: &[thegn_core::config::KeybindConfig]) -> Result<()> {
    let actions = keymap::effective_with_keybind_layers(cfg, layers);
    for (chord, id) in super_chords(&actions) {
        outln!(
            "! {} ({}) uses Super/Cmd, which macOS terminals do not \
             forward — this binding will never fire",
            safe(&chord),
            safe(&id)
        );
    }
    let collisions = keymap::detect_collisions(&actions);
    if collisions.is_empty() {
        outln!("✓ no keybind conflicts");
        return Ok(());
    }
    for line in collision_lines(&collisions) {
        outln!("{line}");
    }
    outln!("");
    outln!("{} conflict(s) — fix them in [keybinds].", collisions.len());
    // Non-zero exit so this is usable as a check in a hook or CI.
    anyhow::bail!("keybind validation failed");
}

fn hint_lines(pairs: &[(String, String)]) -> Vec<String> {
    let w = pairs
        .iter()
        .map(|(c, _)| c.chars().count())
        .max()
        .unwrap_or(0);
    pairs
        .iter()
        .map(|(chord, label)| format!("  {:<w$}  {}", safe(chord), safe(label)))
        .collect()
}

fn hints(cfg: &Config, layers: &[thegn_core::config::KeybindConfig], zone: &str) -> Result<()> {
    let pairs = match zone {
        // `None` = unknown: this subcommand lists what is bound, it does not
        // own a raw tty to probe the terminal with, and unknown never hides a
        // row (THE-70).
        // A static listing, with no live sidebar to read a mode from.
        "sidebar" => crate::sidebar_keytable::footer_hints_with_layers(
            layers,
            None,
            crate::sidebar::SortMode::default(),
        ),
        "splash" => crate::logotype::splash_hints(cfg)
            .into_iter()
            .map(|h| (h.chord, h.label.to_string()))
            .collect(),
        other => anyhow::bail!("unknown hint zone {other:?}; expected `sidebar` or `splash`"),
    };
    if pairs.is_empty() {
        outln!("(no hints)");
        return Ok(());
    }
    for line in hint_lines(&pairs) {
        outln!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default config is conflict-free — the invariant the startup banner
    /// and this command both check.
    #[test]
    fn validate_passes_on_defaults() {
        let cfg = Config::default();
        let layers = cfg.effective_keybinds(None, None);
        assert!(validate(&cfg, &layers).is_ok());
    }

    /// A forced duplicate fails, and fails loudly (non-zero exit).
    #[test]
    fn validate_fails_on_a_duplicate() {
        let mut cfg = Config::default();
        // Put two actions on one chord.
        cfg.keybinds.insert("toggle-sidebar".into(), "Alt w".into());
        let layers = cfg.effective_keybinds(None, None);
        let err = validate(&cfg, &layers).expect_err("duplicate must fail validation");
        assert!(err.to_string().contains("validation failed"), "{err}");
    }

    /// `list` covers all three sources, so a key that isn't in the registry
    /// (the sidebar's) is still discoverable from the CLI.
    #[test]
    fn list_includes_registry_and_zone_tables() {
        let rows = collect(&Config::default());
        assert!(
            rows.iter().any(|r| r.source == "registry"),
            "registry rows present"
        );
        assert!(
            rows.iter()
                .any(|r| r.source == "zone-table" && r.zone == "sidebar"),
            "sidebar zone-table rows present"
        );
        // The keys this audit surfaced are listed.
        for chord in ["e", "g", "i"] {
            assert!(
                rows.iter().any(|r| r.chord == chord && r.zone == "sidebar"),
                "`{chord}` listed for the sidebar"
            );
        }
    }

    #[test]
    fn list_rows_follow_rebinds() {
        let mut cfg = Config::default();
        cfg.keybinds
            .insert("toggle-sidebar".into(), "Ctrl Alt d".into());
        let rows = collect(&cfg);
        let row = rows
            .iter()
            .find(|r| r.id == "toggle-sidebar")
            .expect("toggle-sidebar listed");
        assert_eq!(row.chord, "Ctrl-Alt-d");
    }

    #[test]
    fn list_rows_display_every_chord() {
        assert_eq!(
            display_chords(&["Ctrl-Left".to_string(), "Ctrl-h".to_string()]),
            "Ctrl-Left / Ctrl-h"
        );
    }

    #[test]
    fn list_rows_include_all_host_chords_and_rebind_to_one() {
        let cfg = Config::default();
        let layers = cfg.effective_keybinds(None, None);
        let row = collect_with_layers(&cfg, &layers)
            .into_iter()
            .find(|row| row.id == "scroll-up")
            .expect("scroll-up host binding listed");
        assert_eq!(row.chord, "Shift-PageUp / PageUp");

        let mut cfg = Config::default();
        cfg.keybinds.insert("scroll-up".into(), "Alt u".into());
        let layers = cfg.effective_keybinds(None, None);
        let row = collect_with_layers(&cfg, &layers)
            .into_iter()
            .find(|row| row.id == "scroll-up")
            .expect("scroll-up host binding listed after rebind");
        assert_eq!(row.chord, "Alt-u");
    }

    #[test]
    fn list_display_escapes_terminal_control_characters() {
        let rendered = display_chords(&["scroll\u{1b}[31m".to_string()]);
        assert_eq!(rendered, "scroll\\u{1b}[31m");
        assert!(!rendered.chars().any(char::is_control));
    }

    #[test]
    fn list_and_json_make_hostile_bidi_chords_inert() {
        let mut cfg = Config::default();
        cfg.keybinds
            .insert("toggle-sidebar".into(), "Alt \u{202e}".into());
        let layers = cfg.effective_keybinds(None, None);
        let rows = collect_with_layers(&cfg, &layers);
        let row = rows
            .iter()
            .find(|r| r.id == "toggle-sidebar")
            .expect("toggle-sidebar listed");
        assert!(!row.chord.contains('\u{202e}'), "{:?}", row.chord);
        assert!(row.chord.contains("\\u{"), "{:?}", row.chord);
        let line = list_row_line(row, row.chord.chars().count(), row.id.chars().count());
        assert!(
            !line.contains('\u{202e}')
                && !line.chars().any(|c| c.is_control() || is_format_control(c)),
            "{line:?}"
        );
        let json = rows_json(&rows).unwrap();
        assert!(
            !json.contains('\u{202e}')
                && json
                    .chars()
                    .all(|c| c == '\n' || (!c.is_control() && !is_format_control(c))),
            "{json}"
        );
        let hostile = Row {
            chord: "Alt-\\u{202e}".into(),
            id: "id\u{202e}".into(),
            label: "label\u{1b}\u{202e}".into(),
            zone: "global".into(),
            source: "config",
        };
        let rendered = rows_json(std::slice::from_ref(&hostile)).unwrap();
        assert!(
            !rendered.contains('\u{202e}')
                && rendered
                    .chars()
                    .all(|c| c == '\n' || (!c.is_control() && !is_format_control(c))),
            "{rendered}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed[0]["id"], "id\u{202e}");
        assert_eq!(parsed[0]["label"], "label\u{1b}\u{202e}");
        let line = list_row_line(&hostile, 10, 10);
        assert!(
            !line.contains('\u{202e}')
                && !line.chars().any(|c| c.is_control() || is_format_control(c)),
            "{line:?}"
        );
    }

    #[test]
    fn hints_sink_makes_hostile_bidi_chords_inert() {
        let mut cfg = Config::default();
        cfg.keybinds
            .insert("summon-worktree-1".into(), "Alt \u{202e}".into());
        let layers = cfg.effective_keybinds(None, None);
        let pairs = crate::sidebar_keytable::footer_hints_with_layers(
            &layers,
            None,
            crate::sidebar::SortMode::default(),
        );
        assert!(
            pairs.iter().any(|(chord, _)| chord.contains('\u{202e}')),
            "fixture must surface the hostile chord: {pairs:?}"
        );
        let lines = hint_lines(&pairs);
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(
                !line.contains('\u{202e}')
                    && !line.chars().any(|c| c.is_control() || is_format_control(c)),
                "{line:?}"
            );
        }
        assert!(
            run_with_context(
                &cfg,
                &Action::Hints {
                    zone: "sidebar".into(),
                },
                None,
                None,
            )
            .is_ok()
        );
    }

    /// A repo overlay can bind any single character as a key, so two actions
    /// on `Alt <ESC>` reach `validate`'s collision report. Before the fix the
    /// chord was printed raw.
    #[test]
    fn validate_report_makes_hostile_chords_inert() {
        let mut cfg = Config::default();
        for id in ["toggle-sidebar", "palette"] {
            cfg.keybinds.insert(id.into(), "Alt \u{1b}".into());
        }
        let layers = cfg.effective_keybinds(None, None);
        let actions = keymap::effective_with_keybind_layers(&cfg, &layers);
        let collisions = keymap::detect_collisions(&actions);
        assert!(
            collisions.iter().any(|c| matches!(
                c,
                Collision::Duplicate { chord, .. } if chord.contains('\u{1b}')
            )),
            "the fixture must produce a collision on the hostile chord"
        );
        let lines = collision_lines(&collisions);
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
        let reserved = collision_lines(&[Collision::Reserved {
            chord: "Ctrl \u{9b}".into(),
            id: "x\u{202e}".into(),
        }]);
        assert!(
            !reserved[0].contains('\u{9b}') && !reserved[0].contains('\u{202e}'),
            "{reserved:?}"
        );
    }

    #[test]
    fn workspace_override_is_listed_and_workspace_conflict_fails_validation() {
        let cfg: Config =
            toml::from_str("[workspace.myrepo.keybinds]\nnew-worktree = \"Ctrl Space\"\n").unwrap();
        let layers = cfg.effective_keybinds(None, Some("myrepo"));
        let rows = collect_with_layers(&cfg, &layers);
        let row = rows
            .iter()
            .find(|row| row.id == "new-worktree")
            .expect("worktree action is listed");
        assert_eq!(row.chord, "Ctrl-Space");
        assert!(
            validate(&cfg, &layers).is_err(),
            "workspace-only collision with palette must fail validation"
        );
        assert!(
            run_with_context(
                &cfg,
                &Action::List {
                    zone: None,
                    json: true,
                },
                None,
                Some("myrepo"),
            )
            .is_ok()
        );
        assert!(run_with_context(&cfg, &Action::Validate, None, Some("myrepo")).is_err());
    }

    #[test]
    fn hints_rejects_an_unknown_zone() {
        let cfg = Config::default();
        let layers = cfg.effective_keybinds(None, None);
        assert!(hints(&cfg, &layers, "nope").is_err());
    }

    #[test]
    fn super_chords_are_flagged_on_macos_only() {
        // Nothing binds Super by default, so a clean config must stay silent —
        // otherwise every macOS user sees a warning about a binding they never
        // made.
        let clean = keymap::effective(&Config::default());
        assert!(super_chords(&clean).is_empty());

        // A user rebind onto Cmd parses, validates, and lists — and then never
        // fires, because macOS terminals keep Cmd for themselves. That silent
        // dead-end is the whole reason this warning exists.
        let mut cfg = Config::default();
        cfg.keybinds.insert("palette".into(), "cmd k".into());
        let rebound = keymap::effective(&cfg);
        let found = super_chords(&rebound);
        if cfg!(target_os = "macos") {
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].1, "palette");
            assert!(found[0].0.contains("Super"), "{found:?}");
        } else {
            // Elsewhere Super is a perfectly ordinary modifier; warning about it
            // would be wrong.
            assert!(found.is_empty(), "{found:?}");
        }
    }
}
