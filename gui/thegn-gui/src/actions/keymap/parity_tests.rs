use super::*;

const TUI: &str = include_str!("../../../../../test/tui-default-chords.tsv");

const ALLOW: &[(&str, &str, &str)] = &[
    (
        "Alt b",
        "open-pipeline-board",
        "Alt+B remains the browser-safe sidebar toggle; the board is available with leader B.",
    ),
    (
        "Alt g",
        "lazygit",
        "Alt+G remains the browser-safe right-panel toggle; owner follow-up is needed to move one of these actions.",
    ),
    (
        "Alt p",
        "new-pane",
        "Alt+P remains the browser-safe palette chord; owner follow-up is needed to move one of these actions.",
    ),
    (
        "Ctrl Alt f",
        "files-drawer",
        "Ctrl+Alt+F is the GUI file search chord; the drawer is available from the leader.",
    ),
    (
        "Ctrl g",
        "toggle-key-lock",
        "Ctrl+G belongs to terminal programs; the GUI lock uses Ctrl+Shift+K and leader Z.",
    ),
    (
        "PageUp",
        "scroll-up",
        "Bare PageUp is the panel section key; Shift+PageUp scrolls the pane.",
    ),
    (
        "PageDown",
        "scroll-down",
        "Bare PageDown is the panel section key; Shift+PageDown scrolls the pane.",
    ),
    (
        "Alt i",
        "jump-lead",
        "There is no GUI action for this id yet.",
    ),
    (
        "Alt [",
        "rotate-split-ccw",
        "There is no GUI action for this id yet.",
    ),
    (
        "Alt ]",
        "rotate-split-cw",
        "There is no GUI action for this id yet.",
    ),
    (
        "Alt v",
        "voice-toggle",
        "There is no GUI action for this id yet.",
    ),
    (
        "Alt V",
        "voice-cancel",
        "There is no GUI action for this id yet.",
    ),
    (
        "Alt Shift S",
        "share-worktree-port",
        "There is no GUI action for this id yet.",
    ),
    (
        "Ctrl Alt d",
        "notify-dnd-toggle",
        "There is no GUI action for this id yet.",
    ),
    (
        "Ctrl Alt m",
        "notify-mode-cycle",
        "There is no GUI action for this id yet.",
    ),
    (
        "F2",
        "plugin-app-drafts",
        "There is no GUI action for this id yet.",
    ),
    (
        "F3",
        "plugin-app-requests",
        "There is no GUI action for this id yet.",
    ),
];

fn rows() -> impl Iterator<Item = (&'static str, &'static str)> {
    TUI.lines().filter_map(|line| {
        if line.starts_with('#') || line.is_empty() {
            return None;
        }
        let (chord, id) = line.split_once('\t')?;
        Some((chord, id))
    })
}

fn fire(km: &Keymap, seq: &[Step]) -> Option<UiAction> {
    let mut state = SeqState::default();
    for step in seq {
        let Step::Chord(chord) = step else {
            continue;
        };
        let key = match chord.key {
            super::super::chord::ChordKey::Char(ch) => Key::Char(ch),
            super::super::chord::ChordKey::Key(key) => key,
        };
        match km.feed(
            &mut state,
            key,
            chord.mods,
            Query {
                ctx: Ctx::PaneObserver,
                locked: false,
            },
            Instant::now(),
        ) {
            Feed::Action(action) => return Some(action),
            Feed::Pending => {}
            Feed::Pass | Feed::Aborted => return None,
        }
    }
    None
}

#[test]
fn the_tui_table_is_not_empty_and_parses() {
    let all: Vec<_> = rows().collect();
    assert!(all.len() > 100, "only {} TUI default chords", all.len());
    for (chord, _) in all {
        assert!(parse(chord).is_ok(), "TUI chord does not parse: {chord}");
    }
}

#[test]
fn the_gui_defaults_match_the_tui_defaults_or_are_allow_listed() {
    let km = Keymap::new();
    let mut unexpected = Vec::new();
    for (chord, id) in rows() {
        let seq = parse(chord).unwrap_or_else(|error| panic!("{chord}: {error}"));
        let want = UiAction::from_id(id);
        let got = fire(&km, &seq);
        if (want.is_none() || got != want)
            && !ALLOW
                .iter()
                .any(|(allowed_chord, allowed_id, _)| *allowed_chord == chord && *allowed_id == id)
        {
            unexpected.push(format!(
                "{chord} → {id}: GUI fires {got:?}; bind it or add an ALLOW entry with a reason"
            ));
        }
    }
    assert!(
        unexpected.is_empty(),
        "GUI/TUI default chord divergences:\n  {}",
        unexpected.join("\n  ")
    );
}

#[test]
fn every_allow_list_entry_is_a_real_divergence_with_a_reason() {
    let km = Keymap::new();
    for (chord, id, reason) in ALLOW {
        assert!(!reason.trim().is_empty(), "empty reason for {chord} → {id}");
        assert!(
            rows().any(|row| row == (*chord, *id)),
            "stale allow-list entry: {chord} → {id}"
        );
        let seq = parse(chord).unwrap_or_else(|error| panic!("{chord}: {error}"));
        let want = UiAction::from_id(id);
        let got = fire(&km, &seq);
        assert!(
            want.is_none() || got != want,
            "allow-listed chord now agrees: {chord} → {id}"
        );
    }
}
