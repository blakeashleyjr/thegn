//! Scene-dump goldens: the demo data, per zone, at two window sizes and two
//! scale factors. A dump is every quad, every text run and every hit region
//! of a zone, in paint order — deterministic text, no GPU. Re-record with
//! `THEGN_GUI_UPDATE_GOLDEN=1 cargo test -p thegn-gui golden` and review
//! the diff.

use std::fmt::Write as _;
use std::path::PathBuf;

use thegn_gfx::Rgba;

use super::*;
use crate::net::PanelData;

fn hex(c: Rgba) -> String {
    let b = |v: f32| (v * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}{:02x}",
        b(c.0[0]),
        b(c.0[1]),
        b(c.0[2]),
        b(c.0[3])
    )
}

fn zone_name(id: ListId) -> &'static str {
    match id {
        i if i == ids::MASTHEAD => "masthead",
        i if i == ids::SIDEBAR => "sidebar",
        i if i == ids::SIDEBAR_ROWS => "sidebar-rows",
        i if i == ids::SIDEBAR_BAR => "sidebar-scrollbar",
        i if i == ids::TABBAR => "tabs",
        i if i == ids::CENTER => "center",
        i if i == ids::CENTER_TOP => "center-top",
        i if i == ids::PANEL => "panel",
        i if i == ids::STATUS => "status",
        i if i == ids::HANDLES => "handles",
        i if i == ids::SCRIM => "scrim",
        i if i == ids::PALETTE => "palette",
        _ => "other",
    }
}

fn dump_zone(r: &Rig, id: ListId) -> Option<String> {
    let list = r.scene.list(id)?;
    let ListId::Zone(n) = id else { return None };
    let mut out = String::new();
    let clip = list.clip.map_or("none".into(), |c| {
        format!("{:.1},{:.1} {:.1}x{:.1}", c.x, c.y, c.w, c.h)
    });
    let _ = writeln!(
        out,
        "z={} clip={clip} translate={:.1},{:.1}",
        list.z, list.translate[0], list.translate[1]
    );
    for q in list.quads().iter().filter(|q| !q.is_empty()) {
        let _ = writeln!(
            out,
            "q {:.1},{:.1} {:.1}x{:.1} fill={} border={} bw={:.1} r={:.1} style={}",
            q.rect[0],
            q.rect[1],
            q.rect[2],
            q.rect[3],
            hex(q.fill),
            hex(q.border),
            q.params[0],
            q.params[1],
            q.params[3]
        );
    }
    for t in r.view.trace(id) {
        let fit = t.fit.map_or(String::new(), |f| format!(" fit={f:.1}"));
        let _ = writeln!(
            out,
            "t {:?} @{:.1},{:.1}{fit} {}",
            t.text,
            t.x,
            t.y,
            hex(t.color)
        );
    }
    let map = r.view.hit_map();
    let map = map.lock();
    if let Some(z) = map.zone(n) {
        for g in &z.regions {
            let b = g.rect;
            let _ = writeln!(
                out,
                "h {:?} {:.1},{:.1} {:.1}x{:.1}{}",
                g.hit,
                b.x,
                b.y,
                b.w,
                b.h,
                if g.enabled { "" } else { " disabled" }
            );
        }
    }
    Some(out)
}

fn golden_path(case: &str) -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR")
            .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string()),
    )
    .join("tests/golden/view")
    .join(format!("{case}.txt"))
}

