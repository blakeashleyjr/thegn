use super::*;

fn q(ctx: Ctx) -> Query {
    Query { ctx, locked: false }
}

fn press(km: &Keymap, st: &mut SeqState, ctx: Ctx, key: Key, mods: Mods) -> Feed {
    km.feed(st, key, mods, q(ctx), Instant::now())
}

fn once(ctx: Ctx, key: Key, mods: Mods) -> Feed {
    press(&Keymap::new(), &mut SeqState::default(), ctx, key, mods)
}

fn act(a: UiAction) -> Feed {
    Feed::Action(a)
}

fn leader(km: &Keymap, st: &mut SeqState, ctx: Ctx) -> Feed {
    press(km, st, ctx, Key::Char(' '), cs())
}

#[test]
fn the_default_table_has_no_conflicts() {
    let km = Keymap::new();
    assert_eq!(km.conflicts(), vec![], "{:#?}", km.conflicts());
}

#[test]
fn reserved_chords_reach_the_app_from_an_interactive_pane() {
    use Ctx::PaneInteractive as I;
    for (key, mods, want) in [
        (Key::Char('P'), cs(), UiAction::OpenPalette),
        (Key::Char('p'), cs(), UiAction::OpenPalette),
        (Key::Char('B'), cs(), UiAction::ToggleSidebar),
        (Key::Char('Q'), cs(), UiAction::Quit),
        (Key::Char('K'), cs(), UiAction::ToggleKeyLock),
        (Key::Tab, Mods::CTRL, UiAction::NextTab),
        (Key::Tab, cs(), UiAction::PrevTab),
        (Key::PageDown, Mods::CTRL, UiAction::NextTab),
        (Key::PageUp, Mods::CTRL, UiAction::PrevTab),
        (Key::Insert, Mods::SHIFT, UiAction::Paste),
        (Key::PageUp, Mods::SHIFT, UiAction::ScrollUp),
        (Key::PageDown, Mods::SHIFT, UiAction::ScrollDown),
    ] {
        assert_eq!(
            once(I, key, mods),
            act(want.clone()),
            "{key:?} {mods:?} -> {want:?}"
        );
    }
    assert_eq!(
        once(I, Key::Char('r'), Mods::CTRL | Mods::ALT),
        act(UiAction::ToggleRecorder),
        "Ctrl+Alt+R toggles the native GUI recorder"
    );
}

#[test]
fn copy_has_one_chord_for_the_selection_and_one_for_the_whole_pane() {
    for ctx in [
        Ctx::PaneInteractive,
        Ctx::PaneObserver,
        Ctx::Chrome,
        Ctx::Panel,
    ] {
        assert_eq!(
            once(ctx, Key::Char('c'), Mods::CTRL | Mods::ALT),
            act(UiAction::CopyPane),
            "{ctx:?} Ctrl+Alt+C"
        );
        assert_eq!(
            once(ctx, Key::Char('C'), cs()),
            act(UiAction::CopySelection),
            "{ctx:?} Ctrl+Shift+C"
        );
    }
}

#[test]
fn tab_and_pane_rearranging_use_the_tuis_chords() {
    let tab = Mods::ALT | Mods::SHIFT;
    let pane = Mods::CTRL | Mods::ALT | Mods::SHIFT;
    // Shift+Alt+←/→ move the tab; a program that wants them keeps them.
    assert_eq!(once(Ctx::PaneInteractive, Key::Left, tab), Feed::Pass);
    assert_eq!(once(Ctx::PaneInteractive, Key::Right, tab), Feed::Pass);
    for ctx in [Ctx::Chrome, Ctx::PaneObserver] {
        assert_eq!(once(ctx, Key::Left, tab), act(UiAction::MoveTabLeft));
        assert_eq!(once(ctx, Key::Right, tab), act(UiAction::MoveTabRight));
    }
    // Ctrl+Alt+Shift+←/→/B are reserved: they reach the app from a typing pane.
    for ctx in [Ctx::PaneInteractive, Ctx::PaneObserver, Ctx::Chrome] {
        for (key, want) in [
            (Key::Left, UiAction::MovePaneToPrevTab),
            (Key::Right, UiAction::MovePaneToNextTab),
            (Key::Char('b'), UiAction::BreakPaneToTab),
            (Key::Char('B'), UiAction::BreakPaneToTab),
        ] {
            assert_eq!(
                once(ctx, key, pane),
                act(want.clone()),
                "{ctx:?} {key:?} -> {want:?}"
            );
        }
    }
}

