use super::CpuModel;
use crate::{
    caps::{self, Glyph},
    chrome::S,
    compositor::Rect,
    monitor::{
        kit::{
            emit::Emitter,
            grid::{CellGrid, CellStyle},
            meter::{Meter, MeterSpec},
            panel,
        },
        layout::PanelId,
    },
    seg::{StyleTok, Tok},
};
use std::{cell::RefCell, fmt::Write as _};
use termwiz::surface::Surface;
use thegn_core::{numfmt::NumFmt, theme::RampId};
use thegn_metrics::collect::{
    health::{Absent, Health},
    model::{
        cpu_freq::CpuFreqPart, cpu_policy::CoreClass, cpu_sched::CpuSchedPart,
        cpu_stat::CpuStatPart,
    },
};

const USAGE: PanelId = PanelId("cpu.usage");
const CORES: PanelId = PanelId("cpu.cores");
const FREQ: PanelId = PanelId("cpu.freq");
const LOAD: PanelId = PanelId("cpu.load");
const IRQ: PanelId = PanelId("cpu.irq");
const SCHED: PanelId = PanelId("cpu.sched");
const IDLE: PanelId = PanelId("cpu.idle");
const CORE: PanelId = PanelId("cpu.core");

#[derive(Default)]
struct CpuPaintScratch {
    grid: CellGrid,
    aux_grid: CellGrid,
    text: String,
    label: String,
    emitter: Emitter,
    io: Vec<f32>,
    steal: Vec<f32>,
    freq: Vec<f32>,
    heat_rows: Vec<Vec<f32>>,
    heat_out: crate::monitor::graphs::GraphOut,
    history: Vec<f32>,
    aligned_history: Vec<f32>,
}

thread_local! {
    static PAINT_SCRATCH: RefCell<CpuPaintScratch> = RefCell::new(CpuPaintScratch::default());
}

#[cfg(test)]
pub(super) fn paint(model: &CpuModel, surface: &mut Surface, id: PanelId, rect: Rect) {
    paint_view(model, None, surface, id, rect);
}

pub(super) fn paint_view(
    model: &CpuModel,
    cursor: Option<usize>,
    surface: &mut Surface,
    id: PanelId,
    rect: Rect,
) {
    PAINT_SCRATCH.with(|scratch| {
        let scratch = &mut *scratch.borrow_mut();
        scratch.grid.resize(rect.cols, rect.rows);
        scratch.grid.clear();
        match id {
            USAGE => paint_heat_panel(
                rect,
                "CPU usage",
                &model.cpu_stat,
                model.cpu_stat_health,
                true,
                scratch,
            ),
            CORES => paint_cores(&mut scratch.grid, rect, model, cursor, &mut scratch.label),
            FREQ => paint_freq(
                &mut scratch.grid,
                rect,
                &model.cpu_freq,
                model.cpu_freq_health,
            ),
            LOAD => paint_load(
                &mut scratch.grid,
                rect,
                model,
                &mut scratch.aux_grid,
                &mut scratch.text,
            ),
            IRQ => irq::paint_irq(
                &mut scratch.grid,
                rect,
                &model.cpu_irq,
                model.cpu_irq_health,
            ),
            SCHED => paint_sched(
                &mut scratch.grid,
                rect,
                &model.cpu_sched,
                model.sched_health,
                &mut scratch.text,
            ),
            IDLE => paint_idle(&mut scratch.grid, rect, model, &mut scratch.text),
            CORE => paint_core_detail(
                &mut scratch.grid,
                rect,
                model,
                cursor,
                &mut scratch.label,
                &mut scratch.text,
                &mut scratch.history,
            ),
            _ => return,
        }
        scratch.emitter.emit(
            &scratch.grid,
            Rect::full(rect.cols, rect.rows),
            surface,
            rect.x,
            rect.y,
        );
        if id == USAGE && rect.rows > 5 && rect.cols > 2 {
            let graph_rect = Rect {
                x: rect.x + 1,
                y: rect.y + 2,
                cols: rect.cols.saturating_sub(2),
                rows: rect.rows.saturating_sub(5),
            };
            if model.cpu_history.is_empty() {
                scratch
                    .aux_grid
                    .resize(graph_rect.cols, graph_rect.rows.min(1));
                scratch.aux_grid.clear();
                scratch
                    .aux_grid
                    .view(Rect::full(graph_rect.cols, graph_rect.rows.min(1)))
                    .put_str(0, 0, mark(Health::Warming), CellStyle::default());
                scratch.emitter.emit(
                    &scratch.aux_grid,
                    Rect::full(graph_rect.cols, graph_rect.rows.min(1)),
                    surface,
                    graph_rect.x,
                    graph_rect.y,
                );
            } else {
                crate::monitor::graphs::paint_history_graph(
                    &model.cpu_history,
                    thegn_core::theme::RampId::Util,
                    Rect {
                        rows: graph_rect.rows.saturating_sub(2),
                        ..graph_rect
                    },
                    surface,
                );
            }
            model.iowait_history.copy_ordered_into(&mut scratch.io);
            model.steal_history.copy_ordered_into(&mut scratch.steal);
            for (values, offset) in [
                (&scratch.io, graph_rect.rows.saturating_sub(2)),
                (&scratch.steal, graph_rect.rows.saturating_sub(1)),
            ] {
                if !values.is_empty() && graph_rect.rows >= 2 {
                    let name = if offset == graph_rect.rows.saturating_sub(2) {
                        "io"
                    } else {
                        "st"
                    };
                    let pct = values
                        .iter()
                        .rev()
                        .find(|v| v.is_finite())
                        .map_or(0.0, |v| f64::from(*v) * 100.0);
                    crate::monitor::graphs::paint_minicore_row(
                        name,
                        values,
                        pct,
                        RampId::Util,
                        Rect {
                            x: graph_rect.x,
                            y: graph_rect.y + offset,
                            cols: graph_rect.cols,
                            rows: 1,
                        },
                        surface,
                    );
                }
            }
        }
        if id == CORES && rect.rows > 2 && rect.cols > 24 {
            paint_core_heatmap(model, cursor, rect, surface, scratch);
        }
        if id == CORE {
            paint_core_history(
                rect,
                surface,
                &scratch.history,
                &mut scratch.aligned_history,
            );
        }
        if id == FREQ && rect.rows > 5 {
            paint_frequency_history(model, rect, surface, scratch);
        }
        if id == LOAD && rect.rows > 5 && rect.cols > 2 && !model.load_history.is_empty() {
            crate::monitor::graphs::paint_history_graph(
                &model.load_history,
                RampId::Util,
                Rect {
                    x: rect.x + 1,
                    y: rect.y + 4,
                    cols: rect.cols.saturating_sub(2),
                    rows: rect.rows.saturating_sub(5),
                },
                surface,
            );
        }
    });
}

