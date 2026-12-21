//! The replay of a recorded GUI session: one recorded screen at the playback
//! position, and a scrub bar. Read-only; the keys are the overlay's.

use thegn_gfx::Rect;

use crate::surfaces::geom::Geom;
use crate::surfaces::replay::ReplayState;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, space};

/// The keys the footer names.
pub const HINT: &str =
    "space play/pause · ←/→ seek 5s · Home/End · +/- speed · e export as cast · Esc close";

/// The bar under the screen: how far along the recording the position is, in
/// `0.0..=1.0` (an empty recording is at its start).
pub fn progress(ms: u64, duration_ms: u64) -> f32 {
    if duration_ms == 0 {
        0.0
    } else {
        (ms as f32 / duration_ms as f32).clamp(0.0, 1.0)
    }
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, state: &ReplayState) {
    super::surface::frame(p, g, "Replay", Some(state.cast.name.as_str()), HINT);
    let roles = p.roles();
    let pad = p.sp(space::LG);
    let mono = p.style(Type::Mono);
    let caption = p.style(Type::Caption);
    let mono_h = p.line(Type::Mono);
    let caption_h = p.line(Type::Caption);
    let bar_h = p.sp(space::XS).max(2.0);
    let gap = p.sp(space::SM);
    let foot_h = caption_h + bar_h + 2.0 * gap;
    let x = g.body.x + pad;
    let w = (g.body.w - 2.0 * pad).max(0.0);
    let top = g.body.y + pad;
    let screen_h = (g.body.h - foot_h - pad).max(0.0);
    let rows = (screen_h / mono_h).floor().max(0.0) as usize;
    let at = state.shown_ms();
    match state.cast.frame_at(at) {
        Some(lines) => {
            for (i, line) in lines.iter().take(rows).enumerate() {
                p.text_fit(
                    line,
                    &mono,
                    x,
                    top + i as f32 * mono_h,
                    mono_h,
                    w,
                    roles.text,
                );
            }
            if lines.len() > rows && rows > 0 {
                // The recorded window is taller than this box: say so rather
                // than pass the top of it off as the whole.
                let note = format!("… {} more rows", lines.len() - rows);
                p.text_fit(
                    &note,
                    &caption,
                    x,
                    top + screen_h - caption_h,
                    caption_h,
                    w,
                    roles.text_3,
                );
            }
        }
        None => {
            p.text_fit(
                "Nothing on screen yet at this point in the recording.",
                &caption,
                x,
                top,
                caption_h,
                w,
                roles.text_3,
            );
        }
    }
    let (cols, lines) = state.cast.size_at(at);
    let foot_y = g.body.y + g.body.h - foot_h;
    let mut status = format!("{}   recorded at {cols}×{lines}", state.status());
    if let Some(note) = &state.note {
        status = format!("{status}   {note}");
    }
    p.text_fit(
        &status,
        &caption,
        x,
        foot_y + gap,
        caption_h,
        w,
        roles.text_2,
    );
    let bar = Rect::new(x, foot_y + gap + caption_h + gap / 2.0, w, bar_h);
    p.fill(bar, roles.border);
    let done = Rect::new(
        bar.x,
        bar.y,
        bar.w * progress(at, state.cast.duration_ms()),
        bar.h,
    );
    p.fill(done, roles.accent);
}

#[cfg(test)]
mod tests {
    use super::progress;

    #[test]
    fn progress_is_a_fraction_and_an_empty_recording_is_at_its_start() {
        assert_eq!(progress(0, 0), 0.0);
        assert_eq!(progress(500, 1000), 0.5);
        assert_eq!(progress(2000, 1000), 1.0);
    }
}
