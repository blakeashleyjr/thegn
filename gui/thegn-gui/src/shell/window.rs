//! The window: its attributes, and the geometry restored between runs.
//!
//! Restoring is a typed hook rather than a store: [`WindowGeometry`] is a
//! plain value with a JSON form the caller can persist wherever the client's
//! preferences live (`thegn_ui_core::prefs::ClientPrefs::extra`, a file, the
//! browser's `localStorage`). Nothing read from outside is trusted: sizes
//! are clamped to sane bounds and a position is only used when plausible.

#[cfg(not(target_arch = "wasm32"))]
use std::collections::BTreeMap;

use winit::window::{Window, WindowAttributes};

/// The window class / Wayland app id (what a desktop environment groups and
/// matches rules by).
pub const APP_ID: &str = "thegn-gui";
/// The smallest inner size (logical px) the window may be resized to.
pub const MIN_INNER: (f64, f64) = (640.0, 400.0);
/// The size of a first run (logical px).
#[cfg(not(target_arch = "wasm32"))]
pub const DEFAULT_INNER: (f64, f64) = (1440.0, 900.0);
/// Largest restored dimension (logical px): a corrupt file must not open a
/// window the size of a wall.
const MAX_DIM: f64 = 16_384.0;
/// Largest restored position magnitude (physical px).
const MAX_POS: i32 = 65_536;

/// Where the window was last.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowGeometry {
    /// Inner width, logical px.
    pub width: f64,
    /// Inner height, logical px.
    pub height: f64,
    /// Outer position, physical px (`None` on platforms that do not report
    /// or accept one, such as Wayland).
    pub position: Option<(i32, i32)>,
}

impl WindowGeometry {
    /// Clamp into bounds; `None` when nothing usable remains.
    pub fn sanitized(self) -> Option<Self> {
        if !self.width.is_finite() || !self.height.is_finite() {
            return None;
        }
        Some(Self {
            width: self.width.clamp(MIN_INNER.0, MAX_DIM),
            height: self.height.clamp(MIN_INNER.1, MAX_DIM),
            position: self.position.filter(|(x, y)| {
                x.unsigned_abs() <= MAX_POS as u32 && y.unsigned_abs() <= MAX_POS as u32
            }),
        })
    }

    /// Keep the restored window inside one monitor's usable bounds. Monitor
    /// bounds are physical pixels; stored dimensions are logical pixels.
    pub fn clamped_to_monitor(
        self,
        bounds: (i32, i32, u32, u32),
        scale_factor: f64,
    ) -> Option<Self> {
        let mut geometry = self.sanitized()?;
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return Some(geometry);
        }
        let (_, _, physical_w, physical_h) = bounds;
        let max_w = (f64::from(physical_w) / scale_factor).max(MIN_INNER.0);
        let max_h = (f64::from(physical_h) / scale_factor).max(MIN_INNER.1);
        geometry.width = geometry.width.min(max_w);
        geometry.height = geometry.height.min(max_h);
        if let Some((x, y)) = geometry.position {
            let min_x = bounds.0;
            let min_y = bounds.1;
            let max_x = min_x
                .saturating_add(i32::try_from(physical_w).unwrap_or(i32::MAX))
                .saturating_sub((geometry.width * scale_factor).round() as i32);
            let max_y = min_y
                .saturating_add(i32::try_from(physical_h).unwrap_or(i32::MAX))
                .saturating_sub((geometry.height * scale_factor).round() as i32);
            geometry.position = Some((
                x.clamp(min_x, max_x.max(min_x)),
                y.clamp(min_y, max_y.max(min_y)),
            ));
        }
        Some(geometry)
    }

    /// The JSON form to persist.
    pub fn to_json(self) -> String {
        let mut v = serde_json::json!({ "width": self.width, "height": self.height });
        if let Some((x, y)) = self.position {
            v["x"] = x.into();
            v["y"] = y.into();
        }
        v.to_string()
    }

    /// Read the persisted form; anything unusable is `None` (a bad file
    /// means "start with defaults", never a failure).
    pub fn from_json(src: &str) -> Option<Self> {
        // best-effort: invalid persisted geometry falls back to the default window.
        let v: serde_json::Value = serde_json::from_str(src).ok()?;
        let position = match (
            v.get("x").and_then(|x| x.as_i64()),
            v.get("y").and_then(|y| y.as_i64()),
        ) {
            // best-effort: out-of-range coordinates make the stored position unusable.
            (Some(x), Some(y)) => Some((i32::try_from(x).ok()?, i32::try_from(y).ok()?)),
            _ => None,
        };
        Self {
            width: v.get("width")?.as_f64()?,
            height: v.get("height")?.as_f64()?,
            position,
        }
        .sanitized()
    }

    /// Read the geometry of `window` (for saving on exit).
    pub fn of(window: &Window) -> Self {
        let scale = window.scale_factor();
        let size = window.inner_size().to_logical::<f64>(scale);
        // best-effort: some window managers cannot report the outer position.
        Self {
            width: size.width,
            height: size.height,
            position: window.outer_position().ok().map(|p| (p.x, p.y)),
        }
    }
}

