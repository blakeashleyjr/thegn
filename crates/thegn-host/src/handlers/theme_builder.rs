//! Loop-side event routing for the pure theme builder and its worker provider.

use termwiz::input::{KeyCode, Modifiers, MouseEvent};
use termwiz::surface::Surface;

use crate::compositor::Rect;
use crate::theme_builder::{BuilderEvent, ThemeBuilder};
use crate::theme_store::{ThemeStore, ThemeStoreResult};

pub(crate) struct DrainOutcome {
    pub close: bool,
    pub dirty: bool,
}

pub(crate) fn open(
    cfg: &thegn_core::config::Config,
    users: &[thegn_core::theme_user::UserTheme],
    store: &ThemeStore,
) -> ThemeBuilder {
    let mut builder = ThemeBuilder::open(cfg, users);
    if let Err(error) = store.scan() {
        builder.set_status(error);
    }
    builder
}

pub(crate) fn key(
    builder: &mut ThemeBuilder,
    store: &ThemeStore,
    key: &KeyCode,
    mods: Modifiers,
) -> bool {
    let event = builder.handle_key(key, mods);
    route(builder, store, event)
}

/// Route one mouse event. Every event is forwarded, wheel ticks included:
/// the reducer scrolls whichever list sits under the pointer (catalog,
/// element view, palette picker), so no button is filtered here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mouse(
    builder: &mut ThemeBuilder,
    store: &ThemeStore,
    event: &MouseEvent,
    mx: usize,
    my: usize,
    screen: Rect,
    dismiss_outside: bool,
    mouse_left_down: &mut bool,
) -> bool {
    let event = builder.handle_mouse(event, mx, my, screen, dismiss_outside, mouse_left_down);
    route(builder, store, event)
}

/// Act on one reducer event and install the palette the workspace should
/// show next: the snapshot on close, else the live candidate. Keys and mouse
/// share this so a click (catalog row, picker swatch) previews live exactly
/// as the matching key does. Returns whether the builder stays open.
fn route(builder: &mut ThemeBuilder, store: &ThemeStore, event: BuilderEvent) -> bool {
    match event {
        BuilderEvent::None => {}
        BuilderEvent::Close => {
            install_palette_if_changed(builder.cancel_palette());
            return false;
        }
        BuilderEvent::Import(path) => {
            if let Err(error) = store.import(path) {
                builder.import_completed(Err(error));
            }
        }
        BuilderEvent::Save(theme) => {
            if let Err(error) = store.save(theme) {
                builder.saved(Err(error));
            }
        }
        BuilderEvent::Apply {
            preset,
            theme,
            overrides,
        } => {
            if let Err(error) = store.apply(preset, theme, overrides) {
                builder.apply_completed(Err(error));
            }
        }
    }
    install_palette_if_changed(builder.candidate().clone());
    true
}

fn install_palette_if_changed(palette: thegn_core::theme::Palette) {
    if crate::chrome::palette_snapshot() != palette {
        crate::chrome::set_palette(palette);
    }
}

pub(crate) fn drain(
    builder: &mut ThemeBuilder,
    store: &mut ThemeStore,
    cfg: &thegn_core::config::Config,
    users: &mut Vec<thegn_core::theme_user::UserTheme>,
) -> DrainOutcome {
    let mut outcome = DrainOutcome {
        close: false,
        dirty: false,
    };
    while let Some(result) = store.try_recv() {
        outcome.dirty = true;
        match result {
            ThemeStoreResult::Catalog { themes, warnings } => {
                *users = themes;
                builder.set_catalog(cfg, users);
                builder.catalog_warnings(&cfg.theme.preset, &warnings);
                if let Some(warning) = warnings.first()
                    && builder.status().is_none()
                {
                    builder.set_status(warning.clone());
                }
            }
            ThemeStoreResult::Imported(result) => builder.import_completed(result),
            ThemeStoreResult::Saved(result) => {
                builder.saved(result);
                if let Err(error) = store.scan() {
                    builder.set_status(error);
                }
            }
            ThemeStoreResult::Applied(result) => {
                builder.apply_completed(result);
                if builder.status().is_none() {
                    outcome.close = true;
                }
            }
        }
        install_palette_if_changed(builder.candidate().clone());
    }
    outcome
}

pub(crate) fn drain_catalog(
    store: &mut ThemeStore,
    users: &mut Vec<thegn_core::theme_user::UserTheme>,
) -> bool {
    let mut changed = false;
    while let Some(result) = store.try_recv() {
        if let ThemeStoreResult::Catalog { themes, warnings } = result {
            *users = themes;
            for warning in warnings {
                tracing::warn!(target: "thegn::theme", "{warning}");
            }
            changed = true;
        }
    }
    changed
}

pub(crate) fn render(
    builder: &ThemeBuilder,
    surface: &mut Surface,
    screen: Rect,
    chrome: &crate::layout::ChromeLayout,
) {
    builder.render(surface, screen, chrome);
}

#[cfg(test)]
mod tests {
    use termwiz::input::{Modifiers, MouseButtons, MouseEvent};

    use crate::compositor::Rect;
    use crate::theme_builder::ThemeBuilder;
    use crate::theme_store::ThemeStore;

    #[test]
    fn a_catalog_click_previews_the_selected_theme_live_like_a_key() {
        let cfg = thegn_core::config::Config::default();
        let store = ThemeStore::detached_for_test();
        let mut builder = ThemeBuilder::open(&cfg, &[]);
        let opened = builder.candidate().clone();
        let screen = Rect::full(140, 40);
        let index = builder.catalog_index_differing_for_test();
        let (x, y) = builder.catalog_row_point_for_test(screen, index);
        let press = MouseEvent {
            x: x as u16,
            y: y as u16,
            mouse_buttons: MouseButtons::LEFT,
            modifiers: Modifiers::NONE,
        };
        let mut left_down = false;

        crate::chrome::with_test_palette(opened.clone(), || {
            assert!(super::mouse(
                &mut builder,
                &store,
                &press,
                x,
                y,
                screen,
                true,
                &mut left_down,
            ));

            assert_ne!(*builder.candidate(), opened, "the click selected a theme");
            assert_eq!(
                crate::chrome::palette_snapshot(),
                *builder.candidate(),
                "a click must install the candidate palette, as keys do"
            );
            assert_eq!(crate::chrome::test_palette_write_count(), 1);
        });
    }

    #[test]
    fn a_scroll_only_mouse_event_does_not_publish_a_palette_update() {
        let cfg = thegn_core::config::Config::default();
        let store = ThemeStore::detached_for_test();
        let mut builder = ThemeBuilder::open(&cfg, &[]);
        let opened = builder.candidate().clone();
        let screen = Rect::full(140, 40);
        let index = builder.catalog_index_differing_for_test();
        let (x, y) = builder.catalog_row_point_for_test(screen, index);
        let wheel = MouseEvent {
            x: x as u16,
            y: y as u16,
            mouse_buttons: MouseButtons::VERT_WHEEL,
            modifiers: Modifiers::NONE,
        };
        let mut left_down = false;

        crate::chrome::with_test_palette(opened, || {
            assert!(super::mouse(
                &mut builder,
                &store,
                &wheel,
                x,
                y,
                screen,
                true,
                &mut left_down,
            ));
            assert_eq!(crate::chrome::test_palette_write_count(), 0);
        });
    }
}