fn paint_frequency_history(
    model: &CpuModel,
    rect: Rect,
    surface: &mut Surface,
    scratch: &mut CpuPaintScratch,
) {
    let visible = rect.rows.saturating_sub(3) / 2;
    for (index, policy) in model.cpu_freq.policies.iter().take(visible).enumerate() {
        let y = rect.y + 3 + index * 2;
        if y >= rect.y + rect.rows || rect.cols == 0 {
            break;
        }
        let Some(history) = model
            .frequency_history
            .iter()
            .find(|history| history.policy == policy.policy)
        else {
            continue;
        };
        history.samples.copy_ordered_into(&mut scratch.freq);
        crate::monitor::graphs::paint_sparkline(
            &scratch.freq,
            rect.cols.saturating_sub(2),
            RampId::Util,
            Rect {
                x: rect.x + 1,
                y,
                cols: rect.cols.saturating_sub(2),
                rows: 1,
            },
            surface,
        );
    }
}

pub(super) fn paint_cores(
    grid: &mut CellGrid,
    rect: Rect,
    model: &CpuModel,
    cursor: Option<usize>,
    label: &mut String,
) {
    let mut body = panel::panel(grid, Rect::full(rect.cols, rect.rows), "Cores (L3)", None);
    let area = body.rect();
    if area.cols == 0 || area.rows == 0 {
        return;
    }
    if model.cpu_stat.cores.is_empty() {
        body.put_str(0, 0, mark(model.cpu_stat_health), CellStyle::default());
        return;
    }
    let per_row = if crate::monitor::graphs::table().braille {
        2
    } else {
        1
    };
    let labels = model.cpu_stat.cores.len().div_ceil(per_row).min(area.rows);
    let selected = cursor.map(|value| value.min(model.cpu_stat.cores.len() - 1));
    let selected_row = selected.map(|value| value / per_row).unwrap_or(0);
    let first_row = if cursor.is_some() {
        selected_row.saturating_sub(labels.saturating_sub(1))
    } else {
        0
    };
    for row in 0..labels {
        let first = (first_row + row) * per_row;
        label.clear();
        core_label(model, first, label);
        let first_width = label.chars().count();
        body.put_str(
            0,
            row,
            label,
            if selected == Some(first) {
                selected_style()
            } else {
                CellStyle::default()
            },
        );
        if per_row == 2 && model.cpu_stat.cores.get(first + 1).is_some() {
            body.put_str(first_width, row, " / ", CellStyle::default());
            label.clear();
            core_label(model, first + 1, label);
            body.put_str(
                first_width + 3,
                row,
                label,
                if selected == Some(first + 1) {
                    selected_style()
                } else {
                    CellStyle::default()
                },
            );
        }
    }
}

