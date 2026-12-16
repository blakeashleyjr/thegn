//! The sidebar's key table — **one** declaration of every key the sidebar
//! handles while it owns focus, feeding both dispatch and every hint surface.
//!
//! This is the same shape as [`crate::panel::gitui::context_keys`]: a chord, a
//! help label, and a dispatch discriminant are one datum, so a key cannot exist
//! without surfacing and a hint cannot drift from what the key does.
//!
//! Before this table the sidebar's keys were a bare `match` on [`KeyCode`] in
//! `handlers/sidebar_keys.rs`, invisible to the keymap registry, with their
//! hints hand-copied into three separately-edited places (the statusbar strip,
//! the sidebar's NAVIGATE footer, and `docs/help/sidebar.md`). `e` and `g` were
//! real working keys that appeared in none of them.
//!
//! Consumers:
//! - dispatch — [`resolve`], called from `handlers::sidebar_keys::handle_key`
//! - statusbar strip — [`hints`] at [`HintTier::Essential`], via `sidebar_help`
//! - NAVIGATE footer — [`footer_hints`], via `model.sidebar_hints`
//! - row context menu accelerator chips — [`chord_of`]
//! - `docs/help/sidebar.md` — enforced by the drift test below

use termwiz::input::{KeyCode, Modifiers};

/// How prominently a key is advertised. Ordered: a surface asking for `Common`
/// gets `Essential` rows too (see [`hints`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HintTier {
    /// The handful a newcomer needs first — fits the statusbar's one line.
    Essential,
    /// Worth advertising in the sidebar's taller footer column.
    Common,
    /// Documented and dispatchable, but not advertised in the chrome.
    Full,
}

/// A sidebar action. One variant per distinct behaviour; alias keys (`j`/`↓`,
/// `r`/`F2`, …) share a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidebarKeyId {
    Defocus,
    ReorderUp,
    ReorderDown,
    CursorDown,
    CursorUp,
    PageDown,
    PageUp,
    CursorHome,
    CursorEnd,
    Activate,
    Expand,
    Collapse,
    Filter,
    ToggleWide,
    ToggleFlat,
    CycleDetail,
    Info,
    TogglePin,
    MarkUnread,
    Mark,
    RowMenu,
    Delete,
    ForgetGone,
    Rename,
    NewWorktree,
    NewWorkspace,
    Fork,
    Folder,
    CopyPath,
    SortMenu,
    WidthDec,
    WidthInc,
    Help,
}

impl SidebarKeyId {
    /// Whether this action reads or moves the cursor, and so must run against a
    /// row that is actually on screen. The wheel scrolls the viewport without
    /// moving the cursor, so `SidebarState::handle_key` re-anchors the cursor
    /// into the window before dispatching one of these — a relative move should
    /// start from where you are looking, and an action must never target an
    /// invisible row.
    ///
    /// The complement (filter, width, wide/flat toggles, help, sort menu, "new
    /// workspace") is viewport-independent and deliberately left alone.
    pub fn is_cursor_relative(self) -> bool {
        use SidebarKeyId as I;
        matches!(
            self,
            I::CursorDown
                | I::CursorUp
                | I::PageDown
                | I::PageUp
                | I::CursorHome
                | I::CursorEnd
                | I::Activate
                | I::Expand
                | I::Collapse
                | I::TogglePin
                | I::MarkUnread
                | I::Mark
                | I::RowMenu
                | I::Delete
                | I::ForgetGone
                | I::Rename
                | I::NewWorktree
                | I::Fork
                | I::Folder
                | I::CopyPath
                | I::Info
                | I::ReorderUp
                | I::ReorderDown
        )
    }
}

/// One row of the table.
pub struct SidebarKey {
    pub id: SidebarKeyId,
    /// Every [`KeyCode`] that fires this action. Empty for entries whose
    /// trigger needs a modifier and so is matched ahead of the table
    /// ([`SidebarKeyId::ReorderUp`] / [`SidebarKeyId::ReorderDown`]).
    pub keys: &'static [KeyCode],
    /// Display chord for the hint surfaces.
    pub chord: &'static str,
    /// Short help label.
    pub label: &'static str,
    pub tier: HintTier,
}