fn check(case: &str, sections: &[(String, String)]) {
    let mut doc = String::new();
    for (name, body) in sections {
        let _ = writeln!(doc, "=== {name}\n{body}");
    }
    let path = golden_path(case);
    if std::env::var_os("THEGN_GUI_UPDATE_GOLDEN").is_some_and(|v| v == "1") {
        std::fs::create_dir_all(path.parent().expect("golden dir")).expect("create golden dir");
        std::fs::write(&path, &doc).expect("write golden");
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing golden {}; record it with THEGN_GUI_UPDATE_GOLDEN=1",
            path.display()
        )
    });
    if want == doc {
        return;
    }
    // Name the first zone that differs, and the first differing line.
    let split = |s: &str| -> Vec<(String, String)> {
        s.split("=== ")
            .skip(1)
            .map(|sec| {
                let (n, b) = sec.split_once('\n').unwrap_or((sec, ""));
                (n.to_string(), b.to_string())
            })
            .collect()
    };
    let (w, g) = (split(&want), split(&doc));
    for (name, body) in &g {
        match w.iter().find(|(n, _)| n == name) {
            None => {
                panic!("{case}: zone `{name}` is new (re-record with THEGN_GUI_UPDATE_GOLDEN=1)")
            }
            Some((_, old)) if old != body => {
                let line = old
                    .lines()
                    .zip(body.lines())
                    .position(|(a, b)| a != b)
                    .unwrap_or(old.lines().count().min(body.lines().count()));
                panic!(
                    "{case}: zone `{name}` changed at line {line}\n  golden: {:?}\n  actual: {:?}\n(re-record with THEGN_GUI_UPDATE_GOLDEN=1 and review the diff)",
                    old.lines().nth(line),
                    body.lines().nth(line)
                );
            }
            _ => {}
        }
    }
    for (name, _) in &w {
        assert!(
            g.iter().any(|(n, _)| n == name),
            "{case}: zone `{name}` disappeared"
        );
    }
    panic!("{case}: dumps differ outside any zone");
}

fn sections(r: &Rig) -> Vec<(String, String)> {
    ids::ALL
        .iter()
        .filter_map(|id| dump_zone(r, *id).map(|d| (zone_name(*id).to_string(), d)))
        .collect()
}

fn panel_data() -> PanelData {
    use crate::net::{CiRun, GitFile, PrInfo};
    PanelData {
        index_tree: Some("demo-index-tree".into()),
        git: Ok(vec![
            GitFile {
                code: " M".into(),
                path: "gui/thegn-gui/src/app.rs".into(),
                blob: "demo-blob-app".into(),
            },
            GitFile {
                code: "A ".into(),
                path: "gui/thegn-gui/src/layout.rs".into(),
                blob: "demo-blob-layout".into(),
            },
            GitFile {
                code: "??".into(),
                path: "gui/web/index.html".into(),
                blob: "demo-blob-index".into(),
            },
        ]),
        pr: Ok(Some(PrInfo {
            number: 2171,
            title: "feat(gui): native client shell".into(),
            state: "OPEN".into(),
            draft: true,
        })),
        ci: Ok(vec![
            CiRun {
                name: "ci / lint".into(),
                state: "success".into(),
            },
            CiRun {
                name: "ci / test".into(),
                state: "in_progress".into(),
            },
        ]),
    }
}

fn panes_scene(w: u32, h: u32, scale: f32) -> Rig {
    let mut r = Rig::sized(w, h, scale);
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.act(UiAction::SplitRight);
    if let Some(wt) = r.app.panel_worktree() {
        r.app
            .update(UiEvent::Net(NetEvent::panel(wt, panel_data())));
    }
    r.frame();
    r
}

#[test]
fn golden_demo_zones_at_two_sizes_and_two_scales() {
    for (w, h) in [(1280u32, 800u32), (1920, 1080)] {
        for scale in [1.0f32, 2.65] {
            let r = panes_scene(w, h, scale);
            check(&format!("demo_{w}x{h}_s{scale:.2}"), &sections(&r));
        }
    }
}

#[test]
fn golden_palette_and_empty_states() {
    let mut r = Rig::sized(1280, 800, 1.0);
    r.frame();
    check("empty_1280x800_s1.00", &sections(&r));
    r.act(UiAction::OpenPalette);
    r.frame();
    check("palette_1280x800_s1.00", &sections(&r));
}

#[test]
fn the_dump_is_deterministic() {
    let (a, b) = (panes_scene(1280, 800, 1.0), panes_scene(1280, 800, 1.0));
    assert_eq!(sections(&a), sections(&b));
}
