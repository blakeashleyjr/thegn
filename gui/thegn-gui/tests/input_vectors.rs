//! Table-driven input vectors, from data files.
//!
//! `tests/vectors/input_modes.tsv`: a key press or paste delivered to an
//! interactive pane that has switched on a terminal mode (application cursor
//! and keypad, bracketed paste, kitty keyboard flags) -> the exact bytes the
//! app sends to the PTY. `tests/vectors/layout.tsv`: what the platform
//! reported (AltGr, Windows' Ctrl+Alt, macOS Option, a Cyrillic layout, dead
//! keys) -> the bytes the program gets, through `keys::resolve` and then the
//! app. Both are exercised through the public `App::update` surface, so a
//! regression in the translation layer (a reserved chord swallowed, a layout
//! layer sent as an Alt chord, a mode ignored) fails here.
//!
//! The expectations are derived from the xterm control-sequence spec, the
//! kitty keyboard protocol spec and `thegn-term`'s own vectors
//! (`crates/thegn-term/src/input/tests.rs`), so the GUI cannot drift from the
//! TUI. Every row that disagrees is reported with its file line; the format is
//! documented at the top of each file. Add a row, not a test.

use std::path::PathBuf;
use std::sync::Arc;

use thegn_gui::actions::UiAction;
use thegn_gui::app::{App, Effect, KeyInput, UiEvent};
use thegn_gui::demo;
use thegn_gui::keys::{Host, KeyFact, KeyPolicy, ModState, resolve};
use thegn_gui::net::{NetCmd, NetEvent, PaneTerm};
use thegn_gui::theme::Theme;
use thegn_term::input::{Key, KeypadKey, Mods};

fn vector_path(name: &str) -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR")
            .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string()),
    )
    .join("tests/vectors")
    .join(name)
}

/// `(line number, columns)` of every data row.
fn rows(name: &str, columns: usize) -> Vec<(usize, Vec<String>)> {
    let text = std::fs::read_to_string(vector_path(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<String> = line.split('\t').map(str::to_string).collect();
        assert!(
            cols.len() == columns,
            "{name}:{}: expected {columns} tab-separated columns, found {}: {line:?}",
            i + 1,
            cols.len()
        );
        out.push((i + 1, cols));
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        "-".into()
    } else {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn parse_key(s: &str) -> Result<Option<Key>, String> {
    let named = |k| Ok(Some(k));
    match s {
        "-" => Ok(None),
        "Enter" => named(Key::Enter),
        "Tab" => named(Key::Tab),
        "Backspace" => named(Key::Backspace),
        "Escape" => named(Key::Escape),
        "Left" => named(Key::Left),
        "Right" => named(Key::Right),
        "Up" => named(Key::Up),
        "Down" => named(Key::Down),
        "Home" => named(Key::Home),
        "End" => named(Key::End),
        "Insert" => named(Key::Insert),
        "Delete" => named(Key::Delete),
        "PageUp" => named(Key::PageUp),
        "PageDown" => named(Key::PageDown),
        "char:space" => named(Key::Char(' ')),
        _ if s.starts_with("char:") => {
            let mut cs = s[5..].chars();
            match (cs.next(), cs.next()) {
                (Some(c), None) => named(Key::Char(c)),
                _ => Err(format!("bad char key {s:?}")),
            }
        }
        _ if s.starts_with("kp:") => {
            let k = match &s[3..] {
                d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
                    KeypadKey::Digit(d.as_bytes()[0] - b'0')
                }
                "decimal" => KeypadKey::Decimal,
                "add" => KeypadKey::Add,
                "subtract" => KeypadKey::Subtract,
                "multiply" => KeypadKey::Multiply,
                "divide" => KeypadKey::Divide,
                "equals" => KeypadKey::Equals,
                "enter" => KeypadKey::Enter,
                other => return Err(format!("bad keypad key {other:?}")),
            };
            named(Key::Keypad(k))
        }
        _ if s.starts_with('F') && s[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) => {
            named(Key::F(s[1..].parse().map_err(|_| "bad F key")?))
        }
        other => Err(format!("unknown key {other:?}")),
    }
}

fn parse_mods(s: &str) -> Result<Mods, String> {
    let mut m = Mods::NONE;
    if s == "-" {
        return Ok(m);
    }
    for p in s.split('+') {
        m |= match p {
            "shift" => Mods::SHIFT,
            "ctrl" => Mods::CTRL,
            "alt" => Mods::ALT,
            "super" => Mods::SUPER,
            other => return Err(format!("unknown modifier {other:?}")),
        };
    }
    Ok(m)
}

fn parse_text(s: &str) -> Option<String> {
    match s {
        "-" => None,
        "space" => Some(" ".into()),
        t => Some(t.into()),
    }
}

/// `(expected bytes, known to fail)` from an `expect` column.
fn parse_expect(s: &str) -> Result<(Vec<u8>, bool), String> {
    match s.strip_prefix("xfail:") {
        Some(rest) => Ok((parse_hex(rest)?, true)),
        None => Ok((parse_hex(s)?, false)),
    }
}

fn parse_hex(s: &str) -> Result<Vec<u8>, String> {
    if s == "-" {
        return Ok(Vec::new());
    }
    if !s.len().is_multiple_of(2) {
        return Err(format!("odd-length hex {s:?}"));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| format!("bad hex {s:?}: {e}")))
        .collect()
}

/// `\n`, `\r`, `\t`, `\\` and `\xNN` in a paste payload.
fn unescape(s: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('x') => {
                let h: String = it.by_ref().take(2).collect();
                out.push(
                    u8::from_str_radix(&h, 16).map_err(|e| format!("bad \\x escape {h:?}: {e}"))?
                        as char,
                );
            }
            other => return Err(format!("bad escape \\{other:?}")),
        }
    }
    Ok(out)
}

