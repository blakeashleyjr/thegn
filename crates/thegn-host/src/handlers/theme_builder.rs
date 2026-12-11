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
    match builder.handle_key(key, mods) {
        BuilderEvent::None => true,
        BuilderEvent::Close => {
            crate::chrome::set_palette(builder.cancel_palette());
            false
        }
        BuilderEvent::Import(path) => {
            if let Err(error) = store.import(path) {
                builder.import_completed(Err(error));
            }
            true
        }
        BuilderEvent::Save(theme) => {
            if let Err(error) = store.save(theme) {
                builder.saved(Err(error));
            }
            true
        }
        BuilderEvent::Apply {
            preset,
            theme,
            overrides,
        } => {
            if let Err(error) = store.apply(preset, theme, overrides) {
                builder.apply_completed(Err(error));
            }
            true
        }
    }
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
    match builder.handle_mouse(event, mx, my, screen, dismiss_outside, mouse_left_down) {
        BuilderEvent::None => true,
        BuilderEvent::Close => {
            crate::chrome::set_palette(builder.cancel_palette());
            false
        }
        BuilderEvent::Import(path) => {
            if let Err(error) = store.import(path) {
                builder.import_completed(Err(error));
            }
            true
        }
        BuilderEvent::Save(theme) => {
            if let Err(error) = store.save(theme) {
                builder.saved(Err(error));
            }
            true
        }
        BuilderEvent::Apply {
            preset,
            theme,
            overrides,
        } => {
            if let Err(error) = store.apply(preset, theme, overrides) {
                builder.apply_completed(Err(error));
            }
            true
        }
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
                if let Some(warning) = warnings.first() {
                    if builder.status().is_none() {
                        builder.set_status(warning.clone());
                    }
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
        crate::chrome::set_palette(builder.candidate().clone());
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
