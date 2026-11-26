//! The client's own settings: the few behaviours that belong to this seat
//! (keyboard policy, keymap overrides, whether a program may write the
//! clipboard, the theme, the font and the latency mode) rather than to the
//! daemon.
//!
//! One struct, [`ClientConfig`], defined here and filled from whichever
//! source the platform has:
//!
//! - desktop: command-line flags, then `gui.toml` in the client config
//!   directory (flags win);
//! - browser: the URL fragment (`#option_as_meta=1`) over a
//!   JSON object kept in `localStorage`.
//!
//! The settings surface changes them live and writes them back:
//! [`ClientConfig::patch_toml`] edits the file in place (comments, key order
//! and the `[keybinds]` table survive) and [`ClientConfig::to_json`] is the
//! browser's copy.
//!
//! The TOML understood is deliberately tiny (booleans, a theme name, a font
//! size and a latency word at the top level and a `[keybinds]` table of
//! `"action-id" = "chord"`): no dependency, and a typo is reported, never
//! silently ignored.

use thegn_gfx::LatencyMode;

use crate::actions::OverrideError;
use crate::app::App;
use crate::keys::ChordGate;
use crate::surfaces::settings::{FONT_MAX, FONT_MIN};
use crate::theme::{CustomTheme, Role, Theme};

/// What this seat configured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClientConfig {
    /// macOS: Option sends Meta instead of typing its layer.
    pub option_as_meta: bool,
    /// App chords win over a program in an interactive pane.
    pub app_first: bool,
    /// A program may set the system clipboard (OSC 52). Off by default:
    /// terminal output is attacker-influenced.
    pub osc52_write: bool,
    /// Copy a selection to the clipboard when the mouse button is released.
    pub copy_on_select: bool,
    /// Ignore a program's request for a blinking cursor (draw it steady).
    pub steady_cursor: bool,
    /// Animations land at once and arm no timer. The browser build sets this
    /// from the OS (`prefers-reduced-motion`); winit reports no such setting on
    /// the desktop, so there it is `gui.toml`, `THEGN_GUI_REDUCED_MOTION=1` or
    /// `--reduced-motion`'s environment equivalent.
    pub reduced_motion: bool,
    /// Derive a high-contrast variant from the selected palette.
    pub high_contrast: bool,
    /// The theme preset (`thegn_proto::theme::PRESETS`); `None` is the default.
    pub theme: Option<String>,
    /// The terminal font size, logical px; `None` is the default.
    pub font_px: Option<f32>,
    /// The frame-latency mode; `None` is the default (balanced).
    pub latency: Option<LatencyMode>,
    /// `(action id, chord)` overrides, in file order.
    pub keybinds: Vec<(String, String)>,
    /// Named registers ([`crate::registers`]): text the user copied into one.
    pub registers: crate::registers::Registers,
    /// Themes made in the theme builder, offered beside the presets and
    /// selectable by name through `theme`.
    pub themes: Vec<CustomTheme>,
}

/// The word a latency mode is written as.
pub fn latency_word(m: LatencyMode) -> &'static str {
    match m {
        LatencyMode::LowLatency => "low",
        LatencyMode::Balanced => "balanced",
        LatencyMode::PowerSaver => "power",
    }
}

/// The latency mode a word names.
pub fn parse_latency(word: &str) -> Option<LatencyMode> {
    match word {
        "low" => Some(LatencyMode::LowLatency),
        "balanced" => Some(LatencyMode::Balanced),
        "power" => Some(LatencyMode::PowerSaver),
        _ => None,
    }
}

/// `name` must be a preset or one of `customs`. Checked once the whole file
/// is read, because the `[theme.*]` tables follow the top-level `theme` key.
fn check_theme(name: &str, customs: &[CustomTheme]) -> Result<String, String> {
    Theme::resolve(name, customs)
        .map(|_| name.to_string())
        .ok_or_else(|| format!("unknown theme `{name}`"))
}

/// One role's colour from a saved theme: a quoted `#rrggbb`.
fn saved_color(value: &str) -> Option<thegn_gfx::Rgba> {
    crate::theme::parse_hex(unquote(value.trim()))
}

fn check_font(px: f32) -> Result<f32, String> {
    if (FONT_MIN..=FONT_MAX).contains(&px) {
        Ok(px)
    } else {
        Err(format!("font_px {px} is outside {FONT_MIN}..{FONT_MAX}"))
    }
}

fn check_latency(word: &str) -> Result<LatencyMode, String> {
    parse_latency(word).ok_or_else(|| format!("unknown latency `{word}` (low, balanced or power)"))
}