fn selected_style() -> CellStyle {
    CellStyle {
        fg: StyleTok::from_tok(Tok::Slot(S::Text)).unwrap_or(StyleTok::INHERIT),
        bg: StyleTok::from_tok(Tok::Series(thegn_core::theme::SeriesRole::Selected))
            .unwrap_or(StyleTok::INHERIT),
        ..CellStyle::default()
    }
}

fn core_label(model: &CpuModel, index: usize, out: &mut String) {
    let Some(core) = model.cpu_stat.cores.get(index) else {
        out.push_str(mark(model.cpu_stat_health));
        return;
    };
    let kind = if matches!(model.topology_health, Health::Absent(_)) {
        ""
    } else {
        model
            .topology
            .cpus
            .iter()
            .find(|cpu| cpu.id == core.id)
            .map(|cpu| match cpu.core_type {
                thegn_metrics::collect::policy::cpu_topology::CoreType::Performance => "P",
                thegn_metrics::collect::policy::cpu_topology::CoreType::Efficiency => "E",
                thegn_metrics::collect::policy::cpu_topology::CoreType::Uniform => "",
            })
            .unwrap_or("")
    };
    let group = if matches!(model.topology_health, Health::Absent(_)) {
        None
    } else {
        model
            .topology
            .l3_groups
            .iter()
            .position(|group| group.contains(&core.id))
    };
    write!(out, "{:>2}", core.id).expect("write to String");
    if !kind.is_empty() {
        write!(out, " {kind}").expect("write to String");
    }
    if let Some(group) = group {
        write!(out, " L3{group}").expect("write to String");
    }
}

fn paint_core_heatmap(
    model: &CpuModel,
    cursor: Option<usize>,
    rect: Rect,
    surface: &mut Surface,
    scratch: &mut CpuPaintScratch,
) {
    if model.core_busy_history.is_empty() {
        return;
    }
    let labels_width = 27.min(rect.cols.saturating_sub(2));
    let graph_rect = Rect {
        x: rect.x + labels_width,
        y: rect.y + 1,
        cols: rect.cols.saturating_sub(labels_width + 1),
        rows: rect.rows.saturating_sub(2),
    };
    if graph_rect.cols == 0 || graph_rect.rows == 0 {
        return;
    }
    let mut rows = [&[][..]; super::CORE_HISTORY_LIMIT];
    let count = model.core_busy_history.len().min(rows.len());
    if scratch.heat_rows.len() < count {
        scratch.heat_rows.resize_with(count, Vec::new);
    }
    let per_row = if crate::monitor::graphs::table().braille {
        2
    } else {
        1
    };
    let label_rows = model
        .cpu_stat
        .cores
        .len()
        .div_ceil(per_row)
        .min(graph_rect.rows);
    let selected_row = cursor
        .map(|value| value.min(model.cpu_stat.cores.len().saturating_sub(1)) / per_row)
        .unwrap_or(0);
    let first_row = if cursor.is_some() {
        selected_row.saturating_sub(label_rows.saturating_sub(1))
    } else {
        0
    };
    // `first_row` counts label rows; each holds `per_row` cores, so the
    // heatmap must skip the same number of cores the labels do. Only the
    // freshly copied rows are painted: the scratch rows past them still hold
    // a previous paint's samples.
    let skip = first_row.saturating_mul(per_row).min(count);
    let shown = count - skip;
    for (history, row) in model
        .core_busy_history
        .iter()
        .skip(skip)
        .zip(&mut scratch.heat_rows[..shown])
    {
        history.copy_ordered_into(row);
    }
    for (row, samples) in rows.iter_mut().zip(&scratch.heat_rows[..shown]) {
        *row = &samples[samples.len().saturating_sub(graph_rect.cols)..];
    }
    crate::monitor::graphs::with_palette(|palette| {
        crate::monitor::graphs::paint_heatmap(
            &mut scratch.heat_out,
            &rows[..shown],
            RampId::Util,
            palette,
        );
    });
    for (row, line) in scratch
        .heat_out
        .lines
        .iter()
        .take(graph_rect.rows)
        .enumerate()
    {
        crate::seg::draw_line(
            surface,
            graph_rect.x,
            graph_rect.y + row,
            graph_rect.cols,
            line,
            Tok::Slot(S::Panel),
        );
    }
}

