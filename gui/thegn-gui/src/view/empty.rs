//! The center's empty state: shown when the active tab has no pane.

use thegn_gfx::Rect;

use crate::actions::{IN_BROWSER, UiAction, hints, primary_hint};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, space};
use crate::ui::zone::BuildCx;

/// The (key, description) lines, for this binding set.
pub fn lines(cx: &BuildCx<'_>) -> [(String, &'static str); 5] {
    let b = cx.app.bindings();
    let k = |a: UiAction| hints(b, &a, IN_BROWSER, 2).unwrap_or_default();
    [
        ("Click a session".into(), "watch it (observer)"),
        (
            "+ / ".to_string() + &k(UiAction::NewSession),
            "new shell in the selected worktree",
        ),
        (k(UiAction::OpenPalette), "command palette"),
        (k(UiAction::SplitRight), "split right"),
        (
            format!(
                "{} / {}",
                primary_hint(b, &UiAction::ToggleSidebar),
                primary_hint(b, &UiAction::TogglePanel)
            ),
            "toggle sidebar / panel",
        ),
    ]
}

/// Draw the empty state centred in `r`: a title, then the key hints in two
/// columns when they fit, else stacked, every line cut to the width.
pub fn draw(p: &mut Painter<'_>, cx: &BuildCx<'_>, r: Rect) {
    let roles = p.roles();
    let (ui, mono) = (p.style(Type::Body), p.style(Type::MonoLabel));
    let big = p.bold(Type::Heading);
    let title = "No session open";
    let tw = p.measure(title, &big);
    let row = p.line(Type::Heading) + p.sp(space::XS);
    let block_top =
        (r.y + r.h / 2.0 - p.sp(space::HUGE) - p.sp(space::XXXL) - p.sp(space::XL)).round();
    let mut y = block_top;
    p.text(
        title,
        &big,
        (r.x + (r.w - tw) / 2.0).round(),
        y,
        row,
        roles.text_2,
    );
    y += row + p.sp(space::XL);
    let lines = lines(cx);
    let gap = p.sp(space::LG);
    let margin = p.sp(space::LG);
    let kmax = lines
        .iter()
        .map(|(k, _)| p.measure(k, &mono))
        .fold(0.0, f32::max);
    let vmax = lines
        .iter()
        .map(|(_, v)| p.measure(v, &ui))
        .fold(0.0, f32::max);
    let avail = r.w - 2.0 * margin;
    let line_h = p.line(Type::Body) + p.sp(space::SM);
    if kmax + gap + vmax <= avail {
        let x0 = (r.x + (r.w - (kmax + gap + vmax)) / 2.0).round();
        for (k, v) in &lines {
            let kw = p.measure(k, &mono);
            p.text(k, &mono, x0 + kmax - kw, y, line_h, roles.text_3);
            p.text(v, &ui, x0 + kmax + gap, y, line_h, roles.text_3);
            y += line_h;
        }
    } else {
        for (k, v) in &lines {
            for (text, style, color) in [(k.as_str(), &mono, roles.text_2), (*v, &ui, roles.text_3)]
            {
                let w = p.measure(text, style).min(avail);
                p.text_fit(
                    text,
                    style,
                    (r.x + (r.w - w) / 2.0).round().max(r.x + margin),
                    y,
                    line_h,
                    avail,
                    color,
                );
                y += line_h;
            }
            y += p.sp(space::XS);
        }
    }
}
