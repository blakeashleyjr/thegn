use super::*;
use crate::actions::{Ctx, Feed, InputMode, Keymap, Query, SeqState, UiAction};
use crate::app::{App, Effect, UiEvent};
use crate::{
    demo,
    net::{NetCmd, NetEvent},
    theme::Theme,
};
use thegn_gfx::pacing::Instant;

fn ch(s: &str) -> Key {
    Key::Character(s.into())
}

fn win() -> KeyPolicy {
    KeyPolicy {
        host: Host::Windows,
        option_as_meta: false,
    }
}

fn linux() -> KeyPolicy {
    KeyPolicy {
        host: Host::Other,
        option_as_meta: false,
    }
}

fn mac(option_as_meta: bool) -> KeyPolicy {
    KeyPolicy {
        host: Host::Mac,
        option_as_meta,
    }
}

/// One platform key event, driven through a gate the way the shell does:
/// modifier keys first, then the platform's modifier flags, then the key.
struct Ev {
    policy: KeyPolicy,
    held: Vec<ModKey>,
    reported: Mods,
    logical: Key,
    location: KeyLocation,
    text: Option<&'static str>,
    physical: Option<KeyCode>,
}

impl Ev {
    fn new(policy: KeyPolicy, logical: Key) -> Self {
        Self {
            policy,
            held: vec![],
            reported: Mods::NONE,
            logical,
            location: KeyLocation::Standard,
            text: None,
            physical: None,
        }
    }
    fn held(mut self, m: &[ModKey]) -> Self {
        self.held = m.to_vec();
        self
    }
    fn reported(mut self, m: Mods) -> Self {
        self.reported = m;
        self
    }
    fn text(mut self, t: &'static str) -> Self {
        self.text = Some(t);
        self
    }
    fn phys(mut self, c: KeyCode) -> Self {
        self.physical = Some(c);
        self
    }
    fn run(self) -> KeyInput {
        let mut g = ChordGate::with_policy(self.policy);
        let none = KeyFact {
            key: None,
            text: None,
            physical: None,
        };
        for m in &self.held {
            assert!(g.on_key(none.clone(), Some(*m), true).is_none());
        }
        if self.reported != Mods::NONE {
            assert!(g.on_modifiers(self.reported).is_none());
        }
        let fact = key_fact(&self.logical, self.location, self.text, self.physical);
        assert!(
            g.on_key(fact, modifier_key(&self.logical, self.location), true)
                .is_none()
        );
        g.flush().expect("a pending key")
    }
}

fn text(c: char) -> KeyInput {
    KeyInput {
        key: Some(TKey::Char(c)),
        text: Some(c.to_string()),
        mods: Mods::NONE,
    }
}

use ModKey::{AltGr, Ctrl as CtrlKey, LeftAlt, Super as SuperKey};

// ---- AltGr is text, not Alt -------------------------------------------------

#[test]
fn german_altgr_characters_are_text_on_every_platform_shape() {
    for (logical, t, phys) in [
        ("\\", "\\", KeyCode::Minus),
        ("{", "{", KeyCode::Digit7),
        ("@", "@", KeyCode::KeyQ),
        ("€", "€", KeyCode::KeyE),
        ("|", "|", KeyCode::IntlBackslash),
    ] {
        let c = t.chars().next().unwrap();
        // Windows: AltGr is a real AltGraph key plus the fake Ctrl, flags say Ctrl+Alt.
        let w = Ev::new(win(), ch(logical))
            .held(&[CtrlKey, AltGr])
            .reported(Mods::CTRL | Mods::ALT)
            .text(t)
            .phys(phys)
            .run();
        assert_eq!(w, text(c), "windows {t}");
        // X11 / Wayland: the AltGraph key is held, the flags say nothing.
        let x = Ev::new(linux(), ch(logical))
            .held(&[AltGr])
            .text(t)
            .phys(phys)
            .run();
        assert_eq!(x, text(c), "linux {t}");
        // Browser on Windows: no separate modifier keys, only Ctrl+Alt flags.
        let b = Ev::new(linux(), ch(logical))
            .reported(Mods::CTRL | Mods::ALT)
            .text(t)
            .phys(phys)
            .run();
        assert_eq!(b, text(c), "web {t}");
    }
}