impl ClientConfig {
    /// Parse the `gui.toml` subset. Errors name the line.
    pub fn parse_toml(src: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        let mut in_keybinds = false;
        let mut in_registers = false;
        // The `[theme.NAME]` table being read, and where `theme = ` was said.
        let mut in_theme: Option<usize> = None;
        let mut chosen: Option<(String, usize)> = None;
        for (n, raw) in src.lines().enumerate() {
            let at = |msg: &str| format!("line {}: {msg}", n + 1);
            // A register's text is a JSON string, whose `\"` the comment
            // scanner would misread: those lines are parsed whole.
            if in_registers && !raw.trim_start().starts_with(['#', '[']) && !raw.trim().is_empty()
            {
                let (key, value) = raw
                    .split_once('=')
                    .ok_or_else(|| at("expected `name = \"text\"`"))?;
                let name = crate::registers::name_of(unquote(key.trim()))
                    .ok_or_else(|| at("a register is `default`, a-z, A-Z or 0-9"))?;
                let text: String = serde_json::from_str(value.trim())
                    .map_err(|_| at("a register's text must be a quoted string"))?;
                if let Some(why) = crate::registers::refusal(&text) {
                    return Err(at(&why));
                }
                cfg.registers.insert(name, text);
                continue;
            }
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if let Some(table) = line.strip_prefix('[') {
                let name = table
                    .strip_suffix(']')
                    .ok_or_else(|| at("unterminated table header"))?
                    .trim();
                (in_keybinds, in_registers, in_theme) = (name == "keybinds", name == "registers", None);
                if let Some(theme) = name.strip_prefix("theme.") {
                    let theme = unquote(theme.trim());
                    if let Some(why) = crate::theme::custom_name_problem(theme) {
                        return Err(at(&why));
                    }
                    if cfg.themes.iter().any(|t| t.name == theme) {
                        return Err(at(&format!("theme `{theme}` is defined twice")));
                    }
                    cfg.themes.push(CustomTheme {
                        name: theme.to_string(),
                        base: "prism".into(),
                        colors: Vec::new(),
                    });
                    in_theme = Some(cfg.themes.len() - 1);
                } else if !(in_keybinds || in_registers) {
                    return Err(at(&format!("unknown table [{name}]")));
                }
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| at("expected `key = value`"))?;
            let (key, value) = (unquote(key.trim()), value.trim());
            if let Some(i) = in_theme {
                if key == "base" {
                    let base = unquote(value);
                    if Theme::preset(base).is_none() {
                        return Err(at(&format!("unknown base theme `{base}`")));
                    }
                    cfg.themes[i].base = base.to_string();
                } else if let Some(role) = Role::from_key(key) {
                    let color = saved_color(value)
                        .ok_or_else(|| at("expected a quoted #rrggbb colour"))?;
                    cfg.themes[i].colors.push((role, color));
                } else {
                    return Err(at(&format!("unknown theme key `{key}`")));
                }
                continue;
            }
            if in_keybinds {
                let chord = value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .ok_or_else(|| at("a chord must be a quoted string"))?;
                cfg.keybinds.push((key.to_string(), chord.to_string()));
                continue;
            }
            let flag = || match value {
                "true" => Ok(true),
                "false" => Ok(false),
                _ => Err(at("expected true or false")),
            };
            let text = || {
                value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .ok_or_else(|| at("expected a quoted string"))
            };
            match key {
                "option_as_meta" => cfg.option_as_meta = flag()?,
                "app_first" => cfg.app_first = flag()?,
                "osc52_write" => cfg.osc52_write = flag()?,
                "copy_on_select" => cfg.copy_on_select = flag()?,
                "steady_cursor" => cfg.steady_cursor = flag()?,
                "reduced_motion" => cfg.reduced_motion = flag()?,
                "high_contrast" => cfg.high_contrast = flag()?,
                "theme" => {
                    let name = text()?.to_string();
                    chosen = Some((name.clone(), n + 1));
                    cfg.theme = Some(name);
                }
                "font_px" => {
                    let px: f32 = value.parse().map_err(|_| at("expected a number"))?;
                    cfg.font_px = Some(check_font(px).map_err(|e| at(&e))?);
                }
                "latency" => cfg.latency = Some(check_latency(text()?).map_err(|e| at(&e))?),
                other => return Err(at(&format!("unknown key `{other}`"))),
            }
        }
        for theme in &mut cfg.themes {
            order_colors(theme);
        }
        if let Some((name, line)) = chosen {
            check_theme(&name, &cfg.themes).map_err(|e| format!("line {line}: {e}"))?;
        }
        Ok(cfg)
    }

    /// From a JSON object (the browser's `localStorage` copy).
    pub fn from_json(src: &str) -> Result<Self, String> {
        let v: serde_json::Value = serde_json::from_str(src).map_err(|e| e.to_string())?;
        let obj = v.as_object().ok_or("expected a JSON object")?;
        let mut cfg = Self::default();
        for (k, v) in obj {
            let flag = |name: &str| {
                v.as_bool()
                    .ok_or_else(|| format!("{name}: expected a boolean"))
            };
            let word = |name: &str| {
                v.as_str()
                    .ok_or_else(|| format!("{name}: expected a string"))
            };
            match k.as_str() {
                "option_as_meta" => cfg.option_as_meta = flag("option_as_meta")?,
                "app_first" => cfg.app_first = flag("app_first")?,
                "osc52_write" => cfg.osc52_write = flag("osc52_write")?,
                "copy_on_select" => cfg.copy_on_select = flag("copy_on_select")?,
                "steady_cursor" => cfg.steady_cursor = flag("steady_cursor")?,
                "reduced_motion" => cfg.reduced_motion = flag("reduced_motion")?,
                "high_contrast" => cfg.high_contrast = flag("high_contrast")?,
                "theme" => cfg.theme = Some(word("theme")?.to_string()),
                "themes" => {
                    let m = v.as_object().ok_or("themes: expected an object")?;
                    for (name, body) in m {
                        cfg.themes.push(theme_from_json(name, body)?);
                    }
                }
                "font_px" => {
                    let px = v.as_f64().ok_or("font_px: expected a number")? as f32;
                    cfg.font_px = Some(check_font(px)?);
                }
                "latency" => cfg.latency = Some(check_latency(word("latency")?)?),
                "keybinds" => {
                    let m = v.as_object().ok_or("keybinds: expected an object")?;
                    for (id, chord) in m {
                        let chord = chord
                            .as_str()
                            .ok_or_else(|| format!("keybinds.{id}: expected a string"))?;
                        cfg.keybinds.push((id.clone(), chord.to_string()));
                    }
                }
                "registers" => {
                    let m = v.as_object().ok_or("registers: expected an object")?;
                    for (key, text) in m {
                        let name = crate::registers::name_of(key)
                            .ok_or_else(|| format!("registers.{key}: not a register name"))?;
                        let text = text
                            .as_str()
                            .ok_or_else(|| format!("registers.{key}: expected a string"))?;
                        if let Some(why) = crate::registers::refusal(text) {
                            return Err(format!("registers.{key}: {why}"));
                        }
                        cfg.registers.insert(name, text.to_owned());
                    }
                }
                other => return Err(format!("unknown key `{other}`")),
            }
        }
        if let Some(name) = &cfg.theme {
            check_theme(name, &cfg.themes)?;
        }
        Ok(cfg)
    }