const fn k(
    id: SidebarKeyId,
    keys: &'static [KeyCode],
    chord: &'static str,
    label: &'static str,
    tier: HintTier,
) -> SidebarKey {
    SidebarKey {
        id,
        keys,
        chord,
        label,
        tier,
    }
}

/// The full sidebar key surface. **Order is display order** for the hint
/// surfaces — the footer clips from the tail, so keys worth discovering sit
/// near the top.
pub const SIDEBAR_KEYS: &[SidebarKey] = &[
    k(
        SidebarKeyId::CursorDown,
        &[KeyCode::Char('j'), KeyCode::DownArrow],
        "j / k",
        "move up/down",
        HintTier::Common,
    ),
    // Page/Home/End: without table rows these fell through to the global
    // keymap and SCROLLED THE TERMINAL behind a focused sidebar.
    k(
        SidebarKeyId::PageUp,
        &[KeyCode::PageUp],
        "PgUp",
        "page up",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::PageDown,
        &[KeyCode::PageDown],
        "PgDn",
        "page down",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::CursorHome,
        &[KeyCode::Home],
        "Home",
        "first row",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::CursorEnd,
        &[KeyCode::End],
        "End",
        "last row",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::Activate,
        &[KeyCode::Enter],
        "\u{21b5}",
        "open / fold",
        HintTier::Essential,
    ),
    k(
        SidebarKeyId::Filter,
        &[KeyCode::Char('/')],
        "/",
        "filter",
        HintTier::Common,
    ),
    k(
        SidebarKeyId::ToggleWide,
        &[KeyCode::Char('e')],
        "e",
        "wide",
        HintTier::Common,
    ),
    k(
        SidebarKeyId::ToggleFlat,
        &[KeyCode::Char('g')],
        "g",
        "flat / grouped",
        HintTier::Common,
    ),
    k(
        SidebarKeyId::CycleDetail,
        &[KeyCode::Char('i')],
        "i",
        "row detail",
        HintTier::Common,
    ),
    k(
        SidebarKeyId::Info,
        &[KeyCode::Char('I')],
        "I",
        "info",
        HintTier::Common,
    ),
    k(
        SidebarKeyId::NewWorktree,
        &[KeyCode::Char('n')],
        "n",
        "new",
        HintTier::Essential,
    ),
    k(
        SidebarKeyId::Delete,
        &[KeyCode::Char('d'), KeyCode::Delete],
        "d",
        // The chooser's safe default is CLOSE (delete is the explicit second
        // choice) — a bare "delete" label overstated the key.
        "close/delete",
        HintTier::Essential,
    ),
    k(
        SidebarKeyId::ForgetGone,
        &[KeyCode::Char('x')],
        "x",
        "forget gone row",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::RowMenu,
        &[KeyCode::Char('m')],
        "m",
        "menu",
        HintTier::Essential,
    ),
    k(
        SidebarKeyId::SortMenu,
        &[KeyCode::Char('s')],
        "s",
        "sort",
        HintTier::Essential,
    ),
    k(
        SidebarKeyId::Help,
        &[KeyCode::Char('?')],
        "?",
        "all keys",
        HintTier::Essential,
    ),
    // ── Full tier: dispatchable + documented, not advertised in the chrome ──
    k(
        SidebarKeyId::CursorUp,
        &[KeyCode::Char('k'), KeyCode::UpArrow],
        "k / \u{2191}",
        "move up",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::Expand,
        &[KeyCode::Char('l'), KeyCode::RightArrow],
        "l / \u{2192}",
        "expand",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::Collapse,
        &[KeyCode::Char('h'), KeyCode::LeftArrow],
        "h / \u{2190}",
        "collapse",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::TogglePin,
        &[KeyCode::Char('p')],
        "p",
        "pin / unpin",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::MarkUnread,
        &[KeyCode::Char('u')],
        "u",
        "mark unread",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::Mark,
        &[KeyCode::Char(' ')],
        "Space",
        "mark row",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::Rename,
        &[KeyCode::Char('r'), KeyCode::Function(2)],
        "r / F2",
        "rename",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::NewWorkspace,
        &[KeyCode::Char('N')],
        "N",
        "new project",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::Fork,
        &[KeyCode::Char('b')],
        "b",
        "branch from here",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::Folder,
        &[KeyCode::Char('f')],
        "f",
        // On a workspace/folder row the same key CREATES a folder.
        "folder (move/new)",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::CopyPath,
        &[KeyCode::Char('c')],
        "c",
        "copy path",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::WidthDec,
        &[KeyCode::Char('<'), KeyCode::Char(',')],
        "<",
        "narrower",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::WidthInc,
        &[KeyCode::Char('>'), KeyCode::Char('.')],
        ">",
        "wider",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::Defocus,
        &[KeyCode::Char('q')],
        "q / Esc",
        "back to terminal",
        HintTier::Full,
    ),
    // Modifier-gated: matched ahead of the table in `resolve`.
    k(
        SidebarKeyId::ReorderUp,
        &[],
        "Shift+\u{2191}",
        "move item up",
        HintTier::Full,
    ),
    k(
        SidebarKeyId::ReorderDown,
        &[],
        "Shift+\u{2193}",
        "move item down",
        HintTier::Full,
    ),
];