#[test]
fn altgr_backslash_does_not_match_the_alt_backslash_split_binding() {
    let km = Keymap::new();
    let k = Ev::new(win(), ch("\\"))
        .held(&[CtrlKey, AltGr])
        .reported(Mods::CTRL | Mods::ALT)
        .text("\\")
        .run();
    let mut st = SeqState::default();
    let feed = km.feed(
        &mut st,
        k.key.unwrap(),
        k.mods,
        Query {
            ctx: Ctx::PaneObserver,
            locked: false,
        },
        Instant::now(),
    );
    assert_eq!(
        feed,
        Feed::Pass,
        "AltGr+ß must type a backslash, not split the pane"
    );
    // The real Alt+\ chord still splits.
    let alt = Ev::new(linux(), ch("\\"))
        .reported(Mods::ALT)
        .text("\\")
        .phys(KeyCode::Backslash)
        .run();
    assert_eq!(alt.mods, Mods::ALT);
    let feed = km.feed(
        &mut st,
        alt.key.unwrap(),
        alt.mods,
        Query {
            ctx: Ctx::PaneObserver,
            locked: false,
        },
        Instant::now(),
    );
    assert_eq!(feed, Feed::Action(UiAction::SplitRight));
}

#[test]
fn french_and_polish_layers() {
    // fr-FR: AltGr+0 -> @, AltGr+é -> ~, AltGr+( -> [
    for (t, phys) in [
        ("@", KeyCode::Digit0),
        ("~", KeyCode::Digit2),
        ("[", KeyCode::Digit5),
        ("#", KeyCode::Digit3),
    ] {
        let k = Ev::new(win(), ch(t))
            .held(&[CtrlKey, AltGr])
            .reported(Mods::CTRL | Mods::ALT)
            .text(t)
            .phys(phys)
            .run();
        assert_eq!(k, text(t.chars().next().unwrap()), "fr {t}");
    }
    // pl-PL programmer: Right Alt + a/e/s -> ą/ę/ś, with Shift -> Ą.
    for (t, phys) in [
        ("ą", KeyCode::KeyA),
        ("ę", KeyCode::KeyE),
        ("ś", KeyCode::KeyS),
        ("Ą", KeyCode::KeyA),
    ] {
        let reported = if t == "Ą" {
            Mods::CTRL | Mods::ALT | Mods::SHIFT
        } else {
            Mods::CTRL | Mods::ALT
        };
        let k = Ev::new(win(), ch(t))
            .reported(reported)
            .text(t)
            .phys(phys)
            .run();
        assert_eq!(k, text(t.chars().next().unwrap()), "pl {t}");
        assert_eq!(k.mods, Mods::NONE, "text carries no modifiers");
    }
}

#[test]
fn altgr_without_text_is_alt() {
    // AltGr+Left types nothing: it stays an Alt chord (the Windows fake Ctrl is dropped).
    let k = Ev::new(win(), Key::Named(NamedKey::ArrowLeft))
        .held(&[CtrlKey, AltGr])
        .reported(Mods::CTRL | Mods::ALT)
        .run();
    assert_eq!((k.key, k.mods), (Some(TKey::Left), Mods::ALT));
    let k = Ev::new(linux(), Key::Named(NamedKey::ArrowLeft))
        .held(&[AltGr])
        .run();
    assert_eq!((k.key, k.mods), (Some(TKey::Left), Mods::ALT));
}

#[test]
fn real_alt_and_ctrl_alt_chords_stay_chords() {
    // Alt+b on Linux: the layout still produces "b", but it is a chord.
    let k = Ev::new(linux(), ch("b"))
        .held(&[LeftAlt])
        .reported(Mods::ALT)
        .text("b")
        .phys(KeyCode::KeyB)
        .run();
    assert_eq!((k.key, k.mods), (Some(TKey::Char('b')), Mods::ALT));
    // Ctrl+Alt+s (the TUI's sidebar chord): the text is a control character, so no layer.
    let k = Ev::new(linux(), ch("s"))
        .reported(Mods::CTRL | Mods::ALT)
        .text("\u{13}")
        .phys(KeyCode::KeyS)
        .run();
    assert_eq!(
        (k.key, k.mods),
        (Some(TKey::Char('s')), Mods::CTRL | Mods::ALT)
    );
    // Windows Ctrl+Alt+Left with no AltGraph key down is a chord.
    let k = Ev::new(win(), Key::Named(NamedKey::ArrowLeft))
        .reported(Mods::CTRL | Mods::ALT)
        .run();
    assert_eq!((k.key, k.mods), (Some(TKey::Left), Mods::CTRL | Mods::ALT));
}