fn paint_idle(grid: &mut CellGrid, rect: Rect, model: &CpuModel, text: &mut String) {
    let mut body = panel::panel(
        grid,
        Rect::full(rect.cols, rect.rows),
        "C states residency",
        None,
    );
    let area = body.rect();
    if area.cols == 0 || area.rows == 0 {
        return;
    }
    if model.idle.cores.is_empty() {
        body.put_str(0, 0, mark(model.idle_health), CellStyle::default());
        return;
    }
    for (row, core) in model.idle.cores.iter().take(area.rows).enumerate() {
        text.clear();
        write!(text, "{:>2} C0 ", core.cpu).expect("write to String");
        if let Some(value) = core.c0_pct {
            write!(text, "{value:.0}%").expect("write to String");
        } else {
            text.push_str(mark(model.idle_health));
        }
        text.push_str("  ");
        for (index, state) in core.states.iter().enumerate() {
            if index > 0 {
                text.push_str("  ");
            }
            text.push_str(state.name.as_deref().unwrap_or("C?"));
            text.push(' ');
            if let Some(pct) = state.residency_pct {
                write!(text, "{pct:.0}%").expect("write to String");
            } else {
                text.push_str(mark(model.idle_health));
            }
        }
        body.put_str(0, row, text, CellStyle::default());
        let start_x = text.chars().count().min(area.cols);
        let width = area.cols.saturating_sub(start_x);
        if width == 0 {
            continue;
        }
        let mut cumulative = 0.0_f32;
        let segments = core
            .c0_pct
            .into_iter()
            .chain(core.states.iter().filter_map(|state| state.residency_pct));
        for (index, value) in segments.enumerate() {
            let value = value.max(0.0);
            let from = ((cumulative / 100.0) * width as f32).round() as usize;
            cumulative = (cumulative + value).min(100.0);
            let to = ((cumulative / 100.0) * width as f32).round() as usize;
            let segment_width = to.saturating_sub(from);
            if segment_width == 0 {
                continue;
            }
            let (filled, _) = caps::bar_track(1.0, segment_width);
            body.put_str(
                start_x + from,
                row,
                &filled,
                CellStyle {
                    fg: style(Tok::Ramp(RampId::Util, (index % 8) as u8)),
                    ..CellStyle::default()
                },
            );
        }
    }
}

fn paint_core_detail(
    grid: &mut CellGrid,
    rect: Rect,
    model: &CpuModel,
    cursor: Option<usize>,
    title: &mut String,
    text: &mut String,
    history: &mut Vec<f32>,
) {
    let selected = cursor
        .unwrap_or(0)
        .min(model.cpu_stat.cores.len().saturating_sub(1));
    // `history` is thread-local scratch that `paint_core_history` draws after
    // this returns; clear it first so an early return never repaints a
    // previous model's samples.
    history.clear();
    title.clear();
    if let Some(core) = model.cpu_stat.cores.get(selected) {
        write!(title, "Core {} busy %", core.id).expect("write CPU core title");
    } else {
        title.push_str("Core");
    }
    let mut body = panel::panel(grid, Rect::full(rect.cols, rect.rows), title, None);
    let area = body.rect();
    if area.cols == 0 || area.rows == 0 {
        return;
    }
    let Some(core) = model.cpu_stat.cores.get(selected) else {
        body.put_str(0, 0, mark(model.cpu_stat_health), CellStyle::default());
        return;
    };
    let graph_rows = area.rows.min(6);
    if let Some(ring) = model.core_busy_history.get(selected) {
        ring.copy_ordered_into(history);
        for value in history.iter_mut() {
            if value.is_finite() {
                *value = value.clamp(0.0, 1.0);
            }
        }
    } else {
        history.clear();
    }
    if history.is_empty() || !history.iter().any(|value| value.is_finite()) {
        body.put_str(0, 0, mark(model.cpu_stat_health), CellStyle::default());
    }

    let mut row = graph_rows;
    if row < area.rows {
        text.clear();
        text.push_str("user/sys/irq/io/steal ");
        if let Some(share) = core.share {
            write!(
                text,
                "{:.1}/{:.1}/{:.1}/{:.1}/{:.1}%",
                f32::from(share.user.saturating_add(share.nice)) / 10.0,
                f32::from(share.system) / 10.0,
                f32::from(share.irq.saturating_add(share.softirq)) / 10.0,
                f32::from(share.iowait) / 10.0,
                f32::from(share.steal) / 10.0,
            )
            .expect("write CPU core mode split");
        } else {
            text.push_str(mark(model.cpu_stat_health));
        }
        body.put_str(0, row, text, CellStyle::default());
        row += 1;
    }
    if row < area.rows {
        if let Some(share) = core.share {
            let modes = [
                share.user.saturating_add(share.nice),
                share.system,
                share.irq.saturating_add(share.softirq),
                share.iowait,
                share.steal,
            ];
            let mut cumulative = 0_usize;
            for (index, value) in modes.into_iter().enumerate() {
                let left = cumulative * area.cols / 1000;
                cumulative = cumulative.saturating_add(usize::from(value)).min(1000);
                let right = cumulative * area.cols / 1000;
                for x in left..right {
                    body.put(
                        x,
                        row,
                        CellStyle {
                            ch: caps::raster_table().hbar8[7],
                            fg: style(Tok::Series(match index {
                                0 => thegn_core::theme::SeriesRole::CpuUser,
                                1 => thegn_core::theme::SeriesRole::CpuSys,
                                2 => thegn_core::theme::SeriesRole::CpuIrq,
                                3 => thegn_core::theme::SeriesRole::CpuIowait,
                                _ => thegn_core::theme::SeriesRole::CpuSteal,
                            })),
                            ..CellStyle::default()
                        },
                    );
                }
            }
        }
        row += 1;
    }
    if row < area.rows {
        text.clear();
        text.push_str("freq cur/min/max/hw ");
        if let Some(policy) = model
            .cpu_freq
            .policies
            .iter()
            .find(|policy| policy.cpus.contains(u32::from(core.id)))
        {
            write_frequency(text, policy.cur_khz, model.cpu_freq_health);
            text.push('/');
            write_frequency(text, policy.scaling_min_khz, model.cpu_freq_health);
            text.push('/');
            write_frequency(text, policy.scaling_max_khz, model.cpu_freq_health);
            text.push('/');
            write_frequency(text, policy.hw_max_khz, model.cpu_freq_health);
        } else {
            text.push_str(mark(model.cpu_freq_health));
        }
        body.put_str(0, row, text, CellStyle::default());
        row += 1;
    }
    if row < area.rows {
        text.clear();
        text.push_str("C states ");
        if let Some(idle) = model.idle.cores.iter().find(|idle| idle.cpu == core.id) {
            if idle.states.is_empty() {
                text.push_str(mark(model.idle_health));
            }
            for (index, state) in idle.states.iter().enumerate() {
                if index > 0 {
                    text.push(' ');
                }
                text.push_str(state.name.as_deref().unwrap_or("C?"));
                text.push(' ');
                if let Some(residency) = state.residency_pct {
                    write!(text, "{residency:.0}%").expect("write C-state residency");
                } else {
                    text.push_str(mark(model.idle_health));
                }
            }
        } else {
            text.push_str(mark(model.idle_health));
        }
        body.put_str(0, row, text, CellStyle::default());
        row += 1;
    }
    if row < area.rows {
        text.clear();
        if let Some(topology) = model.topology.cpus.iter().find(|entry| entry.id == core.id) {
            let kind = match topology.core_type {
                thegn_metrics::collect::policy::cpu_topology::CoreType::Performance => "P",
                thegn_metrics::collect::policy::cpu_topology::CoreType::Efficiency => "E",
                thegn_metrics::collect::policy::cpu_topology::CoreType::Uniform => "uniform",
            };
            write!(text, "topology {kind} pkg/die/core ").expect("write CPU topology");
            write_option(text, topology.package, model.topology_health);
            text.push('/');
            write_option(text, topology.die, model.topology_health);
            text.push('/');
            write_option(text, topology.core, model.topology_health);
            text.push_str(" SMT ");
            for (index, sibling) in topology.siblings.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                write!(text, "{sibling}").expect("write SMT sibling");
            }
        } else {
            text.push_str("topology ");
            text.push_str(mark(model.topology_health));
        }
        body.put_str(0, row, text, CellStyle::default());
    }
}