#[test]
fn tab_and_pane_rearranging_are_reachable_from_the_leader_in_every_context() {
    let km = Keymap::new();
    for ctx in [Ctx::PaneInteractive, Ctx::PaneObserver, Ctx::Chrome] {
        for (key, mods, want) in [
            (Key::Left, Mods::ALT, UiAction::MoveTabLeft),
            (Key::Right, Mods::ALT, UiAction::MoveTabRight),
            (
                Key::Left,
                Mods::CTRL | Mods::ALT,
                UiAction::MovePaneToPrevTab,
            ),
            (
                Key::Right,
                Mods::CTRL | Mods::ALT,
                UiAction::MovePaneToNextTab,
            ),
            (Key::Char('!'), Mods::SHIFT, UiAction::BreakPaneToTab),
        ] {
            let mut st = SeqState::default();
            assert_eq!(leader(&km, &mut st, ctx), Feed::Pending, "{ctx:?}");
            assert_eq!(
                press(&km, &mut st, ctx, key, mods),
                act(want.clone()),
                "{ctx:?} leader {key:?} {mods:?}"
            );
        }
    }
}

#[test]
fn what_a_terminal_program_uses_goes_to_the_program() {
    use Ctx::PaneInteractive as I;
    for (key, mods) in [
        (Key::Char('b'), Mods::ALT),
        (Key::Char('w'), Mods::ALT),
        (Key::Char('x'), Mods::ALT),
        (Key::Char('t'), Mods::ALT),
        (Key::Char('1'), Mods::ALT),
        (Key::Char('9'), Mods::ALT),
        (Key::Char('\\'), Mods::ALT),
        (Key::Char('-'), Mods::ALT),
        (Key::Left, Mods::ALT),
        (Key::Down, Mods::ALT),
        (Key::F(1), Mods::NONE),
        (Key::F(2), Mods::NONE),
        (Key::Char('k'), Mods::CTRL),
        (Key::Char(' '), Mods::CTRL),
        (Key::Char('-'), Mods::CTRL),
        (Key::Char('='), Mods::CTRL),
        (Key::Char('0'), Mods::CTRL),
        (Key::Char('c'), Mods::CTRL),
        (Key::Escape, Mods::NONE),
        (Key::Char('j'), Mods::NONE),
    ] {
        assert_eq!(once(I, key, mods), Feed::Pass, "{key:?} {mods:?}");
    }
}

#[test]
fn the_same_keys_are_app_chords_wherever_no_program_is_typing() {
    for ctx in [Ctx::Chrome, Ctx::PaneObserver] {
        for (key, mods, want) in [
            (Key::Char('b'), Mods::ALT, UiAction::ToggleSidebar),
            (
                Key::Char('b'),
                Mods::CTRL | Mods::ALT,
                UiAction::OpenPipelineBoard,
            ),
            (Key::Char('w'), Mods::ALT, UiAction::NewWorktree),
            (Key::Char('1'), Mods::ALT, UiAction::SummonWorktree(1)),
            (Key::Left, Mods::ALT, UiAction::NavPane(Move::Left)),
            (Key::F(1), Mods::NONE, UiAction::OpenHelp),
            (Key::Char('k'), Mods::CTRL, UiAction::FocusPane(Move::Up)),
            (Key::Char(' '), Mods::CTRL, UiAction::OpenPalette),
            (Key::Char('-'), Mods::CTRL, UiAction::ZoomOut),
        ] {
            assert_eq!(
                once(ctx, key, mods),
                act(want.clone()),
                "{ctx:?} {key:?} {mods:?}"
            );
        }
    }
}

#[test]
fn leader_then_key_runs_the_action_in_every_context() {
    let km = Keymap::new();
    for ctx in [Ctx::PaneInteractive, Ctx::PaneObserver, Ctx::Chrome] {
        for (key, mods, want) in [
            (Key::Char('b'), Mods::NONE, UiAction::ToggleSidebar),
            (Key::Char('p'), Mods::NONE, UiAction::OpenPalette),
            (Key::Char('1'), Mods::NONE, UiAction::SwitchTab(0)),
            (Key::Char('h'), Mods::NONE, UiAction::FocusPane(Move::Left)),
            (Key::Left, Mods::NONE, UiAction::FocusPane(Move::Left)),
            (Key::Char('+'), Mods::SHIFT, UiAction::ZoomIn),
            (Key::Char('<'), Mods::SHIFT, UiAction::SidebarNarrower),
        ] {
            let mut st = SeqState::default();
            assert_eq!(leader(&km, &mut st, ctx), Feed::Pending, "{ctx:?}");
            assert!(st.is_pending());
            assert_eq!(
                press(&km, &mut st, ctx, key, mods),
                act(want.clone()),
                "{ctx:?} leader {key:?}"
            );
            assert!(
                !st.is_pending() && st.deadline().is_none(),
                "a finished sequence leaves no timer"
            );
        }
    }
}