#[test]
#[cfg(target_arch = "wasm32")]
fn browser_ctrl_alt_rebinds_remain_chords_when_platform_supplies_text() {
    let input = Ev::new(linux(), ch("j"))
        .reported(Mods::CTRL | Mods::ALT)
        .text("∆")
        .phys(KeyCode::KeyJ)
        .run();
    assert_eq!(input.key, Some(TKey::Char('j')));
    assert_eq!(input.mods, Mods::CTRL | Mods::ALT);
    assert_eq!(input.text, None);
}

#[test]
fn a_released_altgr_stops_counting() {
    let mut g = ChordGate::with_policy(linux());
    let none = KeyFact {
        key: None,
        text: None,
        physical: None,
    };
    g.on_key(none.clone(), Some(AltGr), true);
    g.on_key(none, Some(AltGr), false);
    g.on_key(
        KeyFact {
            key: Some(TKey::Char('b')),
            text: Some("b".into()),
            physical: None,
        },
        None,
        true,
    );
    let k = g.flush().unwrap();
    assert_eq!((k.key, k.mods), (Some(TKey::Char('b')), Mods::NONE));
    assert_eq!(g.mod_state(), ModState::default());
}

// ---- macOS Option ------------------------------------------------------------

#[test]
fn mac_option_preserves_layout_text_while_exposing_the_meta_chord() {
    for (t, phys, base) in [
        ("¬", KeyCode::KeyL, 'l'),
        ("™", KeyCode::Digit2, '2'),
        ("å", KeyCode::KeyA, 'a'),
        ("∫", KeyCode::KeyB, 'b'),
    ] {
        let k = Ev::new(mac(false), ch(t))
            .held(&[LeftAlt])
            .reported(Mods::ALT)
            .text(t)
            .phys(phys)
            .run();
        assert_eq!(k.key, Some(TKey::Char(base)));
        assert_eq!(k.mods, Mods::ALT);
        assert_eq!(k.text.as_deref(), Some(t));
    }
}

#[test]
fn mac_option_dead_key_press_is_silent_until_composition_commits() {
    let dead = resolve(
        &KeyFact {
            key: None,
            text: None,
            physical: Some('e'),
        },
        ModState {
            alt: true,
            ..ModState::default()
        },
        mac(false),
    );
    assert_eq!(dead.key, None);
    assert_eq!(dead.text, None);
    assert_eq!(dead.mods, Mods::NONE);
}

#[test]
fn mac_option_navigation_keeps_its_named_alt_chord() {
    let navigation = resolve(
        &KeyFact {
            key: Some(TKey::Left),
            text: None,
            physical: None,
        },
        ModState {
            alt: true,
            ..ModState::default()
        },
        mac(false),
    );
    assert_eq!(navigation.key, Some(TKey::Left));
    assert_eq!(navigation.text, None);
    assert_eq!(navigation.mods, Mods::ALT);
}

#[test]
fn mac_option_as_meta_sends_the_base_letter_with_alt() {
    for (t, phys, base) in [
        ("¬", KeyCode::KeyL, 'l'),
        ("∫", KeyCode::KeyB, 'b'),
        ("å", KeyCode::KeyA, 'a'),
    ] {
        let k = Ev::new(mac(true), ch(t))
            .held(&[LeftAlt])
            .reported(Mods::ALT)
            .text(t)
            .phys(phys)
            .run();
        assert_eq!((k.key, k.mods), (Some(TKey::Char(base)), Mods::ALT), "{t}");
    }
    // Option-as-Meta does not touch other platforms' Alt.
    let k = Ev::new(linux(), ch("b"))
        .reported(Mods::ALT)
        .text("b")
        .phys(KeyCode::KeyB)
        .run();
    assert_eq!(k.mods, Mods::ALT);
}