fn paint_core_history(
    rect: Rect,
    surface: &mut Surface,
    history: &[f32],
    aligned_history: &mut Vec<f32>,
) {
    if history.is_empty() || rect.cols <= 2 || rect.rows <= 2 {
        return;
    }
    let area = Rect {
        x: rect.x + 1,
        y: rect.y + 1,
        cols: rect.cols.saturating_sub(2),
        rows: rect.rows.saturating_sub(2).min(6),
    };
    let braille = crate::monitor::graphs::table().braille;
    let graph_area = crate::monitor::kit::history_rect::graph_rect(area, history.len(), braille);
    let samples_per_cell = if braille { 2 } else { 1 };
    let visible_start = history
        .len()
        .saturating_sub(graph_area.cols * samples_per_cell);
    let left = graph_area.x;
    let mut start = visible_start;
    while start < history.len() {
        while start < history.len() && !history[start].is_finite() {
            start += 1;
        }
        let run_start = start;
        while start < history.len() && history[start].is_finite() {
            start += 1;
        }
        if run_start == start {
            continue;
        }
        let aligned_start = if braille {
            visible_start + (run_start - visible_start) / 2 * 2
        } else {
            run_start
        };
        let samples = if aligned_start < run_start {
            aligned_history.clear();
            aligned_history.push(f32::NAN);
            aligned_history.extend_from_slice(&history[run_start..start]);
            aligned_history.as_slice()
        } else {
            &history[run_start..start]
        };
        let x = left + (aligned_start - visible_start) / samples_per_cell;
        let end_x = left + (start - visible_start).div_ceil(samples_per_cell);
        crate::monitor::graphs::paint_history_graph(
            samples,
            RampId::Util,
            Rect {
                x,
                cols: end_x
                    .saturating_sub(x)
                    .min(graph_area.x + graph_area.cols - x),
                ..graph_area
            },
            surface,
        );
    }
}

