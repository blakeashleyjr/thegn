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
        let (mut app, _term) = app_in_mode(mode);
        let got = if let Some(p) = key.strip_prefix("paste:") {
            match unescape(p) {
                Ok(t) => sent(&mut app, UiEvent::Paste(t)),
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