    /// The browser's `localStorage` copy: [`Self::from_json`]'s inverse.
    pub fn to_json(&self) -> String {
        let mut o = serde_json::Map::new();
        for (k, v) in [
            ("option_as_meta", self.option_as_meta),
            ("app_first", self.app_first),
            ("osc52_write", self.osc52_write),
            ("copy_on_select", self.copy_on_select),
            ("steady_cursor", self.steady_cursor),
            ("reduced_motion", self.reduced_motion),
            ("high_contrast", self.high_contrast),
        ] {
            o.insert(k.into(), v.into());
        }
        if let Some(t) = &self.theme {
            o.insert("theme".into(), t.clone().into());
        }
        if let Some(px) = self.font_px {
            o.insert("font_px".into(), f64::from(px).into());
        }
        if let Some(l) = self.latency {
            o.insert("latency".into(), latency_word(l).into());
        }
        if !self.keybinds.is_empty() {
            let m: serde_json::Map<String, serde_json::Value> = self
                .keybinds
                .iter()
                .map(|(a, c)| (a.clone(), c.clone().into()))
                .collect();
            o.insert("keybinds".into(), m.into());
        }
        if !self.registers.is_empty() {
            let m: serde_json::Map<String, serde_json::Value> = self
                .registers
                .iter()
                .map(|(n, t)| (crate::registers::key_of(*n), t.clone().into()))
                .collect();
            o.insert("registers".into(), m.into());
        }
        if !self.themes.is_empty() {
            let m: serde_json::Map<String, serde_json::Value> = self
                .themes
                .iter()
                .map(|t| (t.name.clone(), theme_to_json(t)))
                .collect();
            o.insert("themes".into(), m.into());
        }
        serde_json::Value::Object(o).to_string()
    }

    /// `src` (a `gui.toml`, possibly empty) with this configuration's settings
    /// written into it, changing nothing else: a key already in the file is
    /// rewritten in place (its trailing comment kept), a new key is added to
    /// the top-level block before the first table, and the `[keybinds]` table,
    /// other comments and blank lines are untouched. A switch that is off and
    /// not in the file is not written (the file only says what differs from
    /// the defaults, or what it already said).
    pub fn patch_toml(&self, src: &str) -> String {
        let flags = [
            ("option_as_meta", self.option_as_meta),
            ("app_first", self.app_first),
            ("osc52_write", self.osc52_write),
            ("copy_on_select", self.copy_on_select),
            ("steady_cursor", self.steady_cursor),
            ("reduced_motion", self.reduced_motion),
            ("high_contrast", self.high_contrast),
        ];
        // `(key, value, write even if the file lacks it)`.
        let mut wanted: Vec<(&str, String, bool)> =
            flags.iter().map(|(k, v)| (*k, v.to_string(), *v)).collect();
        if let Some(t) = &self.theme {
            wanted.push(("theme", format!("\"{t}\""), true));
        }
        if let Some(px) = self.font_px {
            wanted.push(("font_px", format!("{px}"), true));
        }
        if let Some(l) = self.latency {
            wanted.push(("latency", format!("\"{}\"", latency_word(l)), true));
        }
        let mut lines: Vec<String> = src.lines().map(str::to_string).collect();
        let first_table = lines
            .iter()
            .position(|l| l.trim_start().starts_with('['))
            .unwrap_or(lines.len());
        let mut added: Vec<String> = Vec::new();
        for (key, value, force) in wanted {
            let found = lines[..first_table].iter().position(|l| {
                let code = strip_comment(l);
                code.split_once('=')
                    .is_some_and(|(k, _)| unquote(k.trim()) == key)
            });
            match found {
                Some(i) => {
                    let comment = comment_at(&lines[i]).map(|c| lines[i][c..].to_string());
                    lines[i] = match comment {
                        Some(c) => format!("{key} = {value} {c}"),
                        None => format!("{key} = {value}"),
                    };
                }
                None if force => added.push(format!("{key} = {value}")),
                None => {}
            }
        }
        if !added.is_empty() {
            let at = lines[..first_table]
                .iter()
                .rposition(|l| !l.trim().is_empty())
                .map_or(0, |i| i + 1);
            let mut block = added;
            // Keep the file's blank line before its first table.
            if first_table < lines.len() && at == first_table {
                block.push(String::new());
            }
            lines.splice(at..at, block);
        }
        self.patch_registers(&mut lines);
        self.patch_themes(&mut lines);
        let mut out = lines.join("\n");
        out.push('\n');
        out
    }