fn write_frequency(text: &mut String, khz: Option<u64>, health: Health) {
    if let Some(khz) = khz {
        write!(text, "{}MHz", khz / 1000).expect("write CPU frequency");
    } else {
        text.push_str(mark(health));
    }
}

fn write_option(text: &mut String, value: Option<u16>, health: Health) {
    if let Some(value) = value {
        write!(text, "{value}").expect("write CPU topology id");
    } else {
        text.push_str(mark(health));
    }
}

fn style(tok: Tok) -> StyleTok {
    StyleTok::from_tok(tok).unwrap_or(StyleTok::INHERIT)
}

fn paint_heat_panel(
    rect: Rect,
    title: &str,
    part: &CpuStatPart,
    health: Health,
    total: bool,
    scratch: &mut CpuPaintScratch,
) {
    let CpuPaintScratch {
        grid,
        aux_grid: gauge,
        text: modes,
        ..
    } = scratch;
    let mut body = panel::panel(grid, Rect::full(rect.cols, rect.rows), title, None);
    let area = body.rect();
    if area.cols == 0 || area.rows == 0 {
        return;
    }
    let rows = &part.cores;
    if !total {
        let core_count = rows.len().min(area.cols);
        if core_count == 0 {
            body.put_str(0, 0, mark(health), CellStyle::default());
            return;
        }
        for (index, core) in rows.iter().take(core_count).enumerate() {
            let left = index * area.cols / core_count;
            let right = (index + 1) * area.cols / core_count;
            let busy = core.share.map(|share| share.busy);
            let level = busy.map(|value| value.min(1000));
            let missing = if core.online {
                health
            } else {
                Health::Absent(Absent::NoHardware)
            };
            modes.clear();
            write!(modes, "{}", core.id).expect("writing CPU core id to String");
            if area.rows > 0 {
                body.put_str(
                    left,
                    0,
                    modes.as_str(),
                    CellStyle {
                        fg: style(Tok::Slot(S::Text)),
                        ..CellStyle::default()
                    },
                );
            }
            let Some(level) = level else {
                body.put_str(
                    left,
                    area.rows.saturating_sub(1),
                    mark(missing),
                    CellStyle::default(),
                );
                continue;
            };
            let height = area.rows.saturating_sub(1);
            let scaled = height.saturating_mul(usize::from(level));
            let filled = scaled / 1000;
            let partial = (scaled % 1000).saturating_mul(7) / 1000;
            let color = style(Tok::Heat((usize::from(level) / 200).min(4) as u8));
            for offset in 0..height {
                let y = area.rows - 1 - offset;
                let glyph = if offset < filled {
                    Some(caps::raster_table().hbar8[7])
                } else if offset == filled && partial > 0 {
                    Some(caps::raster_table().hbar8[partial - 1])
                } else {
                    None
                };
                if let Some(glyph) = glyph {
                    for x in left..right {
                        body.put(
                            x,
                            y,
                            CellStyle {
                                ch: glyph,
                                fg: color,
                                ..CellStyle::default()
                            },
                        );
                    }
                }
            }
        }
        return;
    }
    let y = 0;
    let label = "total";
    body.put_str(0, y, label, CellStyle::default());
    if let Some(share) = part.total {
        let value = f32::from(share.busy) / 1000.0;
        modes.clear();
        write!(
            modes,
            "busy {:>2}% u{:>2} s{:>2} io{:>2} irq{:>2} st{:>2}",
            (value * 100.0).round() as u8,
            share.user / 10,
            share.system / 10,
            share.iowait / 10,
            (share.irq + share.softirq) / 10,
            share.steal / 10
        )
        .expect("writing CPU mode labels to String");
        let width = area.cols.saturating_sub(7).saturating_sub(modes.len());
        gauge.resize(width, 1);
        gauge.clear();
        Meter::default().paint(
            gauge,
            Rect::full(width, 1),
            MeterSpec {
                value,
                warn: 0.7,
                crit: 0.9,
                ramp: RampId::Util,
                label: false,
                fmt: NumFmt::default(),
            },
        );
        for x in 0..width {
            if let Some(cell) = gauge.get(x, 0) {
                body.put(7 + x, y, cell);
            }
        }
        body.put_str(
            area.cols.saturating_sub(modes.len()),
            y,
            modes,
            CellStyle::default(),
        );
    } else {
        body.put_str(7.min(area.cols), y, mark(health), CellStyle::default());
    }
}

fn mark(health: Health) -> &'static str {
    match health {
        Health::Absent(Absent::NoPermission) => caps::glyph(Glyph::Lock),
        Health::Absent(_) | Health::Failing { .. } | Health::Ok => caps::active_glyphs().emdash,
        Health::Warming => caps::active_glyphs().ellipsis,
    }
}

/// Hybrid core-class tag with its leading space, empty for `Unknown` so a
/// homogeneous policy renders exactly as it did before the classifier.
fn core_class_tag(class: CoreClass) -> &'static str {
    match class {
        CoreClass::Performance => " perf",
        CoreClass::Efficiency => " eff",
        CoreClass::Unknown => "",
    }
}