/// A demo app whose focused pane is a fresh interactive shell that has
/// switched on `mode`.
fn app_in_mode(mode: &str) -> (App, Arc<PaneTerm>) {
    let mut app = App::new(Theme::default(), true);
    app.update(UiEvent::Resized {
        width: 1280,
        height: 800,
    });
    app.update(UiEvent::CellSize { w: 8.0, h: 17.0 });
    app.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
    app.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
    let fx = app.update(UiEvent::Action(UiAction::NewSession));
    let term = fx
        .iter()
        .find_map(|e| match e {
            Effect::Net(NetCmd::Open { term, .. }) => Some(term.clone()),
            _ => None,
        })
        .expect("NewSession opens a shell");
    let setup: &[u8] = match mode {
        "normal" => b"",
        "app-cursor" => b"\x1b[?1h",
        "app-keypad" => b"\x1b=",
        "bracketed-paste" => b"\x1b[?2004h",
        "kitty-1" => b"\x1b[>1u",
        "kitty-9" => b"\x1b[>9u",
        other => panic!("unknown mode {other:?}"),
    };
    term.feed(setup);
    assert!(
        app.focused().is_some_and(|p| p.interactive),
        "the shell is not the focused interactive pane"
    );
    (app, term)
}

/// The bytes the app sent to the PTY for `ev`; empty when it sent none.
fn sent(app: &mut App, ev: UiEvent) -> Vec<u8> {
    app.update(ev)
        .into_iter()
        .filter_map(|e| match e {
            Effect::Net(NetCmd::Input { bytes, .. }) => Some(bytes),
            _ => None,
        })
        .flatten()
        .collect()
}

/// The bytes the PTY receives for a paste: the app sends the text and the
/// daemon brackets it with the pane's current modes (THE-2501), the same
/// `encode_paste` either way.
fn pasted(app: &mut App, term: &PaneTerm, text: String) -> Vec<u8> {
    let modes = term.modes();
    app.update(UiEvent::Paste(text))
        .into_iter()
        .filter_map(|e| match e {
            Effect::Net(NetCmd::Paste { text, .. }) => {
                Some(thegn_term::input::encode_paste(&text, &modes))
            }
            Effect::Net(NetCmd::Input { bytes, .. }) => Some(bytes),
            _ => None,
        })
        .flatten()
        .collect()
}