    /// Replace the `[registers]` table of `lines` with this configuration's
    /// (dropping it when there are none), leaving every other line alone. A
    /// register's text is written as a JSON string on one line.
    fn patch_registers(&self, lines: &mut Vec<String>) {
        if let Some(start) = lines.iter().position(|l| l.trim() == "[registers]") {
            let end = lines[start + 1..]
                .iter()
                .position(|l| l.trim_start().starts_with('['))
                .map_or(lines.len(), |i| start + 1 + i);
            lines.drain(start..end);
            // The blank line that separated the table from what came before.
            if start > 0 && lines.get(start - 1).is_some_and(|l| l.trim().is_empty()) {
                lines.remove(start - 1);
            }
        }
        if self.registers.is_empty() {
            return;
        }
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push("[registers]".into());
        for (name, text) in &self.registers {
            let json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
            lines.push(format!("{} = {json}", crate::registers::key_of(*name)));
        }
    }

    /// Replace every `[theme.NAME]` table of `lines` with this configuration's
    /// custom themes, leaving every other line alone.
    fn patch_themes(&self, lines: &mut Vec<String>) {
        let mut i = 0;
        while i < lines.len() {
            if !lines[i].trim_start().starts_with("[theme.") {
                i += 1;
                continue;
            }
            let end = lines[i + 1..]
                .iter()
                .position(|l| l.trim_start().starts_with('['))
                .map_or(lines.len(), |k| i + 1 + k);
            lines.drain(i..end);
            // The blank line that separated the table from what came before.
            if i > 0 && lines.get(i - 1).is_some_and(|l| l.trim().is_empty()) {
                lines.remove(i - 1);
                i -= 1;
            }
        }
        for theme in &self.themes {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(format!("[theme.{}]", theme.name));
            lines.push(format!("base = \"{}\"", theme.base));
            for role in Role::ALL {
                if let Some((_, color)) = theme.colors.iter().find(|(r, _)| *r == role) {
                    lines.push(format!("{} = \"{}\"", role.key(), crate::theme::hex(*color)));
                }
            }
        }
    }

    /// Layer a URL fragment (`#a=1&b=0`, without the `#`) over `self`: only
    /// the keyboard flags it names change. Unknown names are ignored (the
    /// fragment is shared with other consumers, such as the pairing link).
    /// `osc52_write` is deliberately NOT readable from a URL: a link someone
    /// else crafted must not be able to let terminal output write the
    /// clipboard.
    pub fn with_fragment(mut self, fragment: &str) -> Self {
        for pair in fragment.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, "1"));
            let on = matches!(v, "1" | "true" | "on" | "yes");
            match k {
                "option_as_meta" => self.option_as_meta = on,
                "app_first" => self.app_first = on,
                _ => {}
            }
        }
        self
    }

    /// Layer `over` onto `self`: its true flags win and its keybinds follow
    /// ours (so a later source overrides an earlier chord for the same action).
    pub fn merged(mut self, over: &Self) -> Self {
        self.option_as_meta |= over.option_as_meta;
        self.app_first |= over.app_first;
        self.osc52_write |= over.osc52_write;
        self.copy_on_select |= over.copy_on_select;
        self.steady_cursor |= over.steady_cursor;
        self.reduced_motion |= over.reduced_motion;
        self.high_contrast |= over.high_contrast;
        self.theme = over.theme.clone().or(self.theme);
        self.font_px = over.font_px.or(self.font_px);
        self.latency = over.latency.or(self.latency);
        self.keybinds.extend(over.keybinds.iter().cloned());
        self.registers
            .extend(over.registers.iter().map(|(n, t)| (*n, t.clone())));
        for theme in &over.themes {
            self.themes.retain(|t| t.name != theme.name);
            self.themes.push(theme.clone());
        }
        self
    }

    /// Put this configuration into force. Returns what was refused, one line
    /// each, for the caller to show. The theme and font are applied to the app
    /// here; the font reaches the renderer through the shell's start-up, and
    /// the latency mode and Option-as-Meta (which the shell owns) through the
    /// shell as well.
    pub fn apply(&self, app: &mut App, gate: &mut ChordGate) -> Vec<String> {
        gate.set_option_as_meta(self.option_as_meta);
        app.osc52_write = self.osc52_write;
        app.copy_on_select = self.copy_on_select;
        app.cursor_blink = !self.steady_cursor;
        app.set_reduced_motion(self.reduced_motion);
        if let Some(t) = self
            .theme
            .as_deref()
            .and_then(|name| Theme::resolve(name, &self.themes))
        {
            app.theme = if self.high_contrast {
                t.high_contrast()
            } else {
                t
            };
        } else if self.high_contrast {
            app.theme = app.theme.high_contrast();
        }
        if let Some(px) = self.font_px {
            app.mono_px = px;
        }
        if let Some(l) = self.latency {
            app.note_latency(l);
        }
        let mut km = app.bindings().clone();
        km.app_first = self.app_first;
        app.set_keymap(km);
        let pairs: Vec<(&str, &str)> = self
            .keybinds
            .iter()
            .map(|(a, c)| (a.as_str(), c.as_str()))
            .collect();
        let report = app.apply_keybinds(&pairs);
        app.set_prefs(self.clone());
        report
            .errors
            .iter()
            .map(|e| match e {
                OverrideError::UnknownAction(id) => format!("keybinds: unknown action `{id}`"),
                OverrideError::BadChord { id, reason } => format!("keybinds: `{id}`: {reason}"),
            })
            .collect()
    }
}