/// Resolve a key press to its sidebar action. `None` means the sidebar does not
/// claim the key and the loop should fall through to global dispatch.
///
/// Escape and the Shift+arrow reorder pair are matched ahead of the table:
/// escape has its own multi-encoding helper, and the reorder arrows would
/// otherwise be shadowed by the plain cursor arrows.
pub fn resolve(key: &KeyCode, mods: Modifiers) -> Option<SidebarKeyId> {
    if crate::input::is_escape_key(key) {
        return Some(SidebarKeyId::Defocus);
    }
    if mods.contains(Modifiers::SHIFT) {
        match key {
            KeyCode::UpArrow => return Some(SidebarKeyId::ReorderUp),
            KeyCode::DownArrow => return Some(SidebarKeyId::ReorderDown),
            _ => {}
        }
    }
    SIDEBAR_KEYS
        .iter()
        .find(|e| e.keys.contains(key))
        .map(|e| e.id)
}

/// The display chord for an action — used by the row context menu's
/// accelerator chips so they can't drift from the table.
pub fn chord_of(id: SidebarKeyId) -> &'static str {
    SIDEBAR_KEYS
        .iter()
        .find(|e| e.id == id)
        .map(|e| e.chord)
        .unwrap_or("")
}

/// `(chord, label)` pairs for every key at or below `tier`, in table order.
pub fn hints(tier: HintTier) -> Vec<(String, String)> {
    SIDEBAR_KEYS
        .iter()
        .filter(|e| e.tier <= tier)
        .map(|e| (e.chord.to_string(), e.label.to_string()))
        .collect()
}

/// The NAVIGATE footer's rows: the registry-derived worktree/workspace jump
/// chords (which follow user rebinds) followed by the table's advertised keys.
///
/// The jump rows go through [`crate::keymap::chord_hint_for`] — the same helper
/// the command palette uses — so rebinding `summon-worktree-1` updates the hint
/// instead of leaving a stale literal.
///
/// `ctrl_digits_reportable` is the startup probe's answer
/// ([`thegn_core::termcaps::ProbeResult::ctrl_digit_reportable`]): a jump row
/// whose chord only a `modifyOtherKeys` level-2 terminal can send is dropped
/// when the terminal answered and said it cannot. Suppression is
/// one-directional, exactly like the row digits in
/// `crate::sidebar_view` — `None` (unknown, and every non-compositor caller
/// such as `thegn keys hints`) keeps every row. Without this the footer went on
/// printing `Ctrl-1-9  jump workspace` three lines under the digits the same
/// sidebar had just stopped painting. See THE-70.
#[cfg(test)]
pub fn footer_hints(
    cfg: &thegn_core::config::Config,
    ctrl_digits_reportable: Option<bool>,
    sort: crate::sidebar::SortMode,
) -> Vec<(String, String)> {
    let layers = cfg.effective_keybinds(None, None);
    footer_hints_with_layers(&layers, ctrl_digits_reportable, sort)
}