#[test]
fn a_key_that_does_not_continue_the_sequence_aborts_and_is_swallowed() {
    let km = Keymap::new();
    let mut st = SeqState::default();
    leader(&km, &mut st, Ctx::PaneInteractive);
    assert_eq!(
        press(&km, &mut st, Ctx::PaneInteractive, Key::Escape, Mods::NONE),
        Feed::Aborted
    );
    assert!(!st.is_pending());
    // The next key starts fresh.
    assert_eq!(
        press(
            &km,
            &mut st,
            Ctx::PaneInteractive,
            Key::Char('b'),
            Mods::NONE
        ),
        Feed::Pass
    );
}

#[test]
fn a_pending_sequence_times_out_and_only_then_has_a_deadline() {
    let km = Keymap::new();
    let mut st = SeqState::default();
    assert_eq!(st.deadline(), None);
    let t0 = Instant::now();
    km.feed(&mut st, Key::Char(' '), cs(), q(Ctx::PaneObserver), t0);
    assert_eq!(st.deadline(), Some(t0 + SEQUENCE_TIMEOUT));
    assert!(!st.expire(t0 + SEQUENCE_TIMEOUT - Duration::from_millis(1)));
    assert!(st.is_pending());
    assert!(st.expire(t0 + SEQUENCE_TIMEOUT));
    assert!(!st.is_pending());
    assert_eq!(st.deadline(), None);
}

#[test]
fn each_key_of_a_sequence_restarts_the_timeout() {
    let mut km = Keymap::new();
    km.apply_overrides(&[("quit", "leader y z")]);
    let mut st = SeqState::default();
    let t0 = Instant::now();
    let step = Duration::from_millis(1000);
    assert_eq!(
        km.feed(&mut st, Key::Char(' '), cs(), q(Ctx::PaneObserver), t0),
        Feed::Pending
    );
    assert_eq!(
        km.feed(
            &mut st,
            Key::Char('y'),
            Mods::NONE,
            q(Ctx::PaneObserver),
            t0 + step
        ),
        Feed::Pending
    );
    assert_eq!(st.deadline(), Some(t0 + step + SEQUENCE_TIMEOUT));
    assert_eq!(
        km.feed(
            &mut st,
            Key::Char('z'),
            Mods::NONE,
            q(Ctx::PaneObserver),
            t0 + step * 2
        ),
        act(UiAction::Quit)
    );
}

#[test]
fn the_key_lock_leaves_only_the_lock_chord() {
    let km = Keymap::new();
    let locked = Query {
        ctx: Ctx::PaneInteractive,
        locked: true,
    };
    let mut st = SeqState::default();
    let now = Instant::now();
    for (key, mods) in [
        (Key::Char('P'), cs()),
        (Key::Char(' '), cs()),
        (Key::Tab, Mods::CTRL),
        (Key::PageUp, Mods::SHIFT),
    ] {
        assert_eq!(
            km.feed(&mut st, key, mods, locked, now),
            Feed::Pass,
            "{key:?}"
        );
    }
    assert_eq!(
        km.feed(&mut st, Key::Char('K'), cs(), locked, now),
        act(UiAction::ToggleKeyLock)
    );
    // The lock only guards an interactive pane: the sidebar keeps its keys.
    let side = Query {
        ctx: Ctx::Chrome,
        locked: true,
    };
    assert_eq!(
        km.feed(&mut st, Key::Char('P'), cs(), side, now),
        act(UiAction::OpenPalette)
    );
}