#[test]
fn mac_ctrl_option_selectors_are_chords_and_never_type_to_the_pty() {
    for option_as_meta in [false, true] {
        for (selector, physical, mode) in [
            ('n', KeyCode::KeyN, InputMode::Normal),
            ('v', KeyCode::KeyV, InputMode::VimNormal),
            ('e', KeyCode::KeyE, InputMode::Emacs),
        ] {
            for dead_key_report in [false, true] {
                // macOS winit may synthesize printable text for the chord or
                // report a dead logical key with no text. The physical key
                // identifies the selector in both cases.
                let logical = if dead_key_report {
                    Key::Dead(Some('´'))
                } else {
                    ch(&selector.to_string())
                };
                let mut event = Ev::new(mac(option_as_meta), logical)
                    .held(&[CtrlKey, LeftAlt])
                    .reported(Mods::CTRL | Mods::ALT)
                    .phys(physical);
                if !dead_key_report {
                    event = event.text(match selector {
                        'n' => "n",
                        'v' => "v",
                        'e' => "e",
                        _ => unreachable!(),
                    });
                }
                let input = event.run();
                assert_eq!(input.key, Some(TKey::Char(selector)));
                assert_eq!(input.mods, Mods::CTRL | Mods::ALT);
                assert_eq!(
                    input.text, None,
                    "selector {selector}, option_as_meta={option_as_meta}, dead_key_report={dead_key_report}"
                );

                let mut app = App::new(Theme::default(), true);
                app.update(UiEvent::Resized {
                    width: 1280,
                    height: 800,
                });
                app.update(UiEvent::CellSize { w: 8.0, h: 17.0 });
                app.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
                app.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
                app.update(UiEvent::Action(UiAction::NewSession));
                assert!(app.focused().is_some_and(|pane| pane.interactive));
                if selector == 'n' {
                    app.update(UiEvent::Action(UiAction::SetInputMode(
                        InputMode::VimNormal,
                    )));
                }

                let effects = app.update(UiEvent::Key(input));
                assert_eq!(
                    app.input_mode(),
                    mode,
                    "selector {selector}, option_as_meta={option_as_meta}, dead_key_report={dead_key_report}"
                );
                assert!(
                    effects
                        .iter()
                        .all(|effect| !matches!(effect, Effect::Net(NetCmd::Input { .. }))),
                    "selector {selector}, dead_key_report={dead_key_report} sent bytes to the PTY: {effects:?}"
                );
            }
        }

        // Without Control, Option keeps the layout text even when the physical
        // key is one of the selector letters, and (as for every other Option
        // press, see `mac_option_preserves_layout_text_while_exposing_the_meta_chord`)
        // exposes the base key with Alt: it is never the Ctrl+Option selector.
        if !option_as_meta {
            for (glyph, physical, base) in [
                ("ø", KeyCode::KeyN, 'n'),
                ("√", KeyCode::KeyV, 'v'),
                ("´", KeyCode::KeyE, 'e'),
            ] {
                let input = Ev::new(mac(false), ch(glyph))
                    .held(&[LeftAlt])
                    .reported(Mods::ALT)
                    .text(glyph)
                    .phys(physical)
                    .run();
                assert_eq!(input.key, Some(TKey::Char(base)), "{glyph}");
                assert_eq!(input.mods, Mods::ALT, "{glyph}");
                assert_eq!(input.text.as_deref(), Some(glyph), "{glyph}");
            }
        }

        // Right Option used as a real AltGr layer remains text, even for a
        // physical selector key and even when Ctrl+Alt flags are present.
        let altgr = Ev::new(mac(option_as_meta), ch("√"))
            .held(&[CtrlKey, AltGr])
            .reported(Mods::CTRL | Mods::ALT)
            .text("√")
            .phys(KeyCode::KeyV)
            .run();
        assert_eq!(altgr, text('√'));
    }
}

#[test]
fn mac_option_navigation_and_cmd_chords_are_chords_either_way() {
    for opt in [false, true] {
        let k = Ev::new(mac(opt), Key::Named(NamedKey::ArrowLeft))
            .reported(Mods::ALT)
            .run();
        assert_eq!(
            (k.key, k.mods),
            (Some(TKey::Left), Mods::ALT),
            "option_as_meta={opt}"
        );
        // Cmd+Option+p: Cmd wins, no text layer.
        let k = Ev::new(mac(opt), ch("π"))
            .held(&[SuperKey, LeftAlt])
            .reported(Mods::SUPER | Mods::ALT)
            .text("π")
            .phys(KeyCode::KeyP)
            .run();
        assert_eq!(k.mods, Mods::SUPER | Mods::ALT, "option_as_meta={opt}");
    }
}