/// Per-display geometry persisted in the GUI's local state file. A legacy
/// single-window geometry is accepted and migrates to the default display.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowGeometryStore {
    pub displays: BTreeMap<String, WindowGeometry>,
}

#[cfg(not(target_arch = "wasm32"))]
impl WindowGeometryStore {
    pub fn from_json(src: &str) -> Option<Self> {
        // best-effort: an invalid state file is treated as missing.
        let value: serde_json::Value = serde_json::from_str(src).ok()?;
        if let Some(displays) = value.get("displays").and_then(serde_json::Value::as_object) {
            let mut store = Self::default();
            for (key, value) in displays {
                if let Some(geometry) = WindowGeometry::from_json(&value.to_string()) {
                    store.displays.insert(key.clone(), geometry);
                }
            }
            return Some(store);
        }
        Some(Self {
            displays: BTreeMap::from([("default".into(), WindowGeometry::from_json(src)?)]),
        })
    }

    pub fn to_json(&self) -> String {
        let mut displays = serde_json::Map::new();
        for (key, geometry) in &self.displays {
            match serde_json::from_str(&geometry.to_json()) {
                Ok(value) => {
                    displays.insert(key.clone(), value);
                }
                Err(error) => log::warn!("could not serialize window geometry for {key}: {error}"),
            }
        }
        serde_json::json!({ "displays": displays }).to_string()
    }

    pub fn get(&self, display: &str) -> Option<WindowGeometry> {
        self.displays
            .get(display)
            .copied()
            .or_else(|| self.displays.get("default").copied())
    }

    pub fn set(&mut self, display: String, geometry: WindowGeometry) {
        if let Some(geometry) = geometry.sanitized() {
            self.displays.insert(display, geometry);
        }
    }
}

/// A stable local key for a monitor, including position so identical model
/// names on separate outputs remain distinct.
#[cfg(not(target_arch = "wasm32"))]
pub fn display_key(monitor: &winit::monitor::MonitorHandle) -> String {
    let pos = monitor.position();
    let size = monitor.size();
    format!(
        "{}:{}:{}:{}:{}:{:.2}",
        monitor.name().unwrap_or_default(),
        pos.x,
        pos.y,
        size.width,
        size.height,
        monitor.scale_factor()
    )
}