pub(super) fn paint_freq(grid: &mut CellGrid, rect: Rect, part: &CpuFreqPart, health: Health) {
    let mut body = panel::panel(grid, Rect::full(rect.cols, rect.rows), "Frequency", None);
    let area = body.rect();
    if area.cols == 0 || area.rows == 0 {
        return;
    }
    let missing = health;
    let profile = part
        .power
        .platform_profile
        .as_ref()
        .map(|token| token.as_str())
        .unwrap_or(mark(missing));
    let mut profile_line = format!("profile {profile}");
    let (perf, eff) = part.core_class_counts();
    if perf > 0 && eff > 0 {
        let class_mhz = |class| {
            part.class_mean_cur_mhz(class)
                .map_or_else(|| mark(missing).to_owned(), |mhz| format!("{mhz}MHz"))
        };
        write!(
            profile_line,
            " hybrid {perf}P {} / {eff}E {}",
            class_mhz(CoreClass::Performance),
            class_mhz(CoreClass::Efficiency)
        )
        .expect("write to String");
    }
    if part.power.itmt == Some(true) {
        profile_line.push_str(" itmt");
    }
    body.put_str(0, 0, &profile_line, CellStyle::default());
    let count = part.policies.len().min(area.rows.saturating_sub(1) / 2);
    if count == 0 {
        body.put_str(
            0,
            1.min(area.rows.saturating_sub(1)),
            mark(health),
            CellStyle::default(),
        );
        return;
    }
    for (index, policy) in part.policies.iter().take(count).enumerate() {
        let row = index * 2;
        let min = policy.scaling_min_khz.or(policy.hw_min_khz);
        let max = policy.scaling_max_khz.or(policy.hw_max_khz);
        let current = policy.cur_khz;
        let mhz = current
            .map(|khz| format!("{}MHz", khz / 1000))
            .unwrap_or_else(|| mark(missing).to_owned());
        let governor = policy
            .governor
            .as_ref()
            .map(|token| token.as_str())
            .unwrap_or(mark(missing));
        let epp = policy
            .epp
            .as_ref()
            .map(|token| token.as_str())
            .unwrap_or(mark(missing));
        let minimum = min
            .map(|khz| khz / 1000)
            .map_or_else(|| mark(missing).to_owned(), |value| value.to_string());
        let maximum = max
            .map(|khz| khz / 1000)
            .map_or_else(|| mark(missing).to_owned(), |value| value.to_string());
        let label = format!(
            "P{}{} {mhz} {minimum}-{maximum}MHz {governor}/{epp}",
            policy.policy,
            core_class_tag(policy.core_class)
        );
        body.put_str(0, row + 1, &label, CellStyle::default());
        if let (Some(min), Some(max), Some(current)) = (min, max, current) {
            let range = max.saturating_sub(min).max(1);
            let value = (current.saturating_sub(min) as f32 / range as f32).clamp(0.0, 1.0);
            // Columns, not bytes: a missing governor/EPP renders a multi-byte
            // absent mark.
            let x = crate::seg::cells(&label).min(area.cols);
            let width = area.cols.saturating_sub(x);
            let (filled, track) = caps::bar_track(value, width);
            body.put_str(
                x,
                row + 1,
                &filled,
                CellStyle {
                    fg: style(Tok::Ramp(RampId::Util, (value * 7.0) as u8)),
                    ..CellStyle::default()
                },
            );
            body.put_str(
                x + filled.chars().count(),
                row + 1,
                &track,
                CellStyle {
                    fg: style(Tok::Slot(S::Dim)),
                    ..CellStyle::default()
                },
            );
        }
    }
}

