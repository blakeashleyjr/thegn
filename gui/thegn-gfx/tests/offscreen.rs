//! Offscreen GPU render tests. They need an adapter; a software one
//! (lavapipe / llvmpipe) is fine. With none, each test prints a loud
//! `SKIPPED` line and passes — so a machine without a GPU still builds — unless
//! `THEGN_GFX_REQUIRE_ADAPTER=1`, in which case a missing adapter FAILS the
//! test. The dev box and CI set it: a green run there means pixels were drawn.
//!
//! On NixOS without a system Vulkan driver, lavapipe can be pointed at
//! directly, e.g.:
//! `LD_LIBRARY_PATH=$(nix eval --raw nixpkgs#vulkan-loader)/lib
//!  VK_ICD_FILENAMES=$(nix eval --raw nixpkgs#mesa)/share/vulkan/icd.d/lvp_icd.x86_64.json`

use thegn_gfx::sample::{BG, DemoScene, PANE};
use thegn_gfx::{
    Channel, CosmicText, GlyphAtlas, Gpu, OFFSCREEN_FORMAT, OffscreenTarget, Renderer, RowDamage,
    Scene,
};

// A skip must be loud in the test output; there is no logger in tests.
#[allow(clippy::disallowed_macros)]
fn gpu_or_skip(test: &str) -> Option<Gpu> {
    match pollster::block_on(Gpu::headless()) {
        Ok(g) => {
            eprintln!("{test}: adapter {}", g.describe());
            Some(g)
        }
        Err(e) => {
            if std::env::var_os("THEGN_GFX_REQUIRE_ADAPTER").is_some() {
                panic!("{test}: THEGN_GFX_REQUIRE_ADAPTER is set but no adapter: {e}");
            }
            eprintln!("\n*** SKIPPED {test}: no wgpu adapter ({e}). Nothing was rendered. ***\n");
            None
        }
    }
}

struct Rig {
    gpu: Gpu,
    target: OffscreenTarget,
    renderer: Renderer,
    text: CosmicText,
    atlas: GlyphAtlas,
    scene: Scene,
    demo: DemoScene,
}

const W: u32 = 640;
const H: u32 = 360;

impl Rig {
    fn new(gpu: Gpu) -> Self {
        let mut text = CosmicText::new();
        let atlas = GlyphAtlas::new(512);
        let renderer = Renderer::new(&gpu, OFFSCREEN_FORMAT, atlas.size());
        let target = OffscreenTarget::new(&gpu, W, H);
        let demo = DemoScene::new(&mut text, 1.0);
        Self {
            gpu,
            target,
            renderer,
            text,
            atlas,
            scene: Scene::new(),
            demo,
        }
    }

    fn frame(&mut self) -> (thegn_gfx::PrepareStats, thegn_gfx::RenderStats) {
        let p = self
            .renderer
            .prepare(&self.gpu, &mut self.scene, &mut self.atlas, (W, H));
        let mut enc = self.gpu.device.create_command_encoder(&Default::default());
        let r = self
            .renderer
            .render_target(&mut enc, &self.target, &self.scene, BG);
        self.gpu.queue.submit([enc.finish()]);
        (p, r)
    }
}

#[test]
fn renders_non_empty_deterministic_output() {
    let Some(gpu) = gpu_or_skip("renders_non_empty_deterministic_output") else {
        return;
    };
    let mut rig = Rig::new(gpu);
    rig.demo
        .layout(&mut rig.text, &mut rig.atlas, &mut rig.scene, (W, H));
    rig.frame();
    let a = rig.target.read_rgba(&rig.gpu);
    rig.frame();
    let b = rig.target.read_rgba(&rig.gpu);
    assert_eq!(a.len(), (W * H * 4) as usize);
    assert!(a == b, "two renders of the same scene differ");
    let bg = BG.0.map(|c| (c * 255.0).round() as u8);
    let distinct = a.chunks_exact(4).filter(|p| p[..3] != bg[..3]).count();
    assert!(
        distinct > (W * H / 10) as usize,
        "only {distinct} non-background pixels"
    );
    // Sidebar fill at (10, 300) is the exact sRGB colour we asked for.
    let px = &a[((300 * W + 10) * 4) as usize..][..4];
    assert_eq!(
        px,
        [0x15, 0x18, 0x1e, 0xff],
        "sRGB round-trip of a solid quad"
    );
    // Glyphs reached the pane: some pixel inside it is bright.
    let pane = rig.demo.pane_rect((W, H));
    let bright = (pane.y as u32..(pane.y + pane.h) as u32).any(|y| {
        (pane.x as u32..(pane.x + pane.w) as u32).any(|x| a[((y * W + x) * 4) as usize] > 0xc0)
    });
    assert!(bright, "no glyph pixels in the pane");
}