/// The window's attributes: title, class/app id, minimum size, and the
/// restored geometry or the default.
pub fn attributes(title: &str, restore: Option<WindowGeometry>) -> WindowAttributes {
    let attrs = Window::default_attributes().with_title(title);
    #[cfg(not(any(
        target_arch = "wasm32",
        target_os = "ios",
        target_os = "android"
    )))]
    let attrs = {
        let g = restore.and_then(WindowGeometry::sanitized);
        let (w, h) = g.map_or(DEFAULT_INNER, |g| (g.width, g.height));
        let mut attrs = attrs
            .with_inner_size(winit::dpi::LogicalSize::new(w, h))
            .with_min_inner_size(winit::dpi::LogicalSize::new(MIN_INNER.0, MIN_INNER.1));
        if let Some((x, y)) = g.and_then(|g| g.position) {
            attrs = attrs.with_position(winit::dpi::PhysicalPosition::new(x, y));
        }
        // Hidden until the accessibility adapter exists: it must be created
        // before the window is first shown.
        #[cfg(feature = "a11y")]
        {
            attrs = attrs.with_visible(false);
        }
        #[cfg(target_os = "linux")]
        {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            attrs = WindowAttributesExtWayland::with_name(attrs, APP_ID, APP_ID);
            attrs = WindowAttributesExtX11::with_name(attrs, APP_ID, APP_ID);
        }
        attrs
    };
    #[cfg(any(target_os = "ios", target_os = "android"))]
    let attrs = {
        // Mobile window size is owned by UIKit/NativeActivity. Supplying the
        // desktop 1440x900 default becomes an initial frame request on iOS.
        let _restore = restore;
        attrs
    };
    #[cfg(target_arch = "wasm32")]
    let attrs = {
        let _restore = restore;
        use winit::platform::web::WindowAttributesExtWebSys;
        // Keep browser Tab traversal available between the canvas and the
        // accessibility mirror. Winit still delivers the key to the app, so
        // a focused interactive terminal retains its Tab input binding.
        // `false` hands EVERY key's browser default back, so `a11y::web`
        // installs a canvas keydown listener that suppresses all of them but
        // Tab and Shift+Tab (`a11y::browser_default_allowed`).
        attrs.with_append(true).with_prevent_default(false)
    };
    attrs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_round_trips_and_clamps() {
        let g = WindowGeometry {
            width: 1200.0,
            height: 800.0,
            position: Some((10, -20)),
        };
        assert_eq!(WindowGeometry::from_json(&g.to_json()), Some(g));
        let tiny = WindowGeometry::from_json(r#"{"width":10,"height":10}"#).unwrap();
        assert_eq!((tiny.width, tiny.height), MIN_INNER);
        let huge =
            WindowGeometry::from_json(r#"{"width":1e9,"height":99999,"x":1,"y":2}"#).unwrap();
        assert_eq!((huge.width, huge.height), (16_384.0, 16_384.0));
    }

    #[test]
    fn hostile_files_mean_defaults() {
        for bad in [
            "",
            "null",
            "[]",
            r#"{"width":"a","height":1}"#,
            r#"{"width":1}"#,
            r#"{"width":1e999,"height":1}"#,
        ] {
            assert_eq!(WindowGeometry::from_json(bad), None, "{bad:?}");
        }
        let far = WindowGeometry::from_json(r#"{"width":900,"height":700,"x":2000000000,"y":0}"#)
            .unwrap();
        assert_eq!(
            far.position, None,
            "an implausible position is dropped, the size kept"
        );
        let overflow =
            WindowGeometry::from_json(r#"{"width":900,"height":700,"x":99999999999,"y":0}"#);
        assert_eq!(overflow, None);
    }

    #[test]
    fn restored_geometry_is_clamped_inside_monitor_bounds() {
        let geometry = WindowGeometry {
            width: 1600.0,
            height: 1000.0,
            position: Some((-800, 900)),
        }
        .clamped_to_monitor((100, 50, 1200, 800), 2.0)
        .unwrap();
        assert_eq!((geometry.width, geometry.height), (640.0, 400.0));
        assert_eq!(geometry.position, Some((100, 50)));
    }

    #[test]
    fn geometry_store_keeps_separate_displays_and_reads_legacy_geometry() {
        let mut store = WindowGeometryStore::default();
        let first = WindowGeometry {
            width: 1200.0,
            height: 800.0,
            position: Some((0, 0)),
        };
        let second = WindowGeometry {
            width: 900.0,
            height: 700.0,
            position: Some((1500, 20)),
        };
        store.set("left".into(), first);
        store.set("right".into(), second);
        let decoded = WindowGeometryStore::from_json(&store.to_json()).unwrap();
        assert_eq!(decoded.get("left"), Some(first));
        assert_eq!(decoded.get("right"), Some(second));
        assert_eq!(
            WindowGeometryStore::from_json(&first.to_json())
                .unwrap()
                .get("unknown"),
            Some(first)
        );
    }
}