// ---- Ctrl uses the key, not the glyph -----------------------------------------

#[test]
fn ctrl_chords_on_a_cyrillic_layout_use_the_physical_key() {
    let k = Ev::new(linux(), ch("с"))
        .reported(Mods::CTRL)
        .text("\u{3}")
        .phys(KeyCode::KeyC)
        .run();
    assert_eq!((k.key, k.mods), (Some(TKey::Char('c')), Mods::CTRL));
    // An ASCII layout is untouched even when the physical key differs (German Ctrl+Z).
    let k = Ev::new(linux(), ch("z"))
        .reported(Mods::CTRL)
        .text("\u{1a}")
        .phys(KeyCode::KeyY)
        .run();
    assert_eq!(k.key, Some(TKey::Char('z')));
}

// ---- dead keys, compose, shift -------------------------------------------------

#[test]
fn dead_keys_type_nothing_and_the_composed_character_is_text() {
    let k = Ev::new(linux(), Key::Dead(Some('´'))).run();
    assert_eq!((k.key, k.text), (None, None));
    // The next key: é.
    assert_eq!(
        Ev::new(linux(), ch("é"))
            .text("é")
            .phys(KeyCode::KeyE)
            .run(),
        text('é')
    );
    // A compose sequence may produce several characters: text only, no key.
    let k = Ev::new(linux(), ch("ij")).text("ij").run();
    assert_eq!(
        (k.key, k.text.as_deref(), k.mods),
        (None, Some("ij"), Mods::NONE)
    );
}

#[test]
fn shift_is_a_modifier_and_the_glyph_is_already_shifted() {
    let k = Ev::new(linux(), ch("P"))
        .reported(Mods::SHIFT)
        .text("P")
        .run();
    assert_eq!((k.key, k.mods), (Some(TKey::Char('P')), Mods::SHIFT));
    let k = Ev::new(linux(), Key::Named(NamedKey::Tab))
        .reported(Mods::SHIFT)
        .run();
    assert_eq!((k.key, k.mods), (Some(TKey::Tab), Mods::SHIFT));
}

// ---- the keypad ----------------------------------------------------------------

#[test]
fn numlock_on_the_keypad_types_digits_and_operators() {
    for (c, want) in [
        ("0", KeypadKey::Digit(0)),
        ("5", KeypadKey::Digit(5)),
        ("9", KeypadKey::Digit(9)),
        (".", KeypadKey::Decimal),
        (",", KeypadKey::Decimal),
        ("+", KeypadKey::Add),
        ("-", KeypadKey::Subtract),
        ("*", KeypadKey::Multiply),
        ("/", KeypadKey::Divide),
        ("=", KeypadKey::Equals),
    ] {
        assert_eq!(
            translate(&ch(c), KeyLocation::Numpad),
            Some(TKey::Keypad(want)),
            "{c}"
        );
        // The same character on the main block is an ordinary key.
        assert_eq!(
            translate(&ch(c), KeyLocation::Standard),
            Some(TKey::Char(c.chars().next().unwrap()))
        );
    }
    assert_eq!(
        translate(&Key::Named(NamedKey::Enter), KeyLocation::Numpad),
        Some(TKey::Keypad(KeypadKey::Enter))
    );
    assert_eq!(
        translate(&Key::Named(NamedKey::Enter), KeyLocation::Standard),
        Some(TKey::Enter)
    );
}

#[test]
fn numlock_off_the_keypad_navigates() {
    for (n, want) in [
        (NamedKey::Home, TKey::Home),
        (NamedKey::End, TKey::End),
        (NamedKey::ArrowLeft, TKey::Left),
        (NamedKey::ArrowUp, TKey::Up),
        (NamedKey::PageDown, TKey::PageDown),
        (NamedKey::Insert, TKey::Insert),
        (NamedKey::Delete, TKey::Delete),
    ] {
        assert_eq!(
            translate(&Key::Named(n), KeyLocation::Numpad),
            Some(want),
            "{n:?}"
        );
    }
}