#[test]
fn app_first_lets_every_chord_win_in_an_interactive_pane() {
    let mut km = Keymap::new();
    km.app_first = true;
    let mut st = SeqState::default();
    let now = Instant::now();
    let i = q(Ctx::PaneInteractive);
    assert_eq!(
        km.feed(&mut st, Key::Char('b'), Mods::ALT, i, now),
        act(UiAction::ToggleSidebar)
    );
    assert_eq!(
        km.feed(&mut st, Key::F(1), Mods::NONE, i, now),
        act(UiAction::OpenHelp)
    );
    assert_eq!(
        km.feed(&mut st, Key::Char('k'), Mods::CTRL, i, now),
        act(UiAction::FocusPane(Move::Up))
    );
    // Unbound keys still type.
    assert_eq!(
        km.feed(&mut st, Key::Char('c'), Mods::CTRL, i, now),
        Feed::Pass
    );
}

#[test]
fn cmd_is_never_sent_to_a_program_and_reads_as_ctrl() {
    use Ctx::PaneInteractive as I;
    // Cmd+Shift+P folds to Ctrl+Shift+P.
    assert_eq!(
        once(I, Key::Char('P'), Mods::SUPER | Mods::SHIFT),
        act(UiAction::OpenPalette)
    );
    // Cmd+K folds to the yielding Ctrl+K focus chord, but Cmd never reaches a program.
    assert_eq!(
        once(I, Key::Char('k'), Mods::SUPER),
        act(UiAction::FocusPane(Move::Up))
    );
    // Cmd+V is its own literal binding (paste), not Ctrl+V.
    assert_eq!(once(I, Key::Char('v'), Mods::SUPER), act(UiAction::Paste));
    assert_eq!(once(I, Key::Char('v'), Mods::CTRL), Feed::Pass);
    // Cmd+-: Ctrl+- folded.
    assert_eq!(once(I, Key::Char('-'), Mods::SUPER), act(UiAction::ZoomOut));
}

#[test]
fn contexts_do_not_leak() {
    // Sidebar keys only in the sidebar.
    assert_eq!(
        once(Ctx::Chrome, Key::Char('j'), Mods::NONE),
        act(UiAction::Sidebar(SidebarKey::Down))
    );
    assert_eq!(
        once(Ctx::PaneObserver, Key::Char('j'), Mods::NONE),
        Feed::Pass
    );
    assert_eq!(
        once(Ctx::PaneInteractive, Key::Char('j'), Mods::NONE),
        Feed::Pass
    );
    // Palette keys only in the palette, and nothing global leaks into it.
    assert_eq!(
        once(Ctx::Palette, Key::Enter, Mods::NONE),
        act(UiAction::PaletteNav(PaletteKey::Run))
    );
    assert_eq!(
        once(Ctx::Palette, Key::Escape, Mods::NONE),
        act(UiAction::ClosePalette)
    );
    assert_eq!(
        once(Ctx::Palette, Key::Char('P'), cs()),
        act(UiAction::ClosePalette)
    );
    assert_eq!(once(Ctx::Palette, Key::Char('Q'), cs()), Feed::Pass);
    assert_eq!(once(Ctx::Palette, Key::Char('b'), Mods::ALT), Feed::Pass);
    assert_eq!(once(Ctx::Palette, Key::Char(' '), cs()), Feed::Pass);
    assert_eq!(
        once(Ctx::PaneObserver, Key::Escape, Mods::NONE),
        act(UiAction::BackToSidebar)
    );
    assert_eq!(
        once(Ctx::Chrome, Key::Escape, Mods::NONE),
        act(UiAction::FocusCenter)
    );
    assert_eq!(once(Ctx::TextInput, Key::Char('P'), cs()), Feed::Pass);
}

#[test]
fn which_key_lists_the_next_keys_of_a_pending_sequence() {
    let km = Keymap::new();
    let mut st = SeqState::default();
    assert!(km.continuations(&st, q(Ctx::PaneObserver)).is_empty());
    leader(&km, &mut st, Ctx::PaneObserver);
    let next = km.continuations(&st, q(Ctx::PaneObserver));
    assert!(
        next.contains(&("B".to_string(), UiAction::ToggleSidebar)),
        "{next:?}"
    );
    let mut keys: Vec<&String> = next.iter().map(|(k, _)| k).collect();
    keys.dedup();
    assert_eq!(keys.len(), next.len(), "one entry per next key");
}