/// A custom theme from its JSON object: `base` and `#rrggbb` role colours.
fn theme_from_json(name: &str, body: &serde_json::Value) -> Result<CustomTheme, String> {
    if let Some(why) = crate::theme::custom_name_problem(name) {
        return Err(format!("themes.{name}: {why}"));
    }
    let obj = body
        .as_object()
        .ok_or_else(|| format!("themes.{name}: expected an object"))?;
    let mut theme = CustomTheme {
        name: name.to_string(),
        base: "prism".into(),
        colors: Vec::new(),
    };
    for (key, value) in obj {
        let text = value
            .as_str()
            .ok_or_else(|| format!("themes.{name}.{key}: expected a string"))?;
        if key == "base" {
            if Theme::preset(text).is_none() {
                return Err(format!("themes.{name}: unknown base theme `{text}`"));
            }
            theme.base = text.to_string();
        } else if let Some(role) = Role::from_key(key) {
            let color = crate::theme::parse_hex(text)
                .ok_or_else(|| format!("themes.{name}.{key}: expected #rrggbb"))?;
            theme.colors.push((role, color));
        } else {
            return Err(format!("themes.{name}: unknown key `{key}`"));
        }
    }
    order_colors(&mut theme);
    Ok(theme)
}

/// A theme's colours in the builder's role order, whatever order they were
/// read in (a JSON object has none), so a saved theme compares equal to the
/// one that was saved.
fn order_colors(theme: &mut CustomTheme) {
    theme
        .colors
        .sort_by_key(|(role, _)| Role::ALL.iter().position(|r| r == role));
}

/// [`theme_from_json`]'s inverse.
fn theme_to_json(theme: &CustomTheme) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    o.insert("base".into(), theme.base.clone().into());
    for role in Role::ALL {
        if let Some((_, color)) = theme.colors.iter().find(|(r, _)| *r == role) {
            o.insert(role.key().into(), crate::theme::hex(*color).into());
        }
    }
    o.into()
}

/// Where the first unquoted `#` is.
fn comment_at(line: &str) -> Option<usize> {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '#' if !quoted => return Some(i),
            _ => {}
        }
    }
    None
}