#[test]
fn modifier_keys_and_unknown_keys_have_no_neutral_key() {
    assert_eq!(
        translate(&Key::Named(NamedKey::Shift), KeyLocation::Left),
        None
    );
    assert_eq!(
        translate(&Key::Named(NamedKey::CapsLock), KeyLocation::Standard),
        None
    );
    assert_eq!(
        modifier_key(&Key::Named(NamedKey::Alt), KeyLocation::Right),
        Some(ModKey::RightAlt)
    );
    assert_eq!(
        modifier_key(&Key::Named(NamedKey::Alt), KeyLocation::Left),
        Some(ModKey::LeftAlt)
    );
    assert_eq!(
        modifier_key(&Key::Named(NamedKey::AltGraph), KeyLocation::Standard),
        Some(ModKey::AltGr)
    );
    assert_eq!(
        modifier_key(&Key::Named(NamedKey::Meta), KeyLocation::Left),
        Some(ModKey::Super)
    );
    assert_eq!(modifier_key(&ch("a"), KeyLocation::Standard), None);
}

// ---- the web ordering gate (kept from the original) ------------------------------

fn palette_feed(k: &KeyInput) -> Feed {
    Keymap::new().feed(
        &mut SeqState::default(),
        k.key.unwrap(),
        k.mods,
        Query {
            ctx: Ctx::PaneObserver,
            locked: false,
        },
        Instant::now(),
    )
}

fn fact(c: char) -> KeyFact {
    KeyFact {
        key: Some(TKey::Char(c)),
        text: Some(c.to_string()),
        physical: None,
    }
}

fn cs() -> Mods {
    Mods::CTRL | Mods::SHIFT
}

#[test]
fn native_order_modifiers_first() {
    let mut g = ChordGate::default();
    assert!(g.on_modifiers(cs()).is_none());
    assert!(g.on_key(fact('P'), None, true).is_none());
    let k = g.flush().unwrap();
    assert_eq!(palette_feed(&k), Feed::Action(UiAction::OpenPalette));
}

#[test]
fn web_order_key_before_modifiers_changed() {
    // Automation-style: no Control/Shift keydowns, flags only, and the flags
    // arrive after the key.
    let mut g = ChordGate::default();
    assert!(g.on_key(fact('P'), None, true).is_none());
    let k = g.on_modifiers(cs()).unwrap();
    assert_eq!(palette_feed(&k), Feed::Action(UiAction::OpenPalette));
}

#[test]
fn held_modifier_keys_count_without_modifiers_changed() {
    let mut g = ChordGate::default();
    let none = KeyFact {
        key: None,
        text: None,
        physical: None,
    };
    g.on_key(none.clone(), Some(CtrlKey), true);
    g.on_key(none.clone(), Some(ModKey::Shift), true);
    g.on_key(fact('G'), None, true);
    let k = g.flush().unwrap();
    assert_eq!(palette_feed(&k), Feed::Action(UiAction::TogglePanel));
    // Releases clear them; a plain key is plain again.
    g.on_key(none.clone(), Some(CtrlKey), false);
    g.on_key(none, Some(ModKey::Shift), false);
    g.on_key(fact('g'), None, true);
    let k = g.flush().unwrap();
    assert_eq!((k.mods, palette_feed(&k)), (Mods::NONE, Feed::Pass));
}

#[test]
fn a_reported_release_clears_a_stuck_held_modifier() {
    let mut g = ChordGate::default();
    g.on_key(
        KeyFact {
            key: None,
            text: None,
            physical: None,
        },
        Some(CtrlKey),
        true,
    );
    g.on_modifiers(Mods::NONE);
    assert_eq!(g.mods(), Mods::NONE);
}

#[test]
fn a_second_key_releases_the_first_with_its_own_modifiers() {
    let mut g = ChordGate::default();
    g.on_modifiers(Mods::ALT);
    g.on_key(fact('1'), None, true);
    let first = g.on_key(fact('x'), None, true).unwrap();
    assert_eq!(
        palette_feed(&first),
        Feed::Action(UiAction::SummonWorktree(1))
    );
    assert!(g.flush().is_some());
}