#[test]
fn a_complete_binding_beats_a_longer_one_it_prefixes() {
    let km = Keymap::with_bindings(
        default_leader(),
        vec![
            Binding {
                seq: vec![Step::Chord(Chord::ch(Mods::CTRL, 'x'))],
                when: Ctxs::GLOBAL,
                mode: None,
                yields: false,
                action: UiAction::Quit,
                source: Source::User,
            },
            Binding {
                seq: vec![
                    Step::Chord(Chord::ch(Mods::CTRL, 'x')),
                    Step::Chord(Chord::ch(Mods::NONE, 'c')),
                ],
                when: Ctxs::GLOBAL,
                mode: None,
                yields: false,
                action: UiAction::Refresh,
                source: Source::User,
            },
        ],
    );
    assert_eq!(
        press(
            &km,
            &mut SeqState::default(),
            Ctx::Chrome,
            Key::Char('x'),
            Mods::CTRL
        ),
        act(UiAction::Quit)
    );
    let c = km.conflicts();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].kind, ConflictKind::PrefixShadow);
}

// ---- conflict detection -------------------------------------------------

fn bind(seq: &str, when: Ctxs, action: UiAction) -> Binding {
    Binding {
        seq: parse(seq).unwrap(),
        when,
        mode: None,
        yields: false,
        action,
        source: Source::User,
    }
}

#[test]
fn conflicts_are_ambiguous_redundant_or_prefix_shadowed_and_respect_contexts() {
    let leader = default_leader();
    let v = vec![
        bind("Ctrl x", Ctxs::GLOBAL, UiAction::Quit),
        bind("Ctrl x", Ctxs::CHROME, UiAction::Refresh), // ambiguous with the first in the sidebar
        bind("Ctrl x", Ctxs::PALETTE, UiAction::Refresh), // palette is not in GLOBAL: no conflict
        bind("Ctrl y", Ctxs::GLOBAL, UiAction::Quit),
        bind("Ctrl y", Ctxs::UI, UiAction::Quit), // redundant
        bind("g", Ctxs::UI, UiAction::Refresh),
        bind("g g", Ctxs::PANE_OBSERVER, UiAction::ZoomIn), // `g` shadows `g g` in the observer
    ];
    let c = conflicts(&v, &leader);
    let kinds: Vec<_> = c
        .iter()
        .map(|c| (c.kind.clone(), c.first.as_str(), c.second.as_str()))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (ConflictKind::Ambiguous, "Ctrl+X", "Ctrl+X"),
            (ConflictKind::Redundant, "Ctrl+Y", "Ctrl+Y"),
            (ConflictKind::PrefixShadow, "G", "G G"),
        ]
    );
    assert_eq!(c[0].contexts, vec![Ctx::Chrome]);
}

// ---- overrides ----------------------------------------------------------

#[test]
fn an_override_replaces_the_default_triggers_of_that_action() {
    let mut km = Keymap::new();
    let rep = km.apply_overrides(&[("palette", "Ctrl Alt x")]);
    assert!(rep.errors.is_empty());
    assert_eq!(
        km.labels_for(&UiAction::OpenPalette),
        vec!["Ctrl+Alt+X".to_string()]
    );
    assert_eq!(
        once_with(
            &km,
            Ctx::PaneInteractive,
            Key::Char('x'),
            Mods::CTRL | Mods::ALT
        ),
        act(UiAction::OpenPalette)
    );
    // The old default chords are gone.
    assert_eq!(
        once_with(&km, Ctx::PaneObserver, Key::Char(' '), Mods::CTRL),
        Feed::Pass
    );
}

#[test]
fn shared_decoder_routes_reserved_chords_and_replaced_defaults() {
    let mut km = Keymap::new();
    let mut st = SeqState::default();
    assert_eq!(
        press(&km, &mut st, Ctx::PaneObserver, Key::Char('k'), Mods::CTRL),
        act(UiAction::OpenPalette)
    );

    let report = km.apply_overrides(&[("palette", "Ctrl Alt x")]);
    assert!(report.errors.is_empty());
    assert_eq!(
        press(&km, &mut st, Ctx::PaneObserver, Key::Char('k'), Mods::CTRL),
        Feed::Pass,
        "the replaced default chord no longer resolves"
    );
    assert_eq!(
        press(
            &km,
            &mut st,
            Ctx::PaneObserver,
            Key::Char('x'),
            Mods::CTRL | Mods::ALT
        ),
        act(UiAction::OpenPalette)
    );
}

fn once_with(km: &Keymap, ctx: Ctx, key: Key, mods: Mods) -> Feed {
    press(km, &mut SeqState::default(), ctx, key, mods)
}