fn paint_load(
    grid: &mut CellGrid,
    rect: Rect,
    model: &CpuModel,
    gauge: &mut CellGrid,
    text: &mut String,
) {
    let mut body = panel::panel(
        grid,
        Rect::full(rect.cols, rect.rows),
        "Load & pressure",
        None,
    );
    let area = body.rect();
    if area.cols == 0 || area.rows == 0 {
        return;
    }
    let load = model.loadavg.value.as_ref();
    text.clear();
    if let Some(load) = load {
        write!(
            text,
            "load {:.2} {:.2} {:.2}",
            f64::from(load.load1) / 100.0,
            f64::from(load.load5) / 100.0,
            f64::from(load.load15) / 100.0
        )
        .expect("write to String");
    } else {
        write!(text, "load {}", mark(model.loadavg_health)).expect("write to String");
    }
    body.put_str(0, 0, text, CellStyle::default());
    let running = model
        .cpu_stat
        .procs_running
        .or_else(|| model.loadavg.value.map(|value| value.running));
    text.clear();
    if let Some(running) = running {
        write!(text, "runnable {running}").expect("write to String");
    } else {
        write!(text, "runnable {}", mark(model.cpu_stat_health)).expect("write to String");
    }
    body.put_str(
        0,
        1.min(area.rows.saturating_sub(1)),
        text,
        CellStyle::default(),
    );
    text.clear();
    if let Some(centi_percent) = model.psi.cpu.some_stall_centi {
        write!(text, "CPU some {:.2}%", f64::from(centi_percent) / 100.0).expect("write to String");
    } else {
        write!(text, "CPU some {}", mark(model.psi_health)).expect("write to String");
    }
    let y = 2.min(area.rows.saturating_sub(1));
    body.put_str(0, y, text, CellStyle::default());
    if let Some(centi_percent) = model.psi.cpu.some_stall_centi {
        let x = text.len().min(area.cols);
        let width = area.cols.saturating_sub(x);
        if gauge.cols() != width || gauge.rows() != 1 {
            gauge.resize(width, 1);
        }
        gauge.clear();
        Meter::default().paint(
            gauge,
            Rect::full(width, 1),
            MeterSpec {
                value: (centi_percent as f32 / 10_000.0).clamp(0.0, 1.0),
                warn: 0.1,
                crit: 0.3,
                ramp: RampId::Util,
                label: false,
                fmt: NumFmt::default(),
            },
        );
        for x_offset in 0..width {
            if let Some(cell) = gauge.get(x_offset, 0) {
                body.put(x + x_offset, y, cell);
            }
        }
    }
}

mod irq;

fn paint_sched(
    grid: &mut CellGrid,
    rect: Rect,
    part: &CpuSchedPart,
    health: Health,
    text: &mut String,
) {
    let mut body = panel::panel(
        grid,
        Rect::full(rect.cols, rect.rows),
        "Run queue wait",
        None,
    );
    let area = body.rect();
    if area.cols == 0 || area.rows == 0 {
        return;
    }
    let visible = area.rows.min(part.cores.len());
    if visible == 0 {
        body.put_str(0, 0, mark(health), CellStyle::default());
        return;
    }
    for (row, core) in part.cores.iter().take(visible).enumerate() {
        text.clear();
        write!(text, "CPU{:02} ", core.id).expect("write to String");
        let missing = if core.online {
            health
        } else {
            Health::Absent(Absent::NoHardware)
        };
        if let Some(wait) = core.run_queue_wait_ms_per_s {
            write!(text, "{wait:.2} ms/s").expect("write to String");
        } else {
            text.push_str(mark(missing));
        }
        body.put_str(0, row, text, CellStyle::default());
        if let Some(wait) = core.run_queue_wait_ms_per_s {
            let max_wait = 100.0_f64;
            let x = text.len().min(area.cols);
            let width = area.cols.saturating_sub(x);
            let (filled, track) = caps::bar_track((wait / max_wait).clamp(0.0, 1.0) as f32, width);
            body.put_str(
                x,
                row,
                &filled,
                CellStyle {
                    fg: style(Tok::Ramp(RampId::Util, 3)),
                    ..CellStyle::default()
                },
            );
            body.put_str(
                x + filled.chars().count(),
                row,
                &track,
                CellStyle {
                    fg: style(Tok::Slot(S::Dim)),
                    ..CellStyle::default()
                },
            );
        }
    }
}

#[cfg(test)]
#[test]
fn consecutive_cpu_paints_reuse_the_style_cache() {
    let model = CpuModel::default();
    let mut surface = Surface::new(80, 20);
    crate::caps::test_override::with_color(thegn_core::termcaps::ColorDepth::Truecolor, || {
        paint(&model, &mut surface, USAGE, Rect::full(80, 20));
        let after_first = PAINT_SCRATCH.with(|scratch| scratch.borrow().emitter.rebuilds());
        paint(&model, &mut surface, USAGE, Rect::full(80, 20));
        let after_second = PAINT_SCRATCH.with(|scratch| scratch.borrow().emitter.rebuilds());
        assert_eq!(after_second, after_first);
    });
}

#[cfg(test)]
#[test]
fn paired_core_labels_keep_the_first_core_on_the_row() {
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Full, || {
        let mut model = CpuModel::default();
        model.cpu_stat.cores.extend([
            thegn_metrics::collect::model::cpu_stat::CoreSample {
                id: 0,
                online: true,
                ..Default::default()
            },
            thegn_metrics::collect::model::cpu_stat::CoreSample {
                id: 1,
                online: true,
                ..Default::default()
            },
        ]);
        let mut grid = CellGrid::new(40, 8);
        paint_cores(
            &mut grid,
            Rect::full(40, 8),
            &model,
            None,
            &mut String::new(),
        );
        let row: String = (1..8)
            .map(|x| grid.get(x, 1).expect("inner row cell").ch)
            .collect();
        assert_eq!(row, " 0 /  1");
    });
}
