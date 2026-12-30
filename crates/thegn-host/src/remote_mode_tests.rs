use super::*;
use crate::focus::{FocusState, Zone as FocusZone};

#[test]
fn unset_mode_is_local_and_the_test_guard_restores_it() {
    assert!(!active(), "nothing decided the mode");
    {
        let _remote = set_for_test();
        assert!(active());
    }
    assert!(!active());
}

#[test]
fn a_local_subsystem_is_not_started_in_remote_mode() {
    assert_eq!(unless_remote(|| 1), Some(1));
    let _remote = set_for_test();
    let started: Option<()> = unless_remote(|| panic!("started on a remote client"));
    assert_eq!(started, None);
}

#[test]
fn client_root_is_one_component_under_clients() {
    let base = thegn_core::util::xdg_state_home().join("thegn/clients");
    let plain = client_root("9f8e7d6c5b4a3921");
    assert_eq!(plain.parent(), Some(base.as_path()));
    // The id comes off the wire: it must never climb out of `clients/`.
    for hostile in ["../../etc", "/etc/passwd", "..", "a/b"] {
        let root = client_root(hostile);
        assert_eq!(root.parent(), Some(base.as_path()), "{hostile}");
        assert!(
            matches!(
                root.components().next_back(),
                Some(std::path::Component::Normal(_))
            ),
            "{hostile}"
        );
    }
}

#[test]
fn only_session_free_actions_run() {
    for allowed in [Action::Help, Action::Quit, Action::FocusSidebar] {
        assert!(action_allowed(&allowed), "{allowed:?}");
    }
    for refused in [
        Action::NewWorktree,
        Action::NewTab,
        Action::OpenPalette,
        Action::Push,
        Action::QuitKill,
        Action::FocusPanel,
    ] {
        assert!(!action_allowed(&refused), "{refused:?}");
    }
}

#[test]
fn sidebar_navigates_but_cannot_act_on_local_state() {
    assert!(sidebar_key_allowed(&KeyCode::Char('j'), false));
    assert!(
        !sidebar_key_allowed(&KeyCode::Char('d'), false),
        "d deletes a worktree"
    );
    assert!(
        sidebar_key_allowed(&KeyCode::Char('d'), true),
        "d is text while the filter is open"
    );
    assert!(admit_sidebar_outcome(SidebarOutcome::Redraw).is_some());
    assert!(admit_sidebar_outcome(SidebarOutcome::DeleteGroups(vec![0])).is_none());
    assert!(admit_sidebar_outcome(SidebarOutcome::Synthetic(Action::NewWorktree)).is_none());
}

#[test]
fn focus_leaves_zones_that_open_local_views() {
    let mut focus = FocusState {
        zone: FocusZone::Masthead,
        ..FocusState::default()
    };
    assert!(clamp_focus(&mut focus));
    assert_eq!(focus.zone, FocusZone::Center);
    focus.zone = FocusZone::Sidebar;
    assert!(!clamp_focus(&mut focus));
    assert_eq!(focus.zone, FocusZone::Sidebar);
}

#[test]
fn only_seat_zones_have_a_placeholder_and_only_in_remote_mode() {
    assert_eq!(placeholder(Zone::Panel), None, "local mode draws the panel");
    let _remote = set_for_test();
    for zone in Zone::ALL {
        let text = placeholder(zone);
        assert_eq!(text.is_some(), zone.remote_source() == Source::Seat);
        if let Some(text) = text {
            assert_eq!(text, "not available on a remote server yet (THE-3732)");
        }
    }
}

#[test]
fn remote_gap_names_an_issue_for_exactly_the_seat_zones() {
    for zone in Zone::ALL {
        let listed = REMOTE_GAP.iter().filter(|(gap, _)| *gap == zone).count();
        let expected = usize::from(zone.remote_source() == Source::Seat);
        assert_eq!(listed, expected, "{zone:?}");
    }
}

#[test]
fn placeholder_is_centered_and_wraps_in_a_narrow_zone() {
    use crate::compositor::Rect;
    let text = "not available on a remote server yet (THE-3732)";
    let draw = |cols: usize, rows: usize| {
        let mut surface = termwiz::surface::Surface::new(cols, rows);
        draw_placeholder(&mut surface, Rect::full(cols, rows), text);
        surface.screen_chars_to_string()
    };
    let wide = draw(80, 9);
    let line = wide.lines().nth(4).expect("the middle row");
    assert_eq!(line.trim(), text);
    let left = line.len() - line.trim_start().len();
    assert_eq!(left, (80 - text.len()) / 2);
    let narrow = draw(24, 9);
    let joined = narrow.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(joined, text, "nothing is lost: {narrow:?}");
}

/// Compare the pinned list with the zones that still need a placeholder.
fn ratchet_errors(pinned: &str, seats: &[Zone], all: &[Zone]) -> Vec<String> {
    let listed: Vec<&str> = pinned
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let name = |zone: &Zone| format!("{zone:?}");
    let mut errors = Vec::new();
    for seat in seats {
        if !listed.contains(&name(seat).as_str()) {
            errors.push(format!(
                "{seat:?} is a placeholder on a remote server but is not listed: \
                 do NOT add it, the list only shrinks; stream the zone instead"
            ));
        }
    }
    for line in listed {
        if !all.iter().any(|zone| name(zone) == line) {
            errors.push(format!("{line} is not a zone any more: delete the line"));
        } else if !seats.iter().any(|zone| name(zone) == line) {
            errors.push(format!(
                "{line} no longer needs a placeholder: delete the line"
            ));
        }
    }
    errors
}

#[test]
fn remote_zones_ratchet_matches_seat_zones() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test/remote-zones-ratchet.txt");
    let pinned = std::fs::read_to_string(&path).expect("the remote-zones ratchet");
    let seats: Vec<Zone> = Zone::ALL
        .into_iter()
        .filter(|zone| zone.remote_source() == Source::Seat)
        .collect();
    let errors = ratchet_errors(&pinned, &seats, &Zone::ALL);
    assert!(
        errors.is_empty(),
        "{}:\n{}",
        path.display(),
        errors.join("\n")
    );
}

#[test]
fn remote_zones_ratchet_catches_growth_progress_and_stale_names() {
    let errors =
        |pinned: &str, seats: &[Zone]| ratchet_errors(pinned, seats, &Zone::ALL).join("\n");
    assert_eq!(errors("# note\n\nPanel\n", &[Zone::Panel]), "");
    assert!(errors("", &[Zone::Panel]).contains("do NOT add it, the list only shrinks"));
    assert!(errors("Panel\n", &[]).contains("delete the line"));
    assert!(errors("Gutter\n", &[]).contains("not a zone any more"));
}