#[test]
fn a_user_binding_is_reserved_and_claims_its_trigger_from_a_default() {
    let mut km = Keymap::new();
    // Alt+b was the sidebar toggle (yielding, default): the user gives it to Refresh.
    let rep = km.apply_overrides(&[("gui-refresh", "Alt b")]);
    assert_eq!(
        rep.displaced,
        vec![("Alt+B".to_string(), UiAction::ToggleSidebar)]
    );
    // A user binding does not yield to the program: the user asked for it.
    assert_eq!(
        once_with(&km, Ctx::PaneInteractive, Key::Char('b'), Mods::ALT),
        act(UiAction::Refresh)
    );
}

#[test]
fn shared_setup_wizard_id_resolves_a_user_binding() {
    let mut km = Keymap::new();
    let report = km.apply_overrides(&[("setup-wizard", "Alt Shift z")]);

    assert!(report.errors.is_empty(), "{:#?}", report.errors);
    assert_eq!(
        once_with(
            &km,
            Ctx::PaneInteractive,
            Key::Char('z'),
            Mods::ALT | Mods::SHIFT
        ),
        act(UiAction::SetupWizard)
    );
}

#[test]
fn a_summon_id_bound_in_keybinds_dispatches() {
    let mut km = Keymap::new();
    let report = km.apply_overrides(&[("summon-worktree-2", "Ctrl Shift 2")]);
    assert!(report.errors.is_empty(), "{:#?}", report.errors);
    assert_eq!(
        once_with(
            &km,
            Ctx::PaneInteractive,
            Key::Char('2'),
            Mods::CTRL | Mods::SHIFT
        ),
        act(UiAction::SummonWorktree(2))
    );
}

#[test]
fn a_bare_key_override_never_steals_typing() {
    let mut km = Keymap::new();
    km.apply_overrides(&[("gui-refresh", "g g")]);
    let mut st = SeqState::default();
    let now = Instant::now();
    // In an interactive pane `g` is just a letter.
    assert_eq!(
        km.feed(
            &mut st,
            Key::Char('g'),
            Mods::NONE,
            q(Ctx::PaneInteractive),
            now
        ),
        Feed::Pass
    );
    assert!(!st.is_pending());
    // In an observer pane it is a sequence.
    assert_eq!(
        km.feed(
            &mut st,
            Key::Char('g'),
            Mods::NONE,
            q(Ctx::PaneObserver),
            now
        ),
        Feed::Pending
    );
    assert_eq!(
        km.feed(
            &mut st,
            Key::Char('g'),
            Mods::NONE,
            q(Ctx::PaneObserver),
            now
        ),
        act(UiAction::Refresh)
    );
}

#[test]
fn overrides_report_bad_lines_and_can_unbind() {
    let mut km = Keymap::new();
    let rep = km.apply_overrides(&[
        ("no-such-action", "Alt x"),
        ("quit", "Ctrl"),
        ("toggle-sidebar", "none"),
        ("close-pane", ""),
    ]);
    assert_eq!(rep.errors.len(), 2);
    assert!(matches!(&rep.errors[0], OverrideError::UnknownAction(id) if id == "no-such-action"));
    assert!(matches!(&rep.errors[1], OverrideError::BadChord { id, .. } if id == "quit"));
    // Unbinding removes every trigger, leader sequences included.
    assert!(km.labels_for(&UiAction::ToggleSidebar).is_empty());
    assert!(km.labels_for(&UiAction::ClosePane).is_empty());
    // A line that does not parse leaves the action's defaults alone.
    assert!(!km.labels_for(&UiAction::Quit).is_empty());
}

#[test]
fn the_leader_can_be_rebound_and_sequences_follow() {
    let mut km = Keymap::new();
    km.leader = Chord::ch(Mods::CTRL | Mods::ALT, 'a');
    let mut st = SeqState::default();
    let now = Instant::now();
    assert_eq!(
        km.feed(&mut st, Key::Char(' '), cs(), q(Ctx::PaneObserver), now),
        Feed::Pass,
        "the old leader is just a key now"
    );
    assert_eq!(
        km.feed(
            &mut st,
            Key::Char('a'),
            Mods::CTRL | Mods::ALT,
            q(Ctx::PaneObserver),
            now
        ),
        Feed::Pending
    );
    assert_eq!(
        km.feed(
            &mut st,
            Key::Char('b'),
            Mods::NONE,
            q(Ctx::PaneObserver),
            now
        ),
        act(UiAction::ToggleSidebar)
    );
    assert!(
        km.labels_for(&UiAction::ToggleSidebar)
            .contains(&"Ctrl+Alt+A B".to_string())
    );
}

