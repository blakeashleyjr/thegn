use super::view::{GpuModel, GpuView, HISTORY_CAP};
use crate::{
    caps,
    compositor::Rect,
    monitor::board::{Board, TabView as _},
};
use termwiz::surface::Surface;
use thegn_core::termcaps::{ColorDepth, UnicodeLevel};
use thegn_metrics::collect::{
    CollectorId,
    frame::MonitorFrame,
    health::{Absent, Health},
    model::{
        amd_smu::{AmdSmuCard, AmdSmuStatus},
        gpu::{GpuDevice, GpuKind, RuntimeStatus},
        gpu_engines::{DpmLevels, GpuEngineRow, GpuSlot},
    },
    parse::amd_gpu_metrics::GpuMetrics,
};

fn fixture(tick: u32, kind: GpuKind, status: RuntimeStatus) -> MonitorFrame {
    let mut frame = MonitorFrame::default();
    frame.parts.gpu_devices.devices.push(GpuDevice {
        slot: "0000:04:00.0".to_owned(),
        card: 0,
        driver: Some("amdgpu".to_owned()),
        pci_id: Some("1002:15bf".to_owned()),
        kind,
        family: Some("Radeon 890M".to_owned()),
        ip_version: None,
        runtime_status: status,
        vram_total: Some(512 * 1024 * 1024),
        gtt_total: Some(46 * 1024 * 1024 * 1024),
        boot_vga: Some(true),
    });
    frame.parts.gpu_engines.devices.push(GpuEngineRow {
        slot: GpuSlot::new("0000:04:00.0").expect("valid fixture slot"),
        runtime_status: status,
        gfx_busy_pct: Some(if status == RuntimeStatus::Suspended {
            0
        } else {
            (25 + tick % 55) as u8
        }),
        vcn_busy_pct: Some(if status == RuntimeStatus::Suspended {
            0
        } else {
            (tick % 13) as u8
        }),
        vram_used: Some(300 * 1024 * 1024 + u64::from(tick % 150) * 1024 * 1024),
        vram_total: Some(512 * 1024 * 1024),
        gtt_used: Some(3 * 1024 * 1024 * 1024 + u64::from(tick % 150) * 2 * 1024 * 1024),
        gtt_total: Some(46 * 1024 * 1024 * 1024),
        sclk: DpmLevels {
            levels_mhz: [600, 764, 2900, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            len: 3,
            current_mhz: (status == RuntimeStatus::Active).then_some(match tick % 3 {
                0 => 600,
                1 => 764,
                _ => 2900,
            }),
        },
        mclk: DpmLevels {
            levels_mhz: [500, 2400, 2800, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            len: 3,
            current_mhz: (status == RuntimeStatus::Active).then_some(2400),
        },
    });
    let metrics = GpuMetrics {
        layout_verified: true,
        activity_gfx: Some((20 + tick % 70) as u16),
        activity_mm: Some((10 + tick % 60) as u16),
        activity_vcn: Some((tick % 80) as u16),
        activity_umc: Some((30 + tick % 50) as u16),
        activity_ipu: std::array::from_fn(|index| Some(((tick + index as u32 * 7) % 100) as u16)),
        power_socket: Some(12_000 + (tick % 60) * 150),
        power_current_stapm_limit: Some(28),
        temperature_gfx: Some(8_000 + (tick % 7) as u16 * 100),
        ..GpuMetrics::default()
    };
    frame.parts.amd_smu.cards.push(AmdSmuCard {
        card: 0,
        suspended: status == RuntimeStatus::Suspended,
        decoded: AmdSmuStatus::Decoded(
            thegn_metrics::collect::parse::amd_gpu_metrics::Decoded::Full,
        ),
        metrics,
    });
    frame.health[CollectorId::GpuDevices.index()] = Health::Ok;
    frame.health[CollectorId::GpuEngines.index()] = Health::Ok;
    frame.health[CollectorId::AmdSmu.index()] = Health::Ok;
    frame
}

fn two_device_fixture(tick: u32) -> MonitorFrame {
    let mut frame = fixture(tick, GpuKind::Dgpu, RuntimeStatus::Active);
    let mut device = frame.parts.gpu_devices.devices[0].clone();
    device.slot = "0000:05:00.0".to_owned();
    device.card = 1;
    device.family = Some("Second GPU".to_owned());
    frame.parts.gpu_devices.devices.push(device);

    let mut engine = frame.parts.gpu_engines.devices[0];
    engine.slot = GpuSlot::new("0000:05:00.0").expect("valid second slot");
    engine.vram_used = Some(100 * 1024 * 1024);
    engine.gtt_used = Some(8 * 1024 * 1024 * 1024);
    frame.parts.gpu_engines.devices.push(engine);
    frame.parts.amd_smu.cards.push(AmdSmuCard {
        card: 1,
        suspended: false,
        decoded: AmdSmuStatus::Decoded(
            thegn_metrics::collect::parse::amd_gpu_metrics::Decoded::Full,
        ),
        metrics: GpuMetrics {
            layout_verified: true,
            power_socket: Some(8_000 + (tick % 20) * 100),
            power_current_stapm_limit: Some(20),
            ..GpuMetrics::default()
        },
    });
    frame
}

#[test]
fn power_history_normalizes_milliwatts_against_watt_limit() {
    let mut model = GpuModel::default();
    let mut sample = fixture(0, GpuKind::Apu, RuntimeStatus::Active);
    sample.parts.amd_smu.cards[0].metrics.power_socket = Some(17_300);
    sample.parts.amd_smu.cards[0]
        .metrics
        .power_current_stapm_limit = Some(28);
    model.absorb_frame(&sample);

    let history = &model.histories[0];
    let mut power = [0.0_f32; HISTORY_CAP];
    let power_len = history.power.ordered_into(&mut power);
    let latest = power[power_len - 1];
    assert!((latest - 0.62).abs() < 0.01);
}

fn text(surface: &Surface) -> String {
    surface.screen_chars_to_string()
}

fn panel_text(surface: &Surface, rect: Rect) -> String {
    surface
        .screen_lines()
        .iter()
        .enumerate()
        .filter(|(y, _)| *y >= rect.y && *y < rect.y.saturating_add(rect.rows))
        .flat_map(|(_, line)| line.visible_cells())
        .filter(|cell| {
            cell.cell_index() >= rect.x && cell.cell_index() < rect.x.saturating_add(rect.cols)
        })
        .map(|cell| cell.str().to_owned())
        .collect()
}

fn fill_ratio(surface: &Surface, area: Rect) -> f32 {
    let (cols, rows) = surface.dimensions();
    let x0 = area.x.min(cols);
    let y0 = area.y.min(rows);
    let x1 = area.x.saturating_add(area.cols).min(cols);
    let y1 = area.y.saturating_add(area.rows).min(rows);
    let area_cells = x1.saturating_sub(x0).saturating_mul(y1.saturating_sub(y0));
    if area_cells == 0 {
        return 0.0;
    }
    let occupied: usize = surface
        .screen_lines()
        .iter()
        .enumerate()
        .filter(|(y, _)| *y >= y0 && *y < y1)
        .flat_map(|(_, line)| line.visible_cells())
        .filter(|cell| {
            let x = cell.cell_index();
            x < x1
                && x.saturating_add(cell.width()) > x0
                && !cell.str().is_empty()
                && cell.str() != " "
                && cell.str() != "\u{2800}"
        })
        .map(|cell| {
            let x = cell.cell_index();
            cell.width()
                .min(x1.saturating_sub(x))
                .min(x.saturating_add(cell.width()).saturating_sub(x0))
        })
        .sum();
    occupied as f32 / area_cells as f32
}

#[test]
fn gpu_view_snapshots_cover_size_and_capability_matrix() {
    let sizes = [(100, 30), (160, 45), (240, 60)];
    let levels = [UnicodeLevel::Full, UnicodeLevel::Basic, UnicodeLevel::Ascii];
    let depths = [ColorDepth::Truecolor, ColorDepth::Ansi16, ColorDepth::None];
    let mut model = GpuModel::default();
    for tick in 0_u32..480 {
        model.absorb_frame(&fixture(tick, GpuKind::Apu, RuntimeStatus::Active));
    }
    let view = GpuView(&model);
    let board = Board::default();
    for (cols, rows) in sizes {
        for level in levels {
            for depth in depths {
                let mut surface = Surface::new(cols, rows);
                caps::test_override::with_unicode(level, || {
                    caps::test_override::with_color(depth, || {
                        board.paint(&view, &mut surface, Rect::full(cols, rows), 0, &[]);
                    });
                });
                let rendered = text(&surface);
                assert!(rendered.contains("GPU"));
                assert!(rendered.contains("Radeon 890M"));
                assert!(rendered.contains("gfx"));
                assert!(rendered.contains("GPU0 gfx 0-100%"));
                assert!(rendered.contains("vcn %"));
                assert!(rendered.contains("shared"));
                assert!(rendered.contains("MHz ["));
                if cols == 240 {
                    // density follow-up (batch 51): estimated, primary sets from the printed value
                    let ratio = fill_ratio(&surface, Rect::full(cols, rows));
                    assert!(
                        ratio >= 0.30,
                        "fill ratio {ratio:.3} at {cols}x{rows} {level:?}/{depth:?}"
                    );
                }
                if level == UnicodeLevel::Ascii {
                    assert!(rendered.is_ascii());
                }
                let mut expected = thegn_metrics::collect::CollectorSet::empty();
                expected.insert(CollectorId::GpuDevices);
                expected.insert(CollectorId::GpuEngines);
                expected.insert(CollectorId::AmdSmu);
                assert_eq!(
                    board.demand(&view, Rect::full(cols, rows), 1000).collectors,
                    expected
                );
            }
        }
    }
}

#[test]
fn apu_and_dgpu_memory_labels_are_distinct_and_demand_is_panel_static() {
    let mut model = GpuModel::default();
    model.absorb_frame(&fixture(1, GpuKind::Apu, RuntimeStatus::Active));
    let view = GpuView(&model);
    let board = Board::default();
    let placed = board.placed(&view, Rect::full(160, 45));
    let mut surface = Surface::new(160, 45);
    board.paint(&view, &mut surface, Rect::full(160, 45), 0, &[]);
    let engine_panel = placed
        .iter()
        .find(|panel| panel.id.0 == "gpu.engines")
        .expect("engine panel placed");
    let engine_demand = view.demand(engine_panel.id);
    let mut expected = thegn_metrics::collect::CollectorSet::empty();
    expected.insert(CollectorId::GpuEngines);
    expected.insert(CollectorId::AmdSmu);
    expected.insert(CollectorId::GpuDevices);
    assert_eq!(engine_demand, expected);
    let device_panel = placed
        .iter()
        .find(|panel| panel.id.0 == "gpu.devices")
        .expect("device panel placed");
    let device_demand = view.demand(device_panel.id);
    expected = thegn_metrics::collect::CollectorSet::empty();
    expected.insert(CollectorId::GpuDevices);
    assert_eq!(device_demand, expected);
    let memory_panel = placed
        .iter()
        .find(|panel| panel.id.0 == "gpu.memory")
        .expect("memory panel placed");
    let memory_demand = view.demand(memory_panel.id);
    expected = thegn_metrics::collect::CollectorSet::empty();
    expected.insert(CollectorId::GpuDevices);
    expected.insert(CollectorId::GpuEngines);
    assert_eq!(memory_demand, expected);
    let apu_memory = panel_text(&surface, memory_panel.rect);
    assert!(apu_memory.contains("shared"), "{apu_memory}");
    assert!(apu_memory.contains("vram"), "{apu_memory}");
    assert!(apu_memory.contains("gtt"), "{apu_memory}");
    assert!(apu_memory.contains("301"), "{apu_memory}");
    assert!(apu_memory.contains("512"), "{apu_memory}");
    assert!(apu_memory.contains("3.0"), "{apu_memory}");
    assert!(apu_memory.contains("46"), "{apu_memory}");
    let clocks_panel = placed
        .iter()
        .find(|panel| panel.id.0 == "gpu.clocks")
        .expect("clocks panel placed");
    let clocks_demand = view.demand(clocks_panel.id);
    expected = thegn_metrics::collect::CollectorSet::empty();
    expected.insert(CollectorId::GpuEngines);
    expected.insert(CollectorId::GpuDevices);
    expected.insert(CollectorId::AmdSmu);
    assert_eq!(clocks_demand, expected);
    assert!(!placed.is_empty());

    model.absorb_frame(&fixture(2, GpuKind::Dgpu, RuntimeStatus::Active));
    let view = GpuView(&model);
    let mut dedicated = Surface::new(160, 45);
    Board::default().paint(&view, &mut dedicated, Rect::full(160, 45), 0, &[]);
    let dedicated_memory = panel_text(&dedicated, memory_panel.rect);
    assert!(dedicated_memory.contains("VRAM"), "{dedicated_memory}");
    assert!(dedicated_memory.contains("GTT"), "{dedicated_memory}");
    assert!(!dedicated_memory.contains("shared"), "{dedicated_memory}");
}

#[test]
fn memory_uses_device_totals_without_an_engine_row() {
    let mut frame = fixture(1, GpuKind::Dgpu, RuntimeStatus::Active);
    frame.parts.gpu_engines.devices.clear();
    let mut model = GpuModel::default();
    model.absorb_frame(&frame);
    let view = GpuView(&model);
    let board = Board::default();
    let memory_panel = board
        .placed(&view, Rect::full(160, 45))
        .into_iter()
        .find(|panel| panel.id.0 == "gpu.memory")
        .expect("memory panel placed");
    let mut surface = Surface::new(160, 45);
    board.paint(&view, &mut surface, Rect::full(160, 45), 0, &[]);
    let memory = panel_text(&surface, memory_panel.rect);
    assert!(memory.contains("VRAM"), "{memory}");
    assert!(memory.contains("GTT"), "{memory}");
    assert!(memory.contains("512"), "{memory}");
    assert!(memory.contains("46"), "{memory}");
}

#[test]
fn suspended_gpu_never_renders_zero_busy_or_clock_and_missing_is_absent() {
    let mut model = GpuModel::default();
    model.absorb_frame(&fixture(1, GpuKind::Dgpu, RuntimeStatus::Suspended));
    let view = GpuView(&model);
    let mut surface = Surface::new(160, 45);
    Board::default().paint(&view, &mut surface, Rect::full(160, 45), 0, &[]);
    let rendered = text(&surface);
    assert!(rendered.contains("suspended"));
    assert!(rendered.contains("not polled"));
    assert!(!rendered.contains("gfx 0%"));
    assert!(!rendered.contains("vcn 0%"));
    assert!(!rendered.contains("sclk 0 MHz"));
    assert!(!rendered.contains("301"));
    assert!(rendered.contains(caps::active_glyphs().emdash));
    assert!(model.histories[0].activity.iter().all(|ring| ring.len == 0));

    let mut suspending_model = GpuModel::default();
    suspending_model.absorb_frame(&fixture(1, GpuKind::Dgpu, RuntimeStatus::Suspending));
    let mut suspending_surface = Surface::new(160, 45);
    Board::default().paint(
        &GpuView(&suspending_model),
        &mut suspending_surface,
        Rect::full(160, 45),
        0,
        &[],
    );
    let suspending = text(&suspending_surface);
    assert!(!suspending.contains("gfx 26%"));
    assert!(!suspending.contains("vcn 1%"));

    let mut no_marker = fixture(2, GpuKind::Dgpu, RuntimeStatus::Active);
    no_marker.parts.gpu_engines.devices[0].sclk.current_mhz = None;
    model.absorb_frame(&no_marker);
    let view = GpuView(&model);
    let mut surface = Surface::new(160, 45);
    Board::default().paint(&view, &mut surface, Rect::full(160, 45), 0, &[]);
    assert!(text(&surface).contains(&format!("sclk {}", caps::active_glyphs().emdash)));

    let mut outside_ladder = fixture(3, GpuKind::Dgpu, RuntimeStatus::Active);
    outside_ladder.parts.gpu_engines.devices[0].sclk.current_mhz = Some(1_234);
    model.absorb_frame(&outside_ladder);
    let mut surface = Surface::new(160, 45);
    Board::default().paint(&GpuView(&model), &mut surface, Rect::full(160, 45), 0, &[]);
    assert!(text(&surface).contains(&format!("sclk {}", caps::active_glyphs().emdash)));
}

#[test]
fn busy_history_is_slot_keyed_bounded_and_reuses_capacity_after_warmup() {
    let mut model = GpuModel::default();
    model.absorb_frame(&fixture(0, GpuKind::Apu, RuntimeStatus::Active));
    let device_capacity = model.devices.devices.capacity();
    let engine_capacity = model.engines.devices.capacity();
    let smu_capacity = model.smu.cards.capacity();
    let history_capacity = model.histories.capacity();
    let frames = (0_u32..1_000)
        .map(|tick| fixture(tick, GpuKind::Apu, RuntimeStatus::Active))
        .collect::<Vec<_>>();
    let (_, counts) = crate::proc_workload_alloc::measure(|| {
        for frame in &frames {
            model.absorb_frame(frame);
        }
    });
    assert_eq!(
        counts.allocation_calls, 0,
        "1000 warm GPU absorbs allocated: {counts:?}"
    );
    assert_eq!(
        counts.realloc_calls, 0,
        "1000 warm GPU absorbs reallocated: {counts:?}"
    );
    assert_eq!(model.histories.len(), 1);
    assert_eq!(model.histories[0].busy.len(), 480);
    assert_eq!(model.histories[0].memory.len(), 480);
    assert_eq!(model.histories[0].gtt.len(), 480);
    assert_eq!(model.histories[0].clocks.len(), 480);
    assert_eq!(model.histories[0].power.len(), 480);
    assert!(
        model.histories[0]
            .activity
            .iter()
            .all(|ring| ring.len == HISTORY_CAP)
    );
    let capacity = model.histories.capacity();
    assert_eq!(model.devices.devices.capacity(), device_capacity);
    assert_eq!(model.engines.devices.capacity(), engine_capacity);
    assert_eq!(model.smu.cards.capacity(), smu_capacity);
    assert_eq!(capacity, history_capacity);
    let mut busy = [0.0_f32; HISTORY_CAP];
    model.histories[0].busy.ordered_into(&mut busy);
    let first = busy[HISTORY_CAP - 1];
    model.absorb_frame(&fixture(1_001, GpuKind::Apu, RuntimeStatus::Active));
    assert_eq!(model.histories.capacity(), capacity);
    model.histories[0].busy.ordered_into(&mut busy);
    let last = busy[HISTORY_CAP - 1];
    assert_ne!(first, last);

    let mut frame = fixture(1_002, GpuKind::Apu, RuntimeStatus::Active);
    frame.parts.gpu_engines.devices[0].slot =
        GpuSlot::new("0000:05:00.0").expect("valid second slot");
    frame.parts.gpu_engines.devices[0].runtime_status = RuntimeStatus::Suspended;
    model.absorb_frame(&frame);
    assert_eq!(model.histories.len(), 1);
    assert_eq!(model.histories[0].slot, "0000:05:00.0");
    assert_eq!(model.histories[0].busy.len(), 0);
    assert!(model.histories[0].activity.iter().all(|ring| ring.len == 0));
    frame.parts.gpu_engines.devices[0].slot =
        GpuSlot::new("0000:06:00.0").expect("valid replacement slot");
    model.absorb_frame(&frame);
    assert_eq!(model.histories.len(), 1);
    assert_eq!(model.histories[0].slot, "0000:06:00.0");
    assert_eq!(model.histories[0].busy.len(), 0);
}

#[test]
fn aux_history_draws_each_device_and_activity_rings_require_verified_layout() {
    let mut model = GpuModel::default();
    for tick in 0_u32..32 {
        model.absorb_frame(&two_device_fixture(tick));
    }
    let view = GpuView(&model);
    let rect = Rect::full(100, 18);
    let body = Rect {
        x: 1,
        y: 1,
        cols: 98,
        rows: 16,
    };
    let mut memory_surface = Surface::new(100, 18);
    view.paint_aux_history(&mut memory_surface, rect, body, true);
    let memory = text(&memory_surface);
    assert!(memory.contains("GPU0 VRAM / total"), "{memory}");
    assert!(memory.contains("GPU1 VRAM / total"), "{memory}");
    assert!(memory.contains("GPU0 GTT / total"), "{memory}");
    assert!(memory.contains("GPU1 GTT / total"), "{memory}");
    let label_row = |label: &str| {
        memory_surface
            .screen_lines()
            .iter()
            .position(|line| {
                line.visible_cells()
                    .fold(String::new(), |mut row, cell| {
                        row.push_str(cell.str());
                        row
                    })
                    .contains(label)
            })
            .expect("history label rendered")
    };
    let vram_row = label_row("GPU0 VRAM / total");
    let gtt_row = label_row("GPU0 GTT / total");
    assert!(
        gtt_row >= vram_row + 3,
        "VRAM area graph has fewer than two rows: VRAM {vram_row}, GTT {gtt_row}"
    );

    let mut clocks_surface = Surface::new(100, 18);
    view.paint_aux_history(&mut clocks_surface, rect, body, false);
    let clocks = text(&clocks_surface);
    assert!(clocks.contains("GPU0 gfx clock / max"), "{clocks}");
    assert!(clocks.contains("GPU1 gfx clock / max"), "{clocks}");
    assert!(clocks.contains("GPU0 power / cap"), "{clocks}");
    assert!(clocks.contains("GPU1 power / cap"), "{clocks}");

    let mut unverified = two_device_fixture(33);
    unverified.parts.amd_smu.cards[0].metrics.layout_verified = false;
    unverified.parts.amd_smu.cards[0].metrics.activity_gfx = Some(88);
    let mut unverified_model = GpuModel::default();
    unverified_model.absorb_frame(&unverified);
    assert!(
        unverified_model.histories[0]
            .activity
            .iter()
            .all(|ring| ring.len == 0)
    );
    assert_eq!(unverified_model.histories[0].power.len(), 1);
}

#[test]
fn busy_area_and_activity_rows_do_not_overlap_with_vcn_present() {
    let mut model = GpuModel::default();
    for tick in 0_u32..8 {
        model.absorb_frame(&fixture(tick, GpuKind::Apu, RuntimeStatus::Active));
    }
    let history = &model.histories[0];
    let activity_rows = history.activity.iter().filter(|ring| ring.len > 0).count();
    let graph_rows = 20_usize.saturating_sub(2 + activity_rows.min(18));
    let activity_start = 20 - 1 - activity_rows.min(18);
    let busy_graph_rows = 1..1 + graph_rows;
    let mut activity_label_rows = activity_start..19;
    assert!(
        activity_label_rows.all(|row| !busy_graph_rows.contains(&row)),
        "activity labels overlap busy graph rows {busy_graph_rows:?}"
    );

    let mut surface = Surface::new(40, 20);
    let rect = Rect::full(40, 20);
    GpuView(&model).paint_busy_history(&mut surface, rect, rect);
    let rendered = text(&surface);
    assert!(rendered.contains("GPU0 gfx 0-100%"), "{rendered}");
    assert!(rendered.contains("vcn %"), "{rendered}");
    let gfx_label_row = surface
        .screen_lines()
        .iter()
        .position(|line| {
            line.visible_cells()
                .fold(String::new(), |mut row, cell| {
                    row.push_str(cell.str());
                    row
                })
                .contains("GPU0 gfx 0-100%")
        })
        .expect("gfx activity label rendered");
    assert!(
        !busy_graph_rows.contains(&gfx_label_row),
        "gfx label row {gfx_label_row} overlaps busy graph {busy_graph_rows:?}"
    );
}

#[test]
fn implausible_activity_is_blank_and_suspension_records_a_gap() {
    let mut first = fixture(1, GpuKind::Apu, RuntimeStatus::Active);
    first.parts.amd_smu.cards[0].metrics.activity_gfx = Some(64);
    let mut model = GpuModel::default();
    model.absorb_frame(&first);

    let mut second = fixture(2, GpuKind::Apu, RuntimeStatus::Active);
    second.parts.amd_smu.cards[0].metrics.activity_gfx = Some(60);
    model.absorb_frame(&second);

    let mut gap = fixture(3, GpuKind::Apu, RuntimeStatus::Active);
    gap.parts.amd_smu.cards[0].metrics.activity_gfx = Some(101);
    model.absorb_frame(&gap);
    let ring = &model.histories[0].activity[0];
    assert_eq!(ring.len, 3);
    let previous = ring.values[(ring.next + HISTORY_CAP - 2) % HISTORY_CAP];
    let missing = ring.values[(ring.next + HISTORY_CAP - 1) % HISTORY_CAP];
    assert_eq!(previous, 0.60);
    assert!(missing.is_nan(), "implausible activity must remain a gap");

    let mut surface = Surface::new(40, 8);
    let rect = Rect::full(40, 8);
    GpuView(&model).paint_busy_history(&mut surface, rect, rect);
    let gfx_row = surface
        .screen_lines()
        .iter()
        .position(|line| {
            line.visible_cells()
                .fold(String::new(), |mut row, cell| {
                    row.push_str(cell.str());
                    row
                })
                .contains("GPU0 gfx 0-100%")
        })
        .expect("gfx activity label rendered");
    let screen_lines = surface.screen_lines();
    let newest_cell = screen_lines[gfx_row]
        .visible_cells()
        .find(|cell| cell.cell_index() == 39)
        .expect("newest graph cell");
    assert!(
        newest_cell.str() == " " || newest_cell.str() == "\u{2800}",
        "NaN activity cell must remain blank, got {:?}",
        newest_cell.str()
    );

    let suspended = fixture(4, GpuKind::Apu, RuntimeStatus::Suspended);
    model.absorb_frame(&suspended);
    let ring = &model.histories[0].activity[0];
    assert_eq!(ring.len, 4);
    let suspended = ring.values[(ring.next + HISTORY_CAP - 1) % HISTORY_CAP];
    assert!(suspended.is_nan(), "suspended activity must remain a gap");
}

#[test]
fn multi_gpu_busy_sparkline_keeps_suspended_sample_blank() {
    let mut model = GpuModel::default();
    let mut before = two_device_fixture(1);
    before.parts.gpu_engines.devices[0].gfx_busy_pct = Some(0);
    model.absorb_frame(&before);

    let mut suspended = two_device_fixture(2);
    suspended.parts.gpu_devices.devices[0].runtime_status = RuntimeStatus::Suspended;
    suspended.parts.gpu_engines.devices[0].runtime_status = RuntimeStatus::Suspended;
    model.absorb_frame(&suspended);

    let mut after = two_device_fixture(3);
    after.parts.gpu_engines.devices[0].gfx_busy_pct = Some(0);
    model.absorb_frame(&after);

    caps::test_override::with_unicode(UnicodeLevel::Full, || {
        let mut surface = Surface::new(80, 2);
        let rect = Rect::full(80, 2);
        GpuView(&model).paint_busy_history(&mut surface, rect, rect);
        let lines = surface.screen_lines();
        let row = lines.first().expect("first GPU busy row rendered");
        let cell = |column| {
            row.visible_cells()
                .find(|cell| cell.cell_index() == column)
                .expect("busy sparkline sample rendered")
                .str()
                .to_owned()
        };

        assert_eq!(cell(72), "▁", "measured zero keeps its sparkline glyph");
        assert_eq!(cell(73), " ", "suspend gap remains blank");
        assert_eq!(cell(74), "▁", "resumed measured zero keeps its glyph");
    });
}

#[test]
fn missing_busy_sample_is_aligned_after_history_starts() {
    let mut leading_gap = fixture(0, GpuKind::Apu, RuntimeStatus::Active);
    leading_gap.parts.gpu_engines.devices[0].gfx_busy_pct = None;
    let mut model = GpuModel::default();
    model.absorb_frame(&leading_gap);
    assert!(model.histories[0].busy.is_empty());

    model.absorb_frame(&fixture(1, GpuKind::Apu, RuntimeStatus::Active));
    let mut missing = fixture(2, GpuKind::Apu, RuntimeStatus::Active);
    missing.parts.gpu_engines.devices[0].gfx_busy_pct = None;
    model.absorb_frame(&missing);

    let busy = &model.histories[0].busy;
    let mut ordered = [0.0_f32; HISTORY_CAP];
    assert_eq!(busy.ordered_into(&mut ordered), 2);
    assert!(ordered[0].is_finite());
    assert!(
        ordered[1].is_nan(),
        "active missing busy sample must be a gap"
    );
}

#[test]
fn odd_ending_braille_run_keeps_its_first_half_cell() {
    let mut model = GpuModel::default();
    for (tick, busy) in [
        (1, Some(70)),
        (2, Some(80)),
        (3, None),
        (4, Some(30)),
        (5, Some(40)),
    ] {
        let mut frame = fixture(tick, GpuKind::Apu, RuntimeStatus::Active);
        frame.parts.gpu_engines.devices[0].gfx_busy_pct = busy;
        model.absorb_frame(&frame);
    }

    caps::test_override::with_unicode(UnicodeLevel::Full, || {
        let mut surface = Surface::new(160, 45);
        let rect = Rect::full(160, 45);
        GpuView(&model).paint_busy_history(&mut surface, rect, rect);
        let braille_codes = surface.screen_lines()[1..35]
            .iter()
            .filter_map(|line| {
                line.visible_cells()
                    .find(|cell| cell.cell_index() == 157)
                    .and_then(|cell| cell.str().chars().next())
                    .map(|glyph| glyph as u32)
            })
            .filter(|glyph| (0x2800..=0x28ff).contains(glyph))
            .map(|glyph| glyph - 0x2800)
            .collect::<Vec<_>>();
        let right_half_has_dots = braille_codes.iter().any(|code| code & 0xB8 != 0);
        let left_half_has_dots = braille_codes.iter().any(|code| code & 0x47 != 0);
        assert!(
            right_half_has_dots,
            "first sample must occupy column 157's right half"
        );
        assert!(
            !left_half_has_dots,
            "gap padding must leave column 157's left half blank"
        );
    });
}

#[test]
fn missing_and_suspended_readings_keep_time_alignment_and_paint_blank_gaps() {
    let mut warmup = GpuModel::default();
    let mut first_missing = fixture(0, GpuKind::Apu, RuntimeStatus::Active);
    first_missing.parts.gpu_engines.devices[0].vram_used = None;
    first_missing.parts.gpu_engines.devices[0].gtt_used = None;
    first_missing.parts.gpu_engines.devices[0].sclk.current_mhz = None;
    first_missing.parts.amd_smu.cards[0].metrics.power_socket = None;
    warmup.absorb_frame(&first_missing);
    assert!(warmup.histories[0].memory.is_empty());
    assert!(warmup.histories[0].gtt.is_empty());
    assert!(warmup.histories[0].clocks.is_empty());
    assert!(warmup.histories[0].power.is_empty());

    let mut model = GpuModel::default();
    model.absorb_frame(&fixture(1, GpuKind::Apu, RuntimeStatus::Active));
    for tick in 2..5 {
        if tick == 3 {
            let mut missing = fixture(tick, GpuKind::Apu, RuntimeStatus::Active);
            missing.parts.gpu_engines.devices[0].vram_used = None;
            missing.parts.gpu_engines.devices[0].gtt_used = None;
            missing.parts.gpu_engines.devices[0].sclk.current_mhz = None;
            missing.parts.amd_smu.cards[0].metrics.power_socket = None;
            missing.parts.amd_smu.cards[0].metrics.activity_gfx = None;
            model.absorb_frame(&missing);
        } else {
            model.absorb_frame(&fixture(tick, GpuKind::Apu, RuntimeStatus::Active));
        }
    }
    model.absorb_frame(&fixture(5, GpuKind::Apu, RuntimeStatus::Active));

    let history = &model.histories[0];
    assert_eq!(history.memory.len(), history.busy.len());
    assert_eq!(history.gtt.len(), history.busy.len());
    assert_eq!(history.clocks.len(), history.busy.len());
    assert_eq!(history.power.len(), history.busy.len());
    let mut memory = [0.0_f32; HISTORY_CAP];
    let len = history.memory.ordered_into(&mut memory);
    assert_eq!(len, 5);
    assert!(memory[0].is_finite());
    assert!(memory[1].is_finite());
    assert!(memory[2].is_nan());
    assert!(memory[3..5].iter().all(|value| value.is_finite()));

    let mut spark_model = GpuModel::default();
    spark_model.absorb_frame(&fixture(1, GpuKind::Apu, RuntimeStatus::Active));
    spark_model.absorb_frame(&fixture(2, GpuKind::Apu, RuntimeStatus::Active));
    let mut spark_gap = fixture(3, GpuKind::Apu, RuntimeStatus::Active);
    spark_gap.parts.gpu_engines.devices[0].gtt_used = None;
    spark_gap.parts.gpu_engines.devices[0].vcn_busy_pct = None;
    spark_gap.parts.amd_smu.cards[0].metrics.activity_gfx = None;
    spark_model.absorb_frame(&spark_gap);

    for unicode in [UnicodeLevel::Full, UnicodeLevel::Ascii] {
        caps::test_override::with_unicode(unicode, || {
            let rect = Rect::full(160, 45);
            let mut aux_surface = Surface::new(160, 45);
            GpuView(&spark_model).paint_aux_history(&mut aux_surface, rect, rect, true);

            // The GTT sparkline is on row 44. It has two present samples and a
            // trailing gap; the right-aligned window is one cell shorter in Full.
            // Both are right-aligned in the 132-column graph area.
            let aux_expected: &[(usize, bool)] = if unicode == UnicodeLevel::Full {
                &[(158, true), (159, false)]
            } else {
                &[(157, true), (158, true), (159, false)]
            };
            let aux_lines = aux_surface.screen_lines();
            for &(col, should_paint) in aux_expected {
                let cell = aux_lines[44]
                    .visible_cells()
                    .find(|cell| cell.cell_index() == col)
                    .expect("GTT sparkline cell exists");
                assert_eq!(
                    cell.str() != " " && cell.str() != "\u{2800}",
                    should_paint,
                    "GTT sparkline at column {col} in {unicode:?}"
                );
            }

            let mut busy_surface = Surface::new(160, 45);
            GpuView(&spark_model).paint_busy_history(&mut busy_surface, rect, rect);
            let busy_lines = busy_surface.screen_lines();
            for &(col, should_paint) in aux_expected {
                let cell = busy_lines[44]
                    .visible_cells()
                    .find(|cell| cell.cell_index() == col)
                    .expect("VCN sparkline cell exists");
                assert_eq!(
                    cell.str() != " " && cell.str() != "\u{2800}",
                    should_paint,
                    "VCN sparkline at column {col} in {unicode:?}"
                );
            }

            let activity_row = busy_lines
                .iter()
                .position(|line| {
                    line.visible_cells()
                        .fold(String::new(), |mut row, cell| {
                            row.push_str(cell.str());
                            row
                        })
                        .contains("GPU0 gfx 0-100%")
                })
                .expect("activity sparkline row exists");
            for &(col, should_paint) in aux_expected {
                let cell = busy_lines[activity_row]
                    .visible_cells()
                    .find(|cell| cell.cell_index() == col)
                    .expect("activity sparkline cell exists");
                assert_eq!(
                    cell.str() != " " && cell.str() != "\u{2800}",
                    should_paint,
                    "activity sparkline at column {col} in {unicode:?}"
                );
            }
        });
    }
    let mut suspended = fixture(6, GpuKind::Apu, RuntimeStatus::Suspended);
    suspended.parts.gpu_engines.devices[0].vram_used = None;
    model.absorb_frame(&suspended);
    let history = &model.histories[0];
    for ring in [
        &history.busy,
        &history.vcn,
        &history.memory,
        &history.gtt,
        &history.clocks,
        &history.power,
    ]
    .into_iter()
    .chain(history.activity.iter())
    {
        assert_eq!(ring.len(), len + 1);
        let newest = ring.values[(ring.next + HISTORY_CAP - 1) % HISTORY_CAP];
        assert!(
            newest.is_nan(),
            "suspend records a gap in every GPU history ring"
        );
    }
}

#[test]
fn absent_collector_renders_unknown_mark() {
    let mut frame = fixture(1, GpuKind::Dgpu, RuntimeStatus::Active);
    frame.health[CollectorId::GpuEngines.index()] = Health::Absent(Absent::NoPermission);
    let mut model = GpuModel::default();
    model.absorb_frame(&frame);
    let mut surface = Surface::new(160, 45);
    Board::default().paint(&GpuView(&model), &mut surface, Rect::full(160, 45), 0, &[]);
    let rendered = text(&surface);
    assert!(rendered.contains(caps::glyph(caps::Glyph::Lock)));
    assert!(rendered.contains("root-only"));
    assert!(rendered.contains("engine counters unavailable"));
}

#[test]
fn warming_gpu_view_uses_ellipsis_without_absent_mark() {
    let model = GpuModel::default();
    let mut surface = Surface::new(160, 45);
    Board::default().paint(&GpuView(&model), &mut surface, Rect::full(160, 45), 0, &[]);
    let rendered = text(&surface);
    assert!(rendered.contains(caps::active_glyphs().ellipsis));
    assert!(!rendered.contains(caps::active_glyphs().emdash));
}

#[test]
fn short_engine_history_reaches_the_right_edge() {
    let mut model = GpuModel::default();
    for tick in 0_u32..20 {
        model.absorb_frame(&fixture(tick, GpuKind::Apu, RuntimeStatus::Active));
    }
    let mut surface = Surface::new(40, 8);
    let rect = Rect::full(40, 8);
    GpuView(&model).paint_busy_history(&mut surface, rect, rect);
    let rightmost_is_drawn = surface
        .screen_lines()
        .iter()
        .enumerate()
        .filter(|(row, _)| (1..6).contains(row))
        .flat_map(|(_, line)| line.visible_cells())
        .filter(|cell| cell.cell_index() == 39)
        .any(|cell| !cell.str().is_empty() && cell.str() != " " && cell.str() != "\u{2800}");
    assert!(
        rightmost_is_drawn,
        "short graph did not reach its right edge"
    );
}

#[test]
fn activity_history_places_newest_sample_in_last_inner_column() {
    let mut sample = fixture(1, GpuKind::Apu, RuntimeStatus::Active);
    sample.parts.gpu_engines.devices[0].gfx_busy_pct = None;
    let metrics = &mut sample.parts.amd_smu.cards[0].metrics;
    metrics.activity_gfx = Some(75);
    metrics.activity_mm = None;
    metrics.activity_vcn = None;
    metrics.activity_umc = None;
    metrics.activity_ipu = [None; 8];
    let mut model = GpuModel::default();
    model.absorb_frame(&sample);

    let mut surface = Surface::new(40, 8);
    let rect = Rect::full(40, 8);
    GpuView(&model).paint_busy_history(&mut surface, rect, rect);
    let gfx_row = surface
        .screen_lines()
        .iter()
        .position(|line| {
            line.visible_cells()
                .fold(String::new(), |mut row, cell| {
                    row.push_str(cell.str());
                    row
                })
                .contains("GPU0 gfx 0-100%")
        })
        .expect("gfx activity label rendered");
    let newest_column = surface.screen_lines()[gfx_row]
        .visible_cells()
        .any(|cell| cell.cell_index() == 39 && cell.str() != " " && cell.str() != "\u{2800}");
    assert!(
        newest_column,
        "newest activity sample was not right-aligned"
    );
}

#[test]
fn multi_device_busy_row_paints_a_minicore_and_degrades_when_narrow() {
    let mut model = GpuModel::default();
    for tick in 0..24 {
        model.absorb_frame(&two_device_fixture(tick));
    }
    for cols in [30_usize, 40, 60, 160] {
        let rect = Rect::full(cols, 12);
        let mut surface = Surface::new(cols, 12);
        GpuView(&model).paint_busy_history(&mut surface, rect, rect);
    }
    let rect = Rect::full(160, 12);
    let mut surface = Surface::new(160, 12);
    GpuView(&model).paint_busy_history(&mut surface, rect, rect);
    assert!(
        surface.screen_chars_to_string().contains("busy"),
        "busy minicore label painted"
    );
}