#[test]
fn a_held_key_repeats_through_the_gate() {
    let mut g = ChordGate::default();
    assert!(g.on_key_event(fact('j'), None, true, false).is_none());
    // Each event releases the one before it, so the mark lags with the key.
    let first = g.on_key_event(fact('j'), None, true, true).unwrap();
    assert_eq!(first.text.as_deref(), Some("j"));
    assert!(!g.released_repeat(), "the original press");
    let second = g.on_key_event(fact('j'), None, true, true).unwrap();
    assert_eq!(second.text.as_deref(), Some("j"));
    assert!(g.released_repeat(), "the first autorepeat");
    assert!(g.flush().is_some());
    assert!(g.released_repeat());
}

#[test]
fn a_fresh_press_clears_the_repeat_mark() {
    let mut g = ChordGate::default();
    g.on_key_event(fact('j'), None, true, true);
    assert!(g.on_key_event(fact('k'), None, true, false).is_some());
    assert!(g.released_repeat());
    assert!(g.flush().is_some());
    assert!(!g.released_repeat());
}

#[test]
fn reset_forgets_a_pending_repeat() {
    let mut g = ChordGate::default();
    g.on_key_event(fact('j'), None, true, true);
    g.reset();
    assert!(g.on_key(fact('k'), None, true).is_none());
    assert!(g.flush().is_some());
    assert!(!g.released_repeat());
}

#[test]
fn reset_forgets_held_keys_but_keeps_the_policy() {
    let mut g = ChordGate::with_policy(mac(true));
    g.on_key(
        KeyFact {
            key: None,
            text: None,
            physical: None,
        },
        Some(AltGr),
        true,
    );
    g.reset();
    assert_eq!(g.mod_state(), ModState::default());
    g.on_modifiers(Mods::ALT);
    g.on_key(
        KeyFact {
            key: Some(TKey::Char('∫')),
            text: Some("∫".into()),
            physical: Some('b'),
        },
        None,
        true,
    );
    let k = g.flush().unwrap();
    assert_eq!(
        (k.key, k.mods),
        (Some(TKey::Char('b')), Mods::ALT),
        "option_as_meta survived the reset"
    );
}

// ---- IME -------------------------------------------------------------------------

#[test]
fn ime_events_map_to_app_events() {
    assert!(
        matches!(ime(&Ime::Preedit("にほ".into(), Some((0, 3)))), Some(UiEvent::ImePreedit { text, cursor: Some((0, 3)) }) if text == "にほ")
    );
    assert!(matches!(ime(&Ime::Commit("日本".into())), Some(UiEvent::Ime(t)) if t == "日本"));
    assert!(
        matches!(ime(&Ime::Disabled), Some(UiEvent::ImePreedit { text, cursor: None }) if text.is_empty())
    );
    assert!(ime(&Ime::Enabled).is_none());
}

// ---- Space in every shape a browser delivers it --------------------------------

/// What winit's web backend reports for the Space bar: a named key or a
/// one-character key, with or without text attached.
fn web_space_shapes() -> Vec<(&'static str, Ev)> {
    vec![
        (
            "named, text",
            Ev::new(linux(), Key::Named(NamedKey::Space)).text(" "),
        ),
        (
            "named, no text",
            Ev::new(linux(), Key::Named(NamedKey::Space)),
        ),
        ("character, text", Ev::new(linux(), ch(" ")).text(" ")),
        ("character, no text", Ev::new(linux(), ch(" "))),
    ]
}

#[test]
fn an_unmodified_space_always_carries_its_text_whatever_shape_the_browser_used() {
    for (shape, ev) in web_space_shapes() {
        assert_eq!(
            ev.run(),
            text(' '),
            "Space, {shape}: every text field types from `text`"
        );
    }
}

#[test]
fn a_shifted_space_types_but_a_chord_with_space_stays_a_chord() {
    let shifted = Ev::new(linux(), Key::Named(NamedKey::Space))
        .reported(Mods::SHIFT)
        .run();
    assert_eq!(shifted.key, Some(TKey::Char(' ')));
    assert_eq!(
        shifted.text.as_deref(),
        Some(" "),
        "Shift+Space types a space"
    );
    for held in [Mods::CTRL, Mods::ALT, Mods::SUPER, Mods::CTRL | Mods::SHIFT] {
        let chord = Ev::new(linux(), Key::Named(NamedKey::Space))
            .reported(held)
            .run();
        assert_eq!(chord.text, None, "{held:?}+Space is a chord, not text");
        assert_eq!(chord.key, Some(TKey::Char(' ')));
    }
}