#[test]
fn work_shape_unchanged_scene_uploads_nothing_and_one_row_uploads_one_row() {
    let Some(gpu) = gpu_or_skip("work_shape") else {
        return;
    };
    let mut rig = Rig::new(gpu);
    rig.demo
        .layout(&mut rig.text, &mut rig.atlas, &mut rig.scene, (W, H));
    let (p0, r0) = rig.frame();
    // Atlas pixels go up as one strip per shelf that gained glyphs (at most
    // MAX_UPLOAD_STRIPS per page), not one bounding box per page: a first frame
    // that rasterises several glyph heights is several small writes.
    let strips = 2 * thegn_gfx::MAX_UPLOAD_STRIPS as u32;
    assert!(
        p0.instance_bytes > 0 && (1..=strips).contains(&p0.atlas_writes),
        "{p0:?}"
    );
    let box_bytes = u64::from(rig.atlas.page_size(thegn_gfx::AtlasPage::Mask)).pow(2);
    assert!(
        p0.atlas_bytes <= box_bytes,
        "strips never exceed the page: {} of {box_bytes}",
        p0.atlas_bytes
    );
    assert_eq!(r0.passes, 1);
    // One instanced draw per non-empty channel per list, and nothing else.
    let channels: u32 = rig
        .scene
        .lists()
        .map(|(_, l)| {
            Channel::ALL
                .iter()
                .filter(|c| l.channel_len(**c) > 0)
                .count() as u32
        })
        .sum();
    assert_eq!(
        r0.draw_calls, channels,
        "one instanced draw per occupied channel"
    );
    assert!(
        r0.draw_calls <= 3 * 2 + 4,
        "zones draw quads+glyphs, the pane at most 4 channels"
    );

    let (p1, r1) = rig.frame();
    assert_eq!(
        p1.total_bytes(),
        0,
        "an unchanged scene uploads nothing: {p1:?}"
    );
    assert_eq!(p1.lists_skipped, 4);
    assert_eq!(r1.draw_calls, r0.draw_calls);

    // One dirty row with already-cached glyphs: bytes for that row only.
    let row = 3;
    rig.demo.grid.write(row, 0, "lazy dog", Default::default());
    rig.demo.update_pane(
        &mut rig.text,
        &mut rig.atlas,
        &mut rig.scene,
        RowDamage::Rows(&[row]),
    );
    let (p2, _) = rig.frame();
    let cols = rig
        .demo
        .grid_renderer
        .fit(rig.demo.pane_rect((W, H)).w, 1e9)
        .0 as u64;
    // 16-byte cell instances: a row of glyphs plus a handful of decoration quads.
    let row_bytes = cols * 16 + 8 * 16;
    assert_eq!(p2.lists_uploaded, 1);
    assert!(
        p2.instance_bytes > 0 && p2.instance_bytes <= row_bytes,
        "{p2:?} > {row_bytes}"
    );
    assert_eq!(
        p2.atlas_writes, 0,
        "warm glyph cache: no rasterisation, no atlas upload"
    );

    // Scrolling the pane is a transform write, not an instance upload.
    rig.scene.list_mut(PANE).translate = [0.0, -17.0];
    let (p3, _) = rig.frame();
    assert_eq!((p3.instance_bytes, p3.transform_writes), (0, 1));

    // Fading a list is a uniform write too, and a pane move needs no rebuild.
    rig.scene.list_mut(PANE).opacity = 0.5;
    let (p4, _) = rig.frame();
    assert_eq!((p4.instance_bytes, p4.transform_writes), (0, 1));
}

/// A surface texture can differ in size from the configured surface. A real
/// `SurfaceFrame` needs a window, so an offscreen target of another size stands
/// in: the globals must follow the target, not what `prepare` was given.
#[test]
fn set_viewport_overrides_the_prepared_size() {
    let Some(gpu) = gpu_or_skip("set_viewport_overrides_the_prepared_size") else {
        return;
    };
    let mut rig = Rig::new(gpu);
    rig.demo
        .layout(&mut rig.text, &mut rig.atlas, &mut rig.scene, (W, H));
    assert_eq!(rig.renderer.viewport(), None);
    rig.renderer
        .prepare(&rig.gpu, &mut rig.scene, &mut rig.atlas, (W, H));
    assert_eq!(rig.renderer.viewport(), Some((W, H)));

    let small = OffscreenTarget::new(&rig.gpu, W / 2, H / 2);
    rig.renderer.set_viewport(&rig.gpu, small.size());
    assert_eq!(rig.renderer.viewport(), Some((W / 2, H / 2)));
    let mut enc = rig.gpu.device.create_command_encoder(&Default::default());
    rig.renderer.render_target(&mut enc, &small, &rig.scene, BG);
    rig.gpu.queue.submit([enc.finish()]);
    // Blocks until the GPU is done, so a validation error surfaces here.
    let px = small.read_rgba(&rig.gpu);
    assert_eq!(px.len(), (W / 2 * (H / 2) * 4) as usize);
}