/// The part of `line` before an unquoted `#`.
fn strip_comment(line: &str) -> &str {
    comment_at(line).map_or(line, |i| &line[..i])
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;

    #[test]
    fn toml_flags_keybinds_and_comments() {
        let c = ClientConfig::parse_toml(
            "# my seat\noption_as_meta = true\napp_first = false # keep programs first\n\n[keybinds]\ntoggle-sidebar = \"Ctrl Alt s\"\n\"split-right\" = \"Alt d\"\n",
        )
        .unwrap();
        assert!(c.option_as_meta && !c.app_first && !c.osc52_write && !c.copy_on_select);
        let t = ClientConfig::parse_toml(
            "copy_on_select = true\nsteady_cursor = true\nreduced_motion = true",
        )
        .unwrap();
        assert!(t.copy_on_select && t.steady_cursor && t.reduced_motion);
        assert_eq!(
            c.keybinds,
            vec![
                ("toggle-sidebar".to_string(), "Ctrl Alt s".to_string()),
                ("split-right".to_string(), "Alt d".to_string())
            ]
        );
    }

    #[test]
    fn the_theme_font_and_latency_parse_and_are_validated() {
        let c = ClientConfig::parse_toml("theme = \"nord\"\nfont_px = 15\nlatency = \"low\"\n")
            .unwrap();
        assert_eq!(
            (c.theme.as_deref(), c.font_px, c.latency),
            (Some("nord"), Some(15.0), Some(LatencyMode::LowLatency))
        );
        for (src, needle) in [
            ("theme = \"no-such\"", "line 1: unknown theme `no-such`"),
            ("theme = nord", "expected a quoted string"),
            ("font_px = 3", "outside"),
            ("font_px = big", "expected a number"),
            ("latency = \"warp\"", "unknown latency"),
        ] {
            let e = ClientConfig::parse_toml(src).unwrap_err();
            assert!(e.contains(needle), "{src:?} -> {e}");
        }
    }

    #[test]
    fn custom_themes_survive_a_save_and_a_load_and_may_be_the_chosen_theme() {
        let dusk = CustomTheme {
            name: "dusk".into(),
            base: "nord".into(),
            colors: vec![
                (Role::Bg0, thegn_gfx::Rgba::rgb8(1, 2, 3)),
                (Role::Accent, thegn_gfx::Rgba::rgb8(250, 100, 20)),
            ],
        };
        let cfg = ClientConfig {
            theme: Some("dusk".into()),
            themes: vec![dusk.clone()],
            ..ClientConfig::default()
        };
        let file = cfg.patch_toml("# mine
font_px = 15

[keybinds]
x = \"Ctrl y\"
");
        assert!(file.contains("[theme.dusk]\nbase = \"nord\"\nbg0 = \"#010203\"\naccent = \"#fa6414\""), "{file}");
        assert!(file.starts_with("# mine\nfont_px = 15\ntheme = \"dusk\"\n"), "{file}");
        let back = ClientConfig::parse_toml(&file).unwrap();
        assert_eq!((back.theme.as_deref(), &back.themes), (Some("dusk"), &vec![dusk.clone()]));
        assert_eq!(back.keybinds.len(), 1, "other tables are untouched");
        // Saving again replaces the table instead of adding a second.
        let again = cfg.patch_toml(&file);
        assert_eq!(again.matches("[theme.dusk]").count(), 1, "{again}");
        // Dropping the theme removes its table (and the blank line before it).
        let gone = ClientConfig { theme: Some("nord".into()), ..ClientConfig::default() }.patch_toml(&file);
        assert!(!gone.contains("[theme.") && !gone.contains("bg0"), "{gone}");
        assert!(ClientConfig::parse_toml(&gone).unwrap().themes.is_empty());
        // The JSON copy round-trips them in their own order.
        let json = ClientConfig::from_json(&cfg.to_json()).unwrap();
        assert_eq!(json.themes, vec![dusk]);
        // Two themes keep their order, and a table before another table works.
        let two = ClientConfig {
            themes: vec![
                CustomTheme { name: "a".into(), base: "prism".into(), colors: vec![] },
                CustomTheme { name: "b".into(), base: "nord".into(), colors: vec![(Role::Red, thegn_gfx::Rgba::rgb8(9, 9, 9))] },
            ],
            ..ClientConfig::default()
        };
        let text = two.patch_toml("[keybinds]\nq = \"Ctrl q\"\n");
        let parsed = ClientConfig::parse_toml(&text).unwrap();
        assert_eq!(parsed.themes, two.themes, "{text}");
        assert_eq!(parsed.keybinds.len(), 1);
    }

    #[test]
    fn bad_custom_themes_are_named_not_ignored() {
        for (src, needle) in [
            ("theme = \"mine\"", "line 1: unknown theme `mine`"),
            ("[theme.Mine]\nbase = \"nord\"", "lower-case"),
            ("[theme.prism]\nbase = \"nord\"", "built-in"),
            ("[theme.a]\n[theme.a]", "defined twice"),
            ("[theme.a]\nbase = \"nope\"", "unknown base theme"),
            ("[theme.a]\nbg0 = \"red\"", "#rrggbb"),
            ("[theme.a]\nbg0 = #123456", "#rrggbb"),
            ("[theme.a]\nscrim = \"#123456\"", "unknown theme key"),
            ("[theme.a]\njust words", "expected `key = value`"),
        ] {
            let e = ClientConfig::parse_toml(src).unwrap_err();
            assert!(e.contains(needle), "{src:?} -> {e}");
        }
        assert!(ClientConfig::from_json(r#"{"theme":"mine"}"#).is_err());
        assert!(ClientConfig::from_json(r#"{"themes":{"a":{"bg0":"nope"}}}"#).is_err());
        assert!(ClientConfig::from_json(r#"{"themes":{"a":{"base":"x"}}}"#).is_err());
        assert!(ClientConfig::from_json(r#"{"themes":{"A":{}}}"#).is_err());
        assert!(ClientConfig::from_json(r##"{"themes":{"a":{"bg0":"#123456"}},"theme":"a"}"##).is_ok());
    }

    #[test]
    fn a_later_source_overrides_a_custom_theme_of_the_same_name() {
        let theme = |color: u8| CustomTheme {
            name: "t".into(),
            base: "prism".into(),
            colors: vec![(Role::Red, thegn_gfx::Rgba::rgb8(color, 0, 0))],
        };
        let base = ClientConfig { themes: vec![theme(1)], ..ClientConfig::default() };
        let over = ClientConfig { themes: vec![theme(2)], ..ClientConfig::default() };
        assert_eq!(base.merged(&over).themes, vec![theme(2)]);
    }

    #[test]
    fn mistakes_are_reported_with_their_line() {
        for (src, needle) in [
            ("osc52_write = yes", "line 1: expected true or false"),
            ("\nbogus = true", "line 2: unknown key `bogus`"),
            ("[theme]", "unknown table"),
            ("[keybinds]\nx = Ctrl", "quoted string"),
            ("just words", "expected `key = value`"),
        ] {
            let e = ClientConfig::parse_toml(src).unwrap_err();
            assert!(e.contains(needle), "{src:?} -> {e}");
        }
        assert_eq!(
            ClientConfig::parse_toml("").unwrap(),
            ClientConfig::default()
        );
    }

    /// Text that breaks naive file formats: quotes, a hash, a backslash,
    /// newlines, a tab and non-ASCII.
    const AWKWARD: &str = "say \"hi\" # not a comment\\\n\ttabbed\nüñí ⚡";

    fn with_registers() -> ClientConfig {
        ClientConfig {
            registers: [('a', AWKWARD.to_string()), ('\"', "latest".to_string())]
                .into_iter()
                .collect(),
            ..ClientConfig::default()
        }
    }

    #[test]
    fn registers_survive_a_save_and_a_load_whatever_they_hold() {
        let cfg = with_registers();
        let file = cfg.patch_toml("");
        assert!(file.contains("[registers]"), "{file}");
        assert_eq!(
            file.lines().filter(|l| l.contains("tabbed")).count(),
            1,
            "a register is one line: {file}"
        );
        let back = ClientConfig::parse_toml(&file).unwrap();
        assert_eq!(back.registers, cfg.registers);
        assert_eq!(back.registers[&'a'], AWKWARD);
    }

    #[test]
    fn saving_registers_leaves_the_rest_of_the_file_alone_and_replaces_its_own_table() {
        let src = "# my settings\ntheme = \"nord\" # keep\n\n[keybinds]\nx = \"Ctrl y\"\n\n[registers]\na = \"old\"\nb = \"gone\"\n";
        let cfg = ClientConfig {
            registers: [('a', "new".to_string())].into_iter().collect(),
            theme: Some("nord".into()),
            ..ClientConfig::default()
        };
        let out = cfg.patch_toml(src);
        assert!(out.starts_with("# my settings\ntheme = \"nord\" # keep\n"), "{out}");
        assert!(out.contains("[keybinds]\nx = \"Ctrl y\""), "{out}");
        assert_eq!(out.matches("[registers]").count(), 1, "{out}");
        assert!(out.contains("a = \"new\"") && !out.contains("old") && !out.contains("gone"), "{out}");
        let back = ClientConfig::parse_toml(&out).unwrap();
        assert_eq!(back.registers, cfg.registers);
        assert_eq!(back.keybinds.len(), 1);
    }

    #[test]
    fn clearing_every_register_removes_the_table() {
        let file = with_registers().patch_toml("theme = \"nord\"\n");
        let out = ClientConfig::default().patch_toml(&file);
        assert!(!out.contains("[registers]") && !out.contains("tabbed"), "{out}");
        assert!(out.contains("theme"), "{out}");
    }

    #[test]
    fn a_register_table_before_other_tables_still_round_trips() {
        let src = "[registers]\na = \"x\"\n\n[keybinds]\nq = \"Ctrl q\"\n";
        let cfg = ClientConfig::parse_toml(src).unwrap();
        let out = cfg.patch_toml(src);
        let back = ClientConfig::parse_toml(&out).unwrap();
        assert_eq!((back.registers, back.keybinds), (cfg.registers, cfg.keybinds));
    }

    #[test]
    fn bad_register_files_are_named_not_ignored() {
        for (src, needle) in [
            ("[registers]\nzz = \"x\"", "a register is"),
            ("[registers]\na = unquoted", "quoted string"),
            ("[registers]\n+ = \"x\"", "a register is"),
            ("[registers]\njust words", "expected"),
        ] {
            let e = ClientConfig::parse_toml(src).unwrap_err();
            assert!(e.contains(needle), "{src:?} -> {e}");
        }
        let huge = format!("[registers]\na = \"{}\"", "x".repeat(crate::registers::MAX_BYTES + 1));
        assert!(ClientConfig::parse_toml(&huge).unwrap_err().contains("too large"));
        assert!(ClientConfig::from_json(r#"{"registers":{"nope":"x"}}"#).is_err());
        assert!(ClientConfig::from_json(r#"{"registers":{"a":1}}"#).is_err());
    }

    #[test]
    fn a_later_source_overrides_a_register_and_keeps_the_others() {
        let base = with_registers();
        let over = ClientConfig {
            registers: [('a', "mine".to_string())].into_iter().collect(),
            ..ClientConfig::default()
        };
        let merged = base.merged(&over);
        assert_eq!(merged.registers[&'a'], "mine");
        assert_eq!(merged.registers[&'"'], "latest");
    }

    #[test]
    fn a_hash_inside_a_chord_is_not_a_comment() {
        let c = ClientConfig::parse_toml("[keybinds]\nx = \"Ctrl #\"").unwrap();
        assert_eq!(c.keybinds[0].1, "Ctrl #");
    }

    #[test]
    fn json_and_fragment_sources() {
        let c =
            ClientConfig::from_json(r#"{"app_first":true,"keybinds":{"toggle-sidebar":"Alt s"}}"#)
                .unwrap();
        assert!(c.app_first && c.keybinds.len() == 1);
        assert!(ClientConfig::from_json("[1]").is_err());
        assert!(ClientConfig::from_json(r#"{"nope":1}"#).is_err());
        let f = c.with_fragment("token=abc&osc52_write=1&app_first=0&option_as_meta");
        assert!(!f.osc52_write, "a link cannot enable clipboard writes");
        assert!(!f.app_first && f.option_as_meta, "{f:?}");
    }

    #[test]
    fn json_round_trips_every_setting() {
        let c = ClientConfig {
            option_as_meta: true,
            app_first: true,
            osc52_write: false,
            copy_on_select: true,
            steady_cursor: true,
            reduced_motion: false,
            high_contrast: true,
            theme: Some("dracula".into()),
            font_px: Some(16.0),
            latency: Some(LatencyMode::PowerSaver),
            keybinds: vec![("toggle-sidebar".into(), "Alt s".into())],
            registers: [('a', "line one\nline \"two\" # \\".to_string())]
                .into_iter()
                .collect(),
            themes: vec![crate::theme::CustomTheme {
                name: "dusk".into(),
                base: "nord".into(),
                colors: vec![
                    (Role::Bg0, thegn_gfx::Rgba::rgb8(1, 2, 3)),
                    (Role::Accent, thegn_gfx::Rgba::rgb8(250, 100, 20)),
                ],
            }],
        };
        assert_eq!(ClientConfig::from_json(&c.to_json()).unwrap(), c);
        assert_eq!(
            ClientConfig::from_json(&ClientConfig::default().to_json()).unwrap(),
            ClientConfig::default()
        );
        assert!(ClientConfig::from_json(r#"{"theme":"nope"}"#).is_err());
        assert!(ClientConfig::from_json(r#"{"font_px":"big"}"#).is_err());
    }

    #[test]
    fn defaults_keep_programs_in_charge() {
        let d = ClientConfig::default();
        assert!(!d.osc52_write && !d.app_first && !d.option_as_meta);
        assert!(d.theme.is_none() && d.font_px.is_none() && d.latency.is_none());
    }

    #[test]
    fn a_later_source_wins_the_choices_and_only_turns_flags_on() {
        let file = ClientConfig {
            theme: Some("nord".into()),
            font_px: Some(12.0),
            app_first: true,
            high_contrast: true,
            ..ClientConfig::default()
        };
        let flags = ClientConfig {
            theme: Some("dracula".into()),
            ..ClientConfig::default()
        };
        let m = file.merged(&flags);
        assert_eq!(
            (m.theme.as_deref(), m.font_px, m.app_first),
            (Some("dracula"), Some(12.0), true)
        );
    }

    #[test]
    fn patching_edits_in_place_and_keeps_comments_keybinds_and_order() {
        let src = "# my seat\noption_as_meta = true # macOS\ntheme = \"nord\"\n\n[keybinds]\ntoggle-sidebar = \"Ctrl Alt s\"\n";
        let cfg = ClientConfig {
            option_as_meta: false,
            app_first: true,
            high_contrast: true,
            theme: Some("dracula".into()),
            font_px: Some(15.0),
            latency: Some(LatencyMode::LowLatency),
            keybinds: vec![("toggle-sidebar".into(), "Ctrl Alt s".into())],
            ..ClientConfig::default()
        };
        let out = cfg.patch_toml(src);
        let want = "# my seat\noption_as_meta = false # macOS\ntheme = \"dracula\"\napp_first = true\nhigh_contrast = true\nfont_px = 15\nlatency = \"low\"\n\n[keybinds]\ntoggle-sidebar = \"Ctrl Alt s\"\n";
        assert_eq!(out, want);
        // The patched file reads back as the configuration.
        assert_eq!(ClientConfig::parse_toml(&out).unwrap(), cfg);
        // Patching twice changes nothing.
        assert_eq!(cfg.patch_toml(&out), out);
    }

    #[test]
    fn a_switch_that_is_off_and_absent_is_not_written_and_an_empty_file_gets_a_block() {
        let off = ClientConfig::default();
        assert_eq!(off.patch_toml(""), "\n", "nothing to say");
        let cfg = ClientConfig {
            copy_on_select: true,
            theme: Some("nord".into()),
            ..ClientConfig::default()
        };
        let out = cfg.patch_toml("");
        assert_eq!(out, "copy_on_select = true\ntheme = \"nord\"\n");
        // A file with only a table gets the block above it, with a blank line between.
        let out = cfg.patch_toml("[keybinds]\nx = \"Alt x\"\n");
        assert_eq!(
            out,
            "copy_on_select = true\ntheme = \"nord\"\n\n[keybinds]\nx = \"Alt x\"\n"
        );
        // A key the file already had is rewritten even when it turned off.
        let was_on = "app_first = true\n";
        assert_eq!(
            ClientConfig::default().patch_toml(was_on),
            "app_first = false\n"
        );
    }

    #[test]
    fn apply_reaches_the_app_the_gate_and_reports_refusals() {
        let mut app = App::new(Theme::default(), true);
        let mut gate = ChordGate::default();
        let cfg = ClientConfig {
            option_as_meta: true,
            app_first: true,
            osc52_write: true,
            copy_on_select: true,
            steady_cursor: true,
            reduced_motion: true,
            high_contrast: true,
            theme: Some("nord".into()),
            font_px: Some(17.0),
            latency: Some(LatencyMode::LowLatency),
            keybinds: vec![
                ("toggle-sidebar".into(), "Ctrl Alt s".into()),
                ("no-such-action".into(), "x".into()),
            ],
            registers: Default::default(),
            themes: Vec::new(),
        };
        let problems = cfg.apply(&mut app, &mut gate);
        assert!(
            app.reduced_motion(),
            "the preference reaches the app's motion"
        );
        assert!(app.osc52_write && app.bindings().app_first);
        assert!(
            app.copy_on_select && !app.cursor_blink,
            "the terminal prefs reach the app"
        );
        assert_eq!((app.theme.name.as_str(), app.mono_px), ("nord", 17.0));
        assert!(
            crate::ui::tokens::worst_contrast(
                app.theme.text,
                &[
                    app.theme.bg0,
                    app.theme.bg1,
                    app.theme.panel,
                    app.theme.panel2
                ]
            ) >= 7.0 - 0.01
        );
        assert_eq!(app.surfaces.latency, LatencyMode::LowLatency);
        assert_eq!(
            app.surfaces.prefs, cfg,
            "what is persisted later starts from what was applied"
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("no-such-action"));
        // The overridden binding is in force.
        assert!(app.bindings().app_first);
    }
}