#[test]
fn input_modes_table() {
    let rows = rows("input_modes.tsv", 6);
    assert!(
        rows.len() > 200,
        "the vector file shrank to {} rows",
        rows.len()
    );
    let mut bad = Vec::new();
    for (line, c) in &rows {
        let (mode, key, mods, text, expect) = (
            c[0].as_str(),
            c[1].as_str(),
            c[2].as_str(),
            c[3].as_str(),
            c[4].as_str(),
        );
        let (mut app, term) = app_in_mode(mode);
        let got = if let Some(p) = key.strip_prefix("paste:") {
            match unescape(p) {
                Ok(t) => pasted(&mut app, &term, t),
                Err(e) => {
                    bad.push(format!("input_modes.tsv:{line}: {e}"));
                    continue;
                }
            }
        } else {
            let parsed = (|| Ok::<_, String>((parse_key(key)?, parse_mods(mods)?)))();
            let (key, mods) = match parsed {
                Ok(v) => v,
                Err(e) => {
                    bad.push(format!("input_modes.tsv:{line}: {e}"));
                    continue;
                }
            };
            sent(
                &mut app,
                UiEvent::Key(KeyInput {
                    key,
                    text: parse_text(text),
                    mods,
                }),
            )
        };
        let (want, xfail) = match parse_expect(expect) {
            Ok(w) => w,
            Err(e) => {
                bad.push(format!("input_modes.tsv:{line}: {e}"));
                continue;
            }
        };
        if xfail {
            if got == want {
                bad.push(format!("input_modes.tsv:{line}: a known-bug vector now passes: remove its xfail marker ({})", c[5]));
            }
        } else if got != want {
            bad.push(format!("input_modes.tsv:{line}: [{mode}] {key} mods={mods} text={text}: expected {}, the app sent {}   ({})", hex(&want), hex(&got), c[5]));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {} vectors fail:\n  {}",
        bad.len(),
        rows.len(),
        bad.join("\n  ")
    );
}

#[test]
fn editor_modes_use_the_desktop_key_path_and_keep_ime_text() {
    let (mut app, _term) = app_in_mode("normal");
    let key = |key, text, mods| {
        UiEvent::Key(KeyInput {
            key: Some(key),
            text,
            mods,
        })
    };

    assert_eq!(app.input_mode(), thegn_gui::actions::InputMode::Normal);
    // M-x belongs to Emacs mode; Alt+x remains terminal input in Normal.
    assert_eq!(
        sent(&mut app, key(Key::Char('x'), None, Mods::ALT)),
        b"\x1bx".to_vec()
    );
    let browser_v = resolve(
        &KeyFact {
            key: Some(Key::Char('v')),
            // This is the shape winit's web backend produces from DOM
            // KeyboardEvent.key for a printable Ctrl+Alt keydown.
            text: Some("v".into()),
            physical: Some('v'),
        },
        ModState {
            ctrl: true,
            alt: true,
            ..ModState::default()
        },
        KeyPolicy {
            host: Host::Other,
            option_as_meta: false,
        },
    );
    #[cfg(target_arch = "wasm32")]
    assert_eq!(browser_v.mods, Mods::CTRL | Mods::ALT);
    #[cfg(not(target_arch = "wasm32"))]
    assert_eq!(browser_v.mods, Mods::NONE);
    #[cfg(not(target_arch = "wasm32"))]
    assert_eq!(browser_v.text.as_deref(), Some("v"));
    #[cfg(target_arch = "wasm32")]
    assert_eq!(sent(&mut app, UiEvent::Key(browser_v)), Vec::<u8>::new());
    #[cfg(not(target_arch = "wasm32"))]
    assert_eq!(sent(&mut app, UiEvent::Key(browser_v)), b"v".to_vec());
    #[cfg(not(target_arch = "wasm32"))]
    assert_eq!(
        sent(&mut app, key(Key::Char('v'), None, Mods::CTRL | Mods::ALT)),
        Vec::<u8>::new()
    );
    assert_eq!(app.input_mode(), thegn_gui::actions::InputMode::VimNormal);
    assert_eq!(
        sent(&mut app, key(Key::Char('h'), Some("h".into()), Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut app, key(Key::Char('i'), None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(app.input_mode(), thegn_gui::actions::InputMode::VimInsert);
    assert_eq!(
        sent(&mut app, key(Key::Char('x'), Some("x".into()), Mods::NONE)),
        b"x".to_vec()
    );
    assert_eq!(
        sent(&mut app, key(Key::Escape, None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(app.input_mode(), thegn_gui::actions::InputMode::VimNormal);

    // IME commits are text input, even while the physical-key layer is Vim normal.
    app.update(UiEvent::ImePreedit {
        text: "漢".into(),
        cursor: None,
    });
    assert_eq!(sent(&mut app, UiEvent::Ime("漢".into())), "漢".as_bytes());
    assert_eq!(
        sent(&mut app, key(Key::Escape, None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(app.input_mode(), thegn_gui::actions::InputMode::Normal);

    assert_eq!(
        sent(&mut app, key(Key::Char('e'), None, Mods::CTRL | Mods::ALT)),
        Vec::<u8>::new()
    );
    assert_eq!(app.input_mode(), thegn_gui::actions::InputMode::Emacs);
    assert_eq!(
        sent(&mut app, key(Key::Char('x'), None, Mods::ALT)),
        Vec::<u8>::new()
    );
    assert!(app.palette.is_some(), "M-x opens the GUI command palette");
    app.update(UiEvent::Action(UiAction::ClosePalette));
    assert_eq!(
        sent(&mut app, key(Key::Char('x'), None, Mods::CTRL)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut app, key(Key::Char('b'), None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut app, key(Key::Char('n'), None, Mods::CTRL | Mods::ALT)),
        Vec::<u8>::new()
    );
    assert_eq!(app.input_mode(), thegn_gui::actions::InputMode::Normal);
    assert_eq!(
        sent(&mut app, key(Key::Char('z'), Some("z".into()), Mods::NONE)),
        b"z".to_vec()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn mac_option_text_dead_composition_emacs_and_selectors_use_the_app_key_path() {
    use thegn_gui::actions::InputMode;

    let adapt = |key, text: Option<&str>, physical, mods: Mods| {
        resolve(
            &KeyFact {
                key,
                text: text.map(str::to_string),
                physical,
            },
            ModState {
                shift: mods.contains(Mods::SHIFT),
                ctrl: mods.contains(Mods::CTRL),
                alt: mods.contains(Mods::ALT),
                sup: mods.contains(Mods::SUPER),
                ..ModState::default()
            },
            KeyPolicy {
                host: Host::Mac,
                option_as_meta: false,
            },
        )
    };

    let (mut app, _) = app_in_mode("normal");
    let literal = adapt(Some(Key::Char('e')), Some("é"), Some('e'), Mods::ALT);
    assert_eq!(sent(&mut app, UiEvent::Key(literal)), "é".as_bytes());

    // Cmd+Option remains a chord and its layout glyph is never inserted.
    let (mut cmd_option, _) = app_in_mode("normal");
    let chord = adapt(
        Some(Key::Char('p')),
        Some("π"),
        Some('p'),
        Mods::SUPER | Mods::ALT,
    );
    assert_eq!(chord.mods, Mods::SUPER | Mods::ALT);
    assert_ne!(
        sent(&mut cmd_option, UiEvent::Key(chord)),
        "π".as_bytes(),
        "Cmd+Option must not turn its layout glyph into inserted text"
    );

    let (mut tui, _) = app_in_mode("normal");
    tui.update(UiEvent::Action(UiAction::EnterTuiMode));
    let literal = adapt(Some(Key::Char('e')), Some("é"), Some('e'), Mods::ALT);
    assert_eq!(sent(&mut tui, UiEvent::Key(literal)), "é".as_bytes());

    // The Option dead-key down event is consumed by the system compose state;
    // only the later commit is sent to the PTY, exactly once.
    let dead = adapt(None, None, Some('e'), Mods::ALT);
    assert_eq!(sent(&mut app, UiEvent::Key(dead)), Vec::<u8>::new());
    assert_eq!(sent(&mut app, UiEvent::Ime("é".into())), "é".as_bytes());

    // The default Ctrl+Option selector still works when the layout reports a
    // dead logical key and no committed text.
    let selector = adapt(None, None, Some('v'), Mods::CTRL | Mods::ALT);
    assert_eq!(sent(&mut app, UiEvent::Key(selector)), Vec::<u8>::new());
    assert_eq!(app.input_mode(), InputMode::VimNormal);

    // A rebound physical selector follows the same adapter and App path.
    let (mut rebound, _) = app_in_mode("normal");
    let report = rebound.apply_keybinds(&[("mode-vim-normal", "Ctrl Alt j")]);
    assert!(report.errors.is_empty(), "{report:?}");
    let selector = adapt(None, None, Some('j'), Mods::CTRL | Mods::ALT);
    assert_eq!(sent(&mut rebound, UiEvent::Key(selector)), Vec::<u8>::new());
    assert_eq!(rebound.input_mode(), InputMode::VimNormal);

    // Emacs M-x remains a Meta binding while unclaimed Option text stays text.
    let (mut emacs, _) = app_in_mode("normal");
    emacs.update(UiEvent::Action(UiAction::SetInputMode(InputMode::Emacs)));
    let meta_x = adapt(Some(Key::Char('≈')), Some("≈"), Some('x'), Mods::ALT);
    assert_eq!(sent(&mut emacs, UiEvent::Key(meta_x)), Vec::<u8>::new());
    assert!(emacs.palette.is_some());
}

#[test]
fn editor_mode_prefixes_preserve_unmatched_input_and_allow_global_selectors() {
    let (mut emacs, _) = app_in_mode("normal");
    emacs.update(UiEvent::Action(UiAction::SetInputMode(
        thegn_gui::actions::InputMode::Emacs,
    )));
    let key = |key, mods| {
        UiEvent::Key(KeyInput {
            key: Some(key),
            text: None,
            mods,
        })
    };
    assert_eq!(
        sent(&mut emacs, key(Key::Char('x'), Mods::CTRL)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut emacs, key(Key::Char('a'), Mods::CTRL)),
        vec![0x01]
    );
    assert_eq!(
        sent(&mut emacs, key(Key::Char('x'), Mods::CTRL)),
        Vec::<u8>::new()
    );
    // A GUI leader chord may start while a mode prefix is armed. Escape must
    // cancel both owners so the next Ctrl+C reaches the PTY as an interrupt.
    assert_eq!(
        sent(&mut emacs, key(Key::Char(' '), Mods::CTRL | Mods::SHIFT)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut emacs, key(Key::Escape, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(emacs.input_mode(), thegn_gui::actions::InputMode::Emacs);
    assert_eq!(
        sent(&mut emacs, key(Key::Char('c'), Mods::CTRL)),
        vec![0x03]
    );

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        thegn_gui::actions::InputMode::VimNormal,
    )));
    assert_eq!(
        sent(&mut vim, key(Key::Char('g'), Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut vim, key(Key::Char('n'), Mods::CTRL | Mods::ALT)),
        Vec::<u8>::new()
    );
    assert_eq!(vim.input_mode(), thegn_gui::actions::InputMode::Normal);

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        thegn_gui::actions::InputMode::VimNormal,
    )));
    assert_eq!(
        sent(&mut vim, key(Key::Char('g'), Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut vim, key(Key::Escape, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(vim.input_mode(), thegn_gui::actions::InputMode::VimNormal);
    assert_eq!(vim.pending_keys(), None, "Escape clears the Vim prefix");

    // An unmatched global selector aborts a pending keymap sequence and is
    // retried as a fresh key rather than disappearing as its suffix.
    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        thegn_gui::actions::InputMode::VimNormal,
    )));
    assert_eq!(
        sent(&mut vim, key(Key::Char(' '), Mods::CTRL | Mods::SHIFT)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut vim, key(Key::Char('e'), Mods::CTRL | Mods::ALT)),
        Vec::<u8>::new()
    );
    assert_eq!(vim.input_mode(), thegn_gui::actions::InputMode::Emacs);
}

#[test]
fn vim_space_file_and_tab_bindings_use_gui_actions_without_pty_input() {
    use thegn_gui::actions::InputMode;

    let key = |c| {
        UiEvent::Key(KeyInput {
            key: Some(Key::Char(c)),
            text: Some(c.to_string()),
            mods: Mods::NONE,
        })
    };

    let (mut files, _) = app_in_mode("normal");
    files.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimNormal,
    )));
    assert_eq!(sent(&mut files, key(' ')), Vec::<u8>::new());
    assert_eq!(sent(&mut files, key('f')), Vec::<u8>::new());
    assert!(files.drawer.focused, "Space f toggles the files drawer");

    let (mut tab, _) = app_in_mode("normal");
    tab.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimNormal,
    )));
    assert_eq!(sent(&mut tab, key(' ')), Vec::<u8>::new());
    let effects = tab.update(key('t'));
    let opened_session = effects.iter().any(|effect| {
        matches!(
            effect,
            Effect::Net(NetCmd::Open {
                worktree: Some(_),
                ..
            })
        )
    });
    assert!(
        opened_session,
        "Space t opens a new session in the worktree"
    );
    assert!(
        effects.iter().all(|effect| !matches!(
            effect,
            Effect::Net(NetCmd::Input { bytes, .. }) if !bytes.is_empty()
        )),
        "Space t must not send its keys to the PTY"
    );
}

#[test]
fn mode_bindings_rebind_unbind_and_share_sequence_and_pty_resolution() {
    use thegn_gui::actions::InputMode;
    let key = |key, text, mods| {
        UiEvent::Key(KeyInput {
            key: Some(key),
            text,
            mods,
        })
    };

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimNormal,
    )));
    let report = vim.apply_mode_keybinds(
        InputMode::VimNormal,
        &[
            ("mode-vim-insert", "none"),
            // A mode selector may itself be a sequence suffix.
            ("mode-emacs", "Ctrl Shift Space e"),
        ],
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        sent(&mut vim, key(Key::Char('i'), Some("i".into()), Mods::NONE)),
        b"i".to_vec()
    );
    assert_eq!(
        sent(
            &mut vim,
            key(Key::Char(' '), None, Mods::CTRL | Mods::SHIFT)
        ),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut vim, key(Key::Char('e'), None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(vim.input_mode(), InputMode::Emacs);

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimNormal,
    )));
    assert_eq!(
        sent(&mut vim, key(Key::Char(' '), None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert!(
        !vim.panel_visible,
        "Space p uses the Vim mode sequence table"
    );
    assert_eq!(
        sent(&mut vim, key(Key::Char('p'), Some("p".into()), Mods::NONE)),
        Vec::<u8>::new()
    );
    assert!(vim.panel_visible, "Space p toggles the panel");

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimNormal,
    )));
    let report = vim.apply_mode_keybinds(InputMode::VimNormal, &[("mode-emacs", "Space i")]);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        sent(&mut vim, key(Key::Char(' '), None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut vim, key(Key::Char('i'), Some("i".into()), Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(vim.input_mode(), InputMode::Emacs);

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimNormal,
    )));
    assert_eq!(
        sent(&mut vim, key(Key::Char(' '), None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(
        sent(&mut vim, key(Key::Char('z'), Some("z".into()), Mods::NONE)),
        b"z".to_vec()
    );

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimInsert,
    )));
    let report =
        vim.apply_mode_keybinds(InputMode::VimInsert, &[("mode-vim-normal", "Ctrl Alt v")]);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        sent(&mut vim, key(Key::Escape, None, Mods::NONE)),
        vec![0x1b]
    );
    assert_eq!(
        sent(&mut vim, key(Key::Char('v'), None, Mods::CTRL | Mods::ALT)),
        Vec::<u8>::new()
    );
    assert_eq!(vim.input_mode(), InputMode::VimNormal);

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimNormal,
    )));
    let report = vim.apply_mode_keybinds(InputMode::VimNormal, &[("mode-vim-insert", "x")]);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        sent(&mut vim, key(Key::Char('i'), Some("i".into()), Mods::NONE)),
        b"i".to_vec()
    );
    assert_eq!(
        sent(&mut vim, key(Key::Char('x'), None, Mods::NONE)),
        Vec::<u8>::new()
    );
    assert_eq!(vim.input_mode(), InputMode::VimInsert);

    let (mut vim, _) = app_in_mode("normal");
    let report = vim.apply_keybinds(&[("mode-vim-insert", "a")]);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        sent(&mut vim, key(Key::Char('a'), Some("a".into()), Mods::NONE)),
        Vec::<u8>::new(),
        "a flat bare mode selector applies in an interactive pane"
    );
    assert_eq!(vim.input_mode(), InputMode::VimInsert);

    let (mut vim, _) = app_in_mode("normal");
    vim.update(UiEvent::Action(UiAction::SetInputMode(
        InputMode::VimInsert,
    )));
    let report = vim.apply_mode_keybinds(InputMode::VimInsert, &[("mode-vim-normal", "none")]);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        sent(&mut vim, key(Key::Escape, None, Mods::NONE)),
        vec![0x1b]
    );
    assert_eq!(vim.input_mode(), InputMode::VimInsert);
}

