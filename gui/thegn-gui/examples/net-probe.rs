//! Drive the GUI's network layer against a real daemon with no window:
//! list, open a shell (interactive, owned), type into it, observe a listed
//! session, detach. Prints what the app would receive.
//!
//! `cargo run -p thegn-gui --example net-probe -- <control socket> [observe-session-id]`
//!
//! `net-probe <control socket> --tui` instead exercises TUI mode end to end
//! (`app::tui_mode`): opens thegn's own TUI through the daemon, waits for its
//! first paint, types the TUI's chords through the TUI key encoder, clicks
//! with SGR mouse reports, resizes, and kills the session, printing the modes
//! the program set and what its screen did after each step.

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::disallowed_macros)] // a probe: stdout is the report.
fn main() {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};
    use thegn_gui::net::{NetCmd, NetDriver, NetEvent, NetSink, PaneTerm, Topic, ViewBody};
    use thegn_gui::net_native::{NetKind, NetThread};
    use thegn_term::emulator::PaneEmulator;

    struct Wake(Mutex<u64>, Condvar);
    impl thegn_ui_core::Waker for Wake {
        fn wake(&self) {
            *self.0.lock().unwrap() += 1;
            self.1.notify_all();
        }
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(socket) = args.first() else {
        eprintln!("usage: net-probe <socket> [observe-session]");
        std::process::exit(2);
    };
    let wake = Arc::new(Wake(Mutex::new(0), Condvar::new()));
    let (sink, rx) = NetSink::new(wake.clone());
    let mut net = NetThread::spawn(
        NetKind::Live {
            socket: socket.into(),
            forwarded: false,
        },
        sink,
    )
    .expect("net thread");
    let d = net.driver();
    let start = Instant::now();
    let mut wakes_seen = 0u64;
    let mut pump = |until: Duration, mut stop: Box<dyn FnMut(&NetEvent) -> bool>| {
        let deadline = Instant::now() + until;
        loop {
            for ev in rx.try_iter() {
                println!("[{:>5}ms] {}", start.elapsed().as_millis(), summary(&ev));
                if stop(&ev) {
                    return true;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let g = wake.0.lock().unwrap();
            let (g, _) = wake.1.wait_timeout(g, deadline - now).unwrap();
            wakes_seen = *g;
        }
    };
    fn summary(ev: &NetEvent) -> String {
        match ev {
            NetEvent::View {
                topic,
                rev,
                body: ViewBody::Worktrees(w),
                ..
            } => format!("{topic} r{rev}: {} worktrees", w.len()),
            NetEvent::View {
                topic,
                rev,
                body: ViewBody::Sessions(s),
                ..
            } => format!(
                "{topic} r{rev}: {:?}",
                s.iter()
                    .map(|s| format!("{} {}x{} {}", s.id, s.cols, s.rows, s.program))
                    .collect::<Vec<_>>()
            ),
            other => format!("{other:?}"),
        }
    }
    pump(
        Duration::from_secs(5),
        Box::new(|ev| {
            matches!(
                ev,
                NetEvent::View {
                    topic: Topic::Sessions,
                    ..
                }
            )
        }),
    );

    if args.iter().any(|a| a == "--tui") {
        use thegn_gui::app::KeyInput;
        use thegn_gui::app::tui_mode::tui_key_bytes;
        use thegn_gui::net::OpenKind;
        use thegn_term::input::{Key, Mods, MouseButton, MouseEvent, MouseKind, encode_mouse};

        fn screen(term: &Arc<PaneTerm>) -> Vec<String> {
            let emu = term.lock();
            let (rows, cols) = emu.size();
            (0..rows)
                .map(|r| {
                    let line: String = (0..cols)
                        .filter_map(|c| emu.cell(r, c))
                        .map(|g| {
                            if g.text.is_empty() {
                                " ".into()
                            } else {
                                g.text
                            }
                        })
                        .collect();
                    line.trim_end().to_string()
                })
                .collect()
        }
        fn changed(a: &[String], b: &[String]) -> usize {
            a.iter().zip(b).filter(|(x, y)| x != y).count() + a.len().abs_diff(b.len())
        }

        let term = PaneTerm::new(40, 120);
        d.send(NetCmd::Open {
            pane: 1,
            term: term.clone(),
            worktree: None,
            rows: 40,
            cols: 120,
            kind: OpenKind::Tui,
        });
        let ok = pump(
            Duration::from_secs(15),
            Box::new(|ev| {
                matches!(
                    ev,
                    NetEvent::PaneStatus {
                        pane: 1,
                        status: thegn_gui::net::PaneStatus::Attached { .. }
                    }
                )
            }),
        );
        println!("tui open+attach: {}", if ok { "ok" } else { "TIMEOUT" });
        // First paint: the TUI draws its chrome once it has the PTY.
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(15)
            && screen(&term).iter().all(|l| l.trim().is_empty())
        {
            pump(Duration::from_millis(200), Box::new(|_| false));
        }
        pump(Duration::from_millis(1500), Box::new(|_| false));
        let before = screen(&term);
        println!(
            "first paint after {} ms; alt screen: {}; modes: {:?}",
            t0.elapsed().as_millis(),
            term.alt_screen(),
            term.modes()
        );
        for (i, l) in before.iter().take(4).enumerate() {
            println!("  row {i}: {l}");
        }
        println!(
            "  rows with text: {}",
            before.iter().filter(|l| !l.is_empty()).count()
        );

        let modes = term.modes();
        let key = |k: Key, m: Mods| {
            tui_key_bytes(
                &KeyInput {
                    key: Some(k),
                    text: None,
                    mods: m,
                },
                &modes,
            )
        };
        let mut step = |name: &str, bytes: Option<Vec<u8>>, base: &mut Vec<String>| {
            let Some(bytes) = bytes else {
                println!("step {name}: no bytes");
                return;
            };
            println!("step {name}: sending {:02x?}", bytes);
            d.send(NetCmd::Input { pane: 1, bytes });
            pump(Duration::from_millis(1200), Box::new(|_| false));
            let now = screen(&term);
            println!("  screen rows changed: {}", changed(base, &now));
            if changed(base, &now) > 0 {
                for (i, l) in now
                    .iter()
                    .enumerate()
                    .filter(|(i, l)| base.get(*i) != Some(*l))
                    .take(3)
                {
                    println!("    row {i}: {l}");
                }
            }
            *base = now;
        };
        let mut base = before.clone();
        step(
            "Ctrl+Space (palette, CSI 27 form)",
            key(Key::Char(' '), Mods::CTRL),
            &mut base,
        );
        step("Escape", key(Key::Escape, Mods::NONE), &mut base);
        step(
            "Ctrl+Shift+P",
            key(Key::Char('p'), Mods::CTRL | Mods::SHIFT),
            &mut base,
        );
        step("Escape", key(Key::Escape, Mods::NONE), &mut base);
        let click = |kind| {
            encode_mouse(
                MouseEvent {
                    kind,
                    col: 3,
                    row: 1,
                    mods: Mods::NONE,
                },
                &modes,
            )
        };
        step(
            "mouse press",
            click(MouseKind::Press(MouseButton::Left)),
            &mut base,
        );
        step(
            "mouse release",
            click(MouseKind::Release(MouseButton::Left)),
            &mut base,
        );
        d.send(NetCmd::Resize {
            pane: 1,
            rows: 30,
            cols: 100,
        });
        term.resize(30, 100);
        pump(Duration::from_millis(2000), Box::new(|_| false));
        let after = screen(&term);
        println!(
            "resize 100x30: emulator {:?}; rows with text: {}",
            term.size(),
            after.iter().filter(|l| !l.is_empty()).count()
        );
        d.send(NetCmd::Detach { pane: 1 });
        pump(Duration::from_millis(500), Box::new(|_| false));
        net.shutdown();
        println!("done in {} ms", start.elapsed().as_millis());
        return;
    }

    // An owned, interactive shell.
    let term = PaneTerm::new(24, 80);
    d.send(NetCmd::Open {
        pane: 1,
        term: term.clone(),
        worktree: None,
        rows: 24,
        cols: 80,
        kind: thegn_gui::net::OpenKind::Shell,
    });
    let ok = pump(
        Duration::from_secs(10),
        Box::new(|ev| {
            matches!(
                ev,
                NetEvent::PaneStatus {
                    pane: 1,
                    status: thegn_gui::net::PaneStatus::Attached { .. }
                }
            )
        }),
    );
    println!("open+attach: {}", if ok { "ok" } else { "TIMEOUT" });
    d.send(NetCmd::Input {
        pane: 1,
        bytes: b"echo thegn-gui-probe-$((6*7))\r".to_vec(),
    });
    let t0 = Instant::now();
    let mut found = false;
    while t0.elapsed() < Duration::from_secs(5) && !found {
        pump(Duration::from_millis(200), Box::new(|_| false));
        let emu = term.lock();
        let (rows, cols) = emu.size();
        for r in 0..rows {
            let line: String = (0..cols)
                .filter_map(|c| emu.cell(r, c))
                .map(|g| {
                    if g.text.is_empty() {
                        " ".into()
                    } else {
                        g.text
                    }
                })
                .collect();
            if line.contains("thegn-gui-probe-42") {
                println!("output row {r}: {}", line.trim_end());
                found = true;
            }
        }
    }
    println!(
        "typed input round-trip: {}",
        if found { "ok" } else { "NOT SEEN" }
    );
    d.send(NetCmd::Resize {
        pane: 1,
        rows: 30,
        cols: 100,
    });
    pump(
        Duration::from_secs(2),
        Box::new(|ev| {
            matches!(
                ev,
                NetEvent::View {
                    topic: Topic::Sessions,
                    ..
                }
            )
        }),
    );

    // Observe another session, if given.
    if let Some(id) = args.get(1) {
        let t2 = PaneTerm::new(24, 80);
        d.send(NetCmd::Attach {
            pane: 2,
            term: t2.clone(),
            session: id.clone(),
            interactive: false,
            rows: 24,
            cols: 80,
        });
        let ok = pump(
            Duration::from_secs(5),
            Box::new(|ev| {
                matches!(
                    ev,
                    NetEvent::PaneStatus {
                        pane: 2,
                        status: thegn_gui::net::PaneStatus::Attached { .. }
                    }
                )
            }),
        );
        println!(
            "observer attach {id}: {} (emulator {:?})",
            if ok { "ok" } else { "TIMEOUT" },
            t2.size()
        );
        d.send(NetCmd::Detach { pane: 2 });
    }
    d.send(NetCmd::Subscribe(Topic::panel("/tmp")));
    pump(
        Duration::from_secs(5),
        Box::new(|ev| {
            matches!(
                ev,
                NetEvent::View {
                    topic: Topic::Panel { .. },
                    ..
                }
            )
        }),
    );
    d.send(NetCmd::Detach { pane: 1 });
    pump(Duration::from_millis(500), Box::new(|_| false));
    net.shutdown();
    println!(
        "wakes: {wakes_seen}; done in {} ms",
        start.elapsed().as_millis()
    );
}

#[cfg(target_arch = "wasm32")]
fn main() {}