#[test]
fn a_mode_override_applied_after_a_daemon_layer_survives_it() {
    // The order `App::refresh_keymap_from_config` rebuilds in: shipped
    // defaults, local flat overrides, the daemon's layers (which replace an
    // action in every mode), then the local mode-scoped overrides.
    let now = Instant::now();
    let mut km = Keymap::new();
    let report = km.apply_preferred_overrides(&[("toggle-sidebar", "Ctrl Alt F9")]);
    assert!(report.errors.is_empty(), "{report:?}");
    let report = km.apply_mode_overrides(
        crate::actions::InputMode::VimNormal,
        &[("mode-vim-insert", "none")],
    );
    assert!(report.errors.is_empty(), "{report:?}");
    let feed = |km: &Keymap, key, mods| {
        km.feed_in_mode(
            &mut SeqState::default(),
            key,
            mods,
            q(Ctx::PaneInteractive),
            crate::actions::InputMode::VimNormal,
            now,
        )
    };
    assert_eq!(
        feed(&km, Key::Char('i'), Mods::NONE),
        Feed::Pass,
        "the unbound mode selector reaches the program"
    );
    assert_eq!(
        feed(&km, Key::F(9), Mods::CTRL | Mods::ALT),
        act(UiAction::ToggleSidebar),
        "the daemon layer still dispatches in the mode"
    );
}

#[test]
fn the_second_lane_actions_use_the_tuis_chords_and_yield_to_programs() {
    // Ctrl+/, Alt+R and Alt+Y are the TUI's own; a program may want each, so
    // they pass to it from an interactive pane and act everywhere else.
    for (key, mods, want) in [
        (Key::Char('/'), Mods::CTRL, UiAction::SearchGlobal),
        (Key::Char('r'), Mods::ALT, UiAction::EnterReplay),
        (Key::Char('y'), Mods::ALT, UiAction::OpenYazi),
    ] {
        assert_eq!(
            once(Ctx::PaneInteractive, key, mods),
            Feed::Pass,
            "{want:?} yields to the program"
        );
        for ctx in [Ctx::Chrome, Ctx::PaneObserver, Ctx::Panel] {
            assert_eq!(
                once(ctx, key, mods),
                act(want.clone()),
                "{ctx:?} {key:?} -> {want:?}"
            );
        }
    }
    // The chords the TUI has no binding for stay unbound (palette only).
    for want in [
        UiAction::ExportCast,
        UiAction::CycleDrawer,
        UiAction::PickDrawer,
        UiAction::SandboxProfile,
    ] {
        assert!(
            Keymap::new().bindings().iter().all(|b| b.action != want),
            "{want:?} has no default chord, as in the TUI"
        );
    }
}

#[test]
fn the_second_lane_actions_are_reachable_from_the_leader_in_every_context() {
    let km = Keymap::new();
    for ctx in [Ctx::PaneInteractive, Ctx::PaneObserver, Ctx::Chrome] {
        for (key, mods, want) in [
            (Key::Char('G'), Mods::SHIFT, UiAction::SearchGlobal),
            (Key::Char('E'), Mods::SHIFT, UiAction::EnterReplay),
            (Key::Char('O'), Mods::SHIFT, UiAction::ToggleFilesDrawer),
            (Key::Char('Y'), Mods::SHIFT, UiAction::OpenYazi),
        ] {
            let mut st = SeqState::default();
            assert_eq!(leader(&km, &mut st, ctx), Feed::Pending, "{ctx:?}");
            assert_eq!(
                press(&km, &mut st, ctx, key, mods),
                act(want.clone()),
                "{ctx:?} leader {key:?} {mods:?}"
            );
        }
    }
}

#[test]
fn the_tuis_files_drawer_chord_stays_the_guis_file_search() {
    // Ctrl+Alt+F is `gui-search-files` here, so `files-drawer` has the leader
    // form only; the default table must not bind it twice.
    assert_eq!(
        once(Ctx::PaneObserver, Key::Char('f'), Mods::CTRL | Mods::ALT),
        act(UiAction::SearchFiles)
    );
}
