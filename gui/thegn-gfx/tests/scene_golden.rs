//! Display-list golden: the demo scene's instances, serialised as text, must
//! match `tests/golden/demo_scene.txt`. No GPU needed — this pins layout,
//! shaping (bundled fonts), atlas packing and the grid's run-length output.
//!
//! Re-record after an intended change with
//! `THEGN_GFX_UPDATE_GOLDEN=1 cargo test -p thegn-gfx --test scene_golden`
//! and review the diff.

use thegn_gfx::sample::DemoScene;
use thegn_gfx::{CosmicText, GlyphAtlas, Scene};

fn check(name: &str, actual: &str) {
    // Read at run time (a shared target dir can hand this binary to another checkout).
    let manifest = std::env::var("CARGO_MANIFEST_DIR")
        .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string());
    let path = format!("{manifest}/tests/golden/{name}");
    if std::env::var_os("THEGN_GFX_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, actual).expect("write golden");
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e} (record it with THEGN_GFX_UPDATE_GOLDEN=1)"));
    if expected != actual {
        let first = expected
            .lines()
            .zip(actual.lines())
            .position(|(a, b)| a != b)
            .unwrap_or(expected.lines().count().min(actual.lines().count()));
        panic!(
            "{name} differs from golden at line {}:\n  golden: {:?}\n  actual: {:?}\n\
             (re-record with THEGN_GFX_UPDATE_GOLDEN=1 if the change is intended)",
            first + 1,
            expected.lines().nth(first),
            actual.lines().nth(first)
        );
    }
}

#[test]
fn demo_scene_matches_golden() {
    let mut text = CosmicText::new();
    let mut atlas = GlyphAtlas::new(512);
    let mut scene = Scene::new();
    let mut demo = DemoScene::new(&mut text, 1.0);
    demo.grid.resize(6, 40);
    demo.layout(&mut text, &mut atlas, &mut scene, (520, 200));
    check("demo_scene.txt", &scene.dump());
}

#[test]
fn demo_scene_is_deterministic_across_instances() {
    let build = || {
        let mut text = CosmicText::new();
        let mut atlas = GlyphAtlas::new(512);
        let mut scene = Scene::new();
        let mut demo = DemoScene::new(&mut text, 2.0);
        demo.layout(&mut text, &mut atlas, &mut scene, (1600, 900));
        scene.dump()
    };
    assert_eq!(build(), build());
}