fn parse_host(s: &str) -> Result<Host, String> {
    match s {
        "mac" => Ok(Host::Mac),
        "windows" => Ok(Host::Windows),
        "other" => Ok(Host::Other),
        o => Err(format!("unknown host {o:?}")),
    }
}

fn parse_mod_state(s: &str) -> Result<ModState, String> {
    let mut m = ModState::default();
    if s == "-" {
        return Ok(m);
    }
    for p in s.split('+') {
        match p {
            "shift" => m.shift = true,
            "ctrl" => m.ctrl = true,
            "alt" => m.alt = true,
            "altgr" => m.altgr = true,
            "super" => m.sup = true,
            o => return Err(format!("unknown modifier {o:?}")),
        }
    }
    Ok(m)
}

#[test]
fn keyboard_layout_table() {
    let rows = rows("layout.tsv", 8);
    assert!(
        rows.len() >= 20,
        "the layout vector file shrank to {} rows",
        rows.len()
    );
    let mut bad = Vec::new();
    for (line, c) in &rows {
        let parsed = (|| {
            let policy = KeyPolicy {
                host: parse_host(&c[0])?,
                option_as_meta: c[1] == "1",
            };
            let ms = parse_mod_state(&c[2])?;
            let fact = KeyFact {
                key: parse_key(&c[3])?,
                text: parse_text(&c[4]),
                physical: parse_text(&c[5]).and_then(|t| t.chars().next()),
            };
            Ok::<_, String>((resolve(&fact, ms, policy), parse_expect(&c[6])?))
        })();
        let (input, (want, xfail)) = match parsed {
            Ok(v) => v,
            Err(e) => {
                bad.push(format!("layout.tsv:{line}: {e}"));
                continue;
            }
        };
        let (mut app, _term) = app_in_mode("normal");
        let got = sent(&mut app, UiEvent::Key(input.clone()));
        if xfail {
            if got == want {
                bad.push(format!("layout.tsv:{line}: a known-bug vector now passes: remove its xfail marker ({})", c[7]));
            }
        } else if got != want {
            bad.push(format!(
                "layout.tsv:{line}: {} {} mods={} key={} text={}: expected {}, the program gets {} (resolved to {:?})   ({})",
                c[0],
                if c[1] == "1" { "option-as-meta" } else { "" },
                c[2],
                c[3],
                c[4],
                hex(&want),
                hex(&got),
                input,
                c[7]
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {} vectors fail:\n  {}",
        bad.len(),
        rows.len(),
        bad.join("\n  ")
    );
}

/// The vector files parse: a typo in a row is a test failure, never a silently
/// skipped row.
#[test]
fn vector_files_are_well_formed() {
    for (_, c) in rows("input_modes.tsv", 6) {
        if let Some(p) = c[1].strip_prefix("paste:") {
            unescape(p).expect("paste escape");
        } else {
            parse_key(&c[1]).expect("key");
            parse_mods(&c[2]).expect("mods");
        }
        parse_expect(&c[4]).expect("hex");
    }
    for (_, c) in rows("layout.tsv", 8) {
        parse_host(&c[0]).expect("host");
        parse_mod_state(&c[2]).expect("mods");
        parse_key(&c[3]).expect("key");
        parse_expect(&c[6]).expect("hex");
    }
}