pub(crate) fn footer_hints_with_layers(
    layers: &[thegn_core::config::KeybindConfig],
    ctrl_digits_reportable: Option<bool>,
    sort: crate::sidebar::SortMode,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (id, label) in [
        ("summon-worktree-1", "jump worktree"),
        ("summon-project-1", "jump project"),
    ] {
        if let Some(chord) =
            crate::keymap::chord_hint_for_mode_with_layers(id, crate::keymap::Mode::Normal, layers)
        {
            if ctrl_digits_reportable == Some(false) && needs_modified_key_reporting(&chord) {
                continue;
            }
            // A range is honest only when all nine effective bindings still
            // share the same modifier chord. Individual slot overrides must
            // remain concrete hints.
            out.push((digit_family_hint(layers, id, &chord), label.to_string()));
        }
    }
    out.extend(hints(HintTier::Common));
    // Name the active mode on the `s` row, so the footer answers "which sort am
    // I in?" as well as "how do I change it". The footer has the width for it;
    // the Essential statusbar strip deliberately does not (see `sidebar_help`).
    for (_, label) in out.iter_mut() {
        if label == "sort" {
            *label = format!("sort: {}", sort.as_str());
        }
    }
    out
}

fn digit_family_hint(
    layers: &[thegn_core::config::KeybindConfig],
    first_id: &str,
    chord: &str,
) -> String {
    let Some(prefix) = chord.strip_suffix('1') else {
        return chord.to_string();
    };
    if !prefix.is_empty() && !prefix.ends_with('-') {
        return chord.to_string();
    }
    let Some((family, _)) = first_id.rsplit_once('1') else {
        return chord.to_string();
    };
    let complete = (2..=9).all(|digit| {
        crate::keymap::chord_hint_for_mode_with_layers(
            &format!("{family}{digit}"),
            crate::keymap::Mode::Normal,
            layers,
        )
        .is_some_and(|slot| slot == format!("{prefix}{digit}"))
    });
    if complete {
        digit_range(chord)
    } else {
        chord.to_string()
    }
}

/// Whether `chord` can only be delivered by a terminal that reports modified
/// keys — i.e. a digit key held with `Ctrl` (`Ctrl-1`, `Ctrl-Alt-1`), which has
/// no legacy control byte.
///
/// Deliberately narrow: `Alt-1` has a legacy meta encoding every terminal
/// sends, and a family rebound onto a letter (`Ctrl-Alt-q`, the remedy `thegn
/// doctor` suggests) arrives fine too — so neither may ever be hidden.
fn needs_modified_key_reporting(chord: &str) -> bool {
    let segs: Vec<&str> = chord.split('-').filter(|s| !s.is_empty()).collect();
    let Some((key, mods)) = segs.split_last() else {
        return false;
    };
    key.len() == 1
        && key.chars().all(|c| c.is_ascii_digit())
        && mods.iter().any(|m| m.eq_ignore_ascii_case("ctrl"))
}

