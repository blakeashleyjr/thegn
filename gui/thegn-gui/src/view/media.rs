//! Native seat-local now-playing panel.

use thegn_gfx::TextStyle;

use crate::surfaces::geom::Geom;
use crate::surfaces::media::MediaPanelState;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, space};

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, state: &MediaPanelState) {
    super::surface::frame(
        p,
        g,
        "Now Playing",
        None,
        "space play/pause · n/p track · s shuffle · L repeat · +/- volume · ←/→ seek · Esc close",
    );
    let roles = p.roles();
    let pad = p.sp(space::LG);
    let mut y = g.body.y + pad;
    let body = p.style(Type::Body);
    let caption = p.style(Type::Caption);
    let line_h = p.line(Type::Body);
    let caption_h = p.line(Type::Caption);

    if state.loading {
        line(
            p,
            g,
            pad,
            &mut y,
            "Checking the local media adapter…",
            &caption,
            roles.text_2,
            caption_h,
        );
    }
    if let Some(error) = &state.error {
        line(
            p,
            g,
            pad,
            &mut y,
            &format!("Adapter unavailable: {error}"),
            &caption,
            roles.warn.fg,
            caption_h,
        );
    }
    match &state.snapshot {
        Some(snapshot) => {
            line(
                p,
                g,
                pad,
                &mut y,
                &snapshot.state.player,
                &body,
                roles.text,
                line_h,
            );
            line(
                p,
                g,
                pad,
                &mut y,
                &snapshot.state.now_playing(),
                &body,
                roles.text,
                line_h,
            );
            if !snapshot.state.album.is_empty() {
                line(
                    p,
                    g,
                    pad,
                    &mut y,
                    &snapshot.state.album,
                    &caption,
                    roles.text_2,
                    caption_h,
                );
            }
            line(
                p,
                g,
                pad,
                &mut y,
                &format!(
                    "Adapter: auto · available · state: {:?}",
                    snapshot.state.state
                ),
                &caption,
                roles.text_2,
                caption_h,
            );
            if let (Some(position), Some(length)) = (snapshot.state.position, snapshot.state.length)
            {
                line(
                    p,
                    g,
                    pad,
                    &mut y,
                    &format!("Position: {} / {}", stamp(position), stamp(length)),
                    &caption,
                    roles.text_2,
                    caption_h,
                );
            }
            let caps = snapshot.caps;
            let controls = [
                ("shuffle", caps.shuffle),
                ("repeat", caps.loop_mode),
                ("volume", caps.volume),
                ("seek", caps.seek),
                ("chapters", caps.chapters),
                ("fullscreen", caps.fullscreen),
            ]
            .into_iter()
            .filter_map(|(name, enabled)| enabled.then_some(name))
            .collect::<Vec<_>>();
            let label = if controls.is_empty() {
                "Available controls: playback only".to_string()
            } else {
                format!("Available controls: {}", controls.join(" · "))
            };
            line(p, g, pad, &mut y, &label, &caption, roles.text_2, caption_h);
        }
        None if state.error.is_none() && !state.loading => {
            line(
                p,
                g,
                pad,
                &mut y,
                "No local player is available",
                &body,
                roles.text_2,
                line_h,
            );
            line(
                p,
                g,
                pad,
                &mut y,
                "Adapter: auto · unavailable",
                &caption,
                roles.text_2,
                caption_h,
            );
        }
        None => {}
    }
}

fn line(
    p: &mut Painter<'_>,
    g: &Geom,
    pad: f32,
    y: &mut f32,
    value: &str,
    style: &TextStyle,
    color: thegn_gfx::Rgba,
    height: f32,
) {
    p.text_fit(
        value,
        style,
        g.body.x + pad,
        *y,
        height,
        (g.body.w - 2.0 * pad).max(0.0),
        color,
    );
    *y += height + p.sp(space::SM);
}

fn stamp(value: std::time::Duration) -> String {
    let seconds = value.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}