/// Turn a concrete slot-1 chord into the family it belongs to: `"Alt-1"` →
/// `"Alt-1-9"`. A chord whose key is not the bare digit `1` (`Alt-w`, or
/// `Ctrl-F11`, which merely ends in a `1`) is left alone.
fn digit_range(chord: &str) -> String {
    match chord.strip_suffix('1') {
        Some(prefix) if prefix.is_empty() || prefix.ends_with('-') => format!("{prefix}1-9"),
        _ => chord.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Every id appears exactly once, so `chord_of` and the hint surfaces are
    /// unambiguous.
    #[test]
    fn ids_are_unique() {
        let mut seen = HashSet::new();
        for e in SIDEBAR_KEYS {
            assert!(seen.insert(e.id), "duplicate table entry for {:?}", e.id);
        }
    }

    /// No two entries claim the same KeyCode — otherwise dispatch would depend
    /// on table order.
    #[test]
    fn keycodes_are_unique() {
        let mut seen = HashSet::new();
        for e in SIDEBAR_KEYS {
            for key in e.keys {
                assert!(
                    seen.insert(format!("{key:?}")),
                    "{key:?} claimed twice (second by {:?})",
                    e.id
                );
            }
        }
    }

    /// Every advertised key round-trips through dispatch: a hint can never
    /// point at a key that does nothing.
    #[test]
    fn every_table_key_resolves() {
        for e in SIDEBAR_KEYS {
            for key in e.keys {
                assert_eq!(
                    resolve(key, Modifiers::NONE),
                    Some(e.id),
                    "{key:?} should resolve to {:?}",
                    e.id
                );
            }
            assert!(!e.chord.is_empty(), "{:?} has no display chord", e.id);
            assert!(!e.label.is_empty(), "{:?} has no label", e.id);
        }
    }

    #[test]
    fn x_is_the_gone_row_forget_key() {
        assert_eq!(
            resolve(&KeyCode::Char('x'), Modifiers::NONE),
            Some(SidebarKeyId::ForgetGone)
        );
        assert!(SidebarKeyId::ForgetGone.is_cursor_relative());
    }

    #[test]
    fn modifier_gated_keys_resolve() {
        assert_eq!(
            resolve(&KeyCode::UpArrow, Modifiers::SHIFT),
            Some(SidebarKeyId::ReorderUp)
        );
        assert_eq!(
            resolve(&KeyCode::DownArrow, Modifiers::SHIFT),
            Some(SidebarKeyId::ReorderDown)
        );
        // Unmodified, the same arrows move the cursor.
        assert_eq!(
            resolve(&KeyCode::UpArrow, Modifiers::NONE),
            Some(SidebarKeyId::CursorUp)
        );
        assert_eq!(
            resolve(&KeyCode::Escape, Modifiers::NONE),
            Some(SidebarKeyId::Defocus)
        );
    }

    #[test]
    fn unclaimed_keys_fall_through() {
        assert_eq!(resolve(&KeyCode::Char('Z'), Modifiers::NONE), None);
        assert_eq!(resolve(&KeyCode::Function(9), Modifiers::NONE), None);
    }

    /// The statusbar strip has one line — keep it skimmable.
    #[test]
    fn essential_tier_stays_short() {
        let essential = hints(HintTier::Essential);
        assert!(
            essential.len() <= 6,
            "statusbar hints must stay skimmable, got {}",
            essential.len()
        );
        assert!(essential.iter().any(|(c, _)| c == "?"));
    }

    /// Tiers are cumulative, and the keys this table was introduced to surface
    /// are actually advertised in the footer.
    #[test]
    fn common_tier_includes_the_view_toggles() {
        let common = hints(HintTier::Common);
        for chord in ["e", "g", "i"] {
            assert!(
                common.iter().any(|(c, _)| c == chord),
                "`{chord}` must reach the sidebar footer: {common:?}"
            );
        }
        // Cumulative: Essential rows come along.
        assert!(common.iter().any(|(c, _)| c == "?"));
        assert!(hints(HintTier::Full).len() > common.len());
    }

    /// Every character key the sidebar handles must be documented on the help
    /// page that claims `zone:sidebar`. This generalises the hand-listed
    /// assertion that used to live in `sidebar_help.rs` — the gate that should
    /// have caught `e` and `g` never being surfaced.
    #[test]
    fn help_page_documents_every_character_key() {
        let page = include_str!("../../../docs/help/sidebar.md");
        for e in SIDEBAR_KEYS {
            for key in e.keys {
                let token = match key {
                    KeyCode::Char(' ') => "`Space`".to_string(),
                    KeyCode::Char(c) => format!("`{c}`"),
                    KeyCode::Function(n) => format!("`F{n}`"),
                    // Arrows / Enter / Delete are structural; the page covers
                    // them prosaically.
                    _ => continue,
                };
                assert!(
                    page.contains(&token),
                    "docs/help/sidebar.md is missing {token} (for {:?})",
                    e.id
                );
            }
        }
    }

    #[test]
    fn chord_of_reads_the_table() {
        assert_eq!(chord_of(SidebarKeyId::ToggleFlat), "g");
        assert_eq!(chord_of(SidebarKeyId::CycleDetail), "i");
        assert_eq!(chord_of(SidebarKeyId::Info), "I");
        assert_eq!(chord_of(SidebarKeyId::Activate), "\u{21b5}");
    }

    #[test]
    fn digit_range_expands_a_slot_one_chord() {
        assert_eq!(digit_range("Alt-1"), "Alt-1-9");
        assert_eq!(digit_range("Ctrl-1"), "Ctrl-1-9");
        // Not a slot chord — left alone rather than mangled.
        assert_eq!(digit_range("Alt-w"), "Alt-w");
        assert_eq!(digit_range("1"), "1-9");
    }

    /// A rebind whose key only *ends* in `1` is not a digit slot: `Ctrl-F11`
    /// used to render as the nonsense range `Ctrl-F11-9`.
    #[test]
    fn digit_range_leaves_a_key_ending_in_one_alone() {
        assert_eq!(digit_range("Ctrl-F11"), "Ctrl-F11");
        assert_eq!(digit_range("Alt-F1"), "Alt-F1");
        assert_eq!(digit_range("F1"), "F1");
    }

    /// The footer advertises a range only while all effective slot bindings
    /// match. A per-slot override or an unrelated function key remains concrete.
    #[test]
    fn footer_jump_hints_only_expand_complete_digit_families() {
        let mut cfg = thegn_core::config::Config::default();
        let default = footer_hints(&cfg, None, crate::sidebar::SortMode::default());
        assert!(
            default
                .iter()
                .any(|(c, l)| c == "Alt-1-9" && l == "jump worktree"),
            "{default:?}"
        );

        cfg.keybinds
            .insert("summon-worktree-1".to_string(), "Super 1".to_string());
        let rebound = footer_hints(&cfg, None, crate::sidebar::SortMode::default());
        let chord = rebound
            .iter()
            .find(|(_, l)| l == "jump worktree")
            .map(|(c, _)| c.clone())
            .expect("jump worktree row");
        assert_eq!(chord, "Super-1", "one rebound slot is not a family");

        cfg.keybinds
            .insert("summon-worktree-1".to_string(), "F11".to_string());
        let rebound = footer_hints(&cfg, None, crate::sidebar::SortMode::default());
        let chord = rebound
            .iter()
            .find(|(_, l)| l == "jump worktree")
            .map(|(c, _)| c.as_str())
            .expect("jump worktree row");
        assert_eq!(chord, "F11");
    }

    /// THE-70. The sidebar stops painting the `Ctrl+<digit>` row digits when
    /// the terminal proved it cannot send them; its own NAVIGATE footer must
    /// stop promising the same chord, or the widget contradicts itself.
    /// Suppression is one-directional — only a proved `Some(false)` hides, and
    /// only the row whose chord actually needs the reporting.
    #[test]
    fn footer_drops_the_workspace_row_only_when_ctrl_digits_are_proved_dead() {
        let cfg = thegn_core::config::Config::default();
        let labels = |ctrl: Option<bool>| -> Vec<String> {
            footer_hints(&cfg, ctrl, crate::sidebar::SortMode::default())
                .into_iter()
                .map(|(_, l)| l)
                .collect()
        };
        for keep in [None, Some(true)] {
            let l = labels(keep);
            assert!(l.iter().any(|l| l == "jump project"), "{keep:?}: {l:?}");
            assert!(l.iter().any(|l| l == "jump worktree"), "{keep:?}: {l:?}");
        }
        let dead = labels(Some(false));
        assert!(
            !dead.iter().any(|l| l == "jump project"),
            "Ctrl-1-9 must not be advertised: {dead:?}"
        );
        // Alt has a legacy encoding — the worktree row is never affected.
        assert!(dead.iter().any(|l| l == "jump worktree"), "{dead:?}");
    }

    /// A family rebound off `Ctrl+<digit>` — including onto the very chord
    /// `thegn doctor` recommends — is deliverable, so the probe answer must not
    /// hide it.
    #[test]
    fn a_rebound_workspace_family_is_never_suppressed() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.keybinds
            .insert("summon-project-1".to_string(), "Ctrl Alt q".to_string());
        let rows = footer_hints(&cfg, Some(false), crate::sidebar::SortMode::default());
        assert!(
            rows.iter().any(|(_, l)| l == "jump project"),
            "a rebound family still works: {rows:?}"
        );
    }

    #[test]
    fn only_ctrl_digit_chords_need_modified_key_reporting() {
        for yes in ["Ctrl-1", "Ctrl-Alt-1", "ctrl-9"] {
            assert!(needs_modified_key_reporting(yes), "{yes}");
        }
        for no in [
            "Alt-1",
            "Super-1",
            "Ctrl-Alt-q",
            "Ctrl-w",
            "Ctrl--",
            "",
            "1",
        ] {
            assert!(!needs_modified_key_reporting(no), "{no}");
        }
    }
}
