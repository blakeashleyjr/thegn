//! Monitor preferences: the per-tab toggles, and their round trip through the
//! client-preferences document ([`crate::client_prefs`], `monitor` group).
//!
//! Keys are namespaced `<tab-slug>.<field>` under the `monitor` scope, and every
//! slug comes from a `key()` method rather than a display label — so renaming a
//! tab, a window, or a scale in the UI can never orphan what a user saved.
//! Unknown or malformed values fall back to the default instead of erroring: a
//! preference file is a convenience, not a contract. Keys this build does not
//! write are kept in the document, so another client's toggles survive.
//! A tab's style, scale and window are saved only while they differ from the
//! `[monitor]` defaults, so editing those defaults still reaches every tab the
//! user never touched.

use std::collections::BTreeMap;

use super::{GraphStyle, MonitorTab, ProcSort, TabPrefs};
use crate::telemetry::{ScaleMode, Window, WindowLadder};

/// Every tab's toggles plus the cross-tab ones.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorPrefs {
    per_tab: [TabPrefs; MonitorTab::ALL.len()],
    tab_kv: [BTreeMap<String, String>; MonitorTab::ALL.len()],
    /// The `[`/`]` rungs, from `[monitor] window_ladder`.
    ///
    /// Config-derived, so deliberately **absent from [`Self::entries`]**:
    /// `load` layers the DB over config, so persisting this would let a stale
    /// row outvote a later `config.toml` edit — the edit would appear to do
    /// nothing.
    ladder: WindowLadder,
    /// The per-tab defaults `[monitor]` seeds. Config-derived and not
    /// persisted, like `ladder`. A tab field equal to it counts as "not
    /// chosen": [`Self::entries`] skips it, so a later `config.toml` edit
    /// still reaches that tab.
    base: TabPrefs,
    pub proc_sort: ProcSort,
    pub proc_desc: bool,
    /// Group the Processes list by the sampled parent chain.
    pub proc_tree: bool,
    /// The tab the monitor reopens on.
    pub last_tab: MonitorTab,
}

fn valid_kv_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl Default for MonitorPrefs {
    fn default() -> Self {
        MonitorPrefs {
            per_tab: [TabPrefs::default(); MonitorTab::ALL.len()],
            tab_kv: std::array::from_fn(|_| BTreeMap::new()),
            ladder: WindowLadder::default_ladder(),
            base: TabPrefs::default(),
            proc_sort: ProcSort::default(),
            // Descending: the point of the Processes tab is the heaviest
            // process, not the lightest.
            proc_desc: true,
            // Flat by default: the tree view is opt-in, since the flat top-N is
            // the fastest answer to "what is eating the box".
            proc_tree: false,
            last_tab: MonitorTab::default(),
        }
    }
}

impl MonitorPrefs {
    /// Defaults seeded from config. `[monitor]` supplies the ladder plus the
    /// starting window, style and scale for every tab; per-tab overrides layer
    /// on top from the DB.
    pub fn from_config(cfg: &thegn_core::config::MonitorConfig) -> MonitorPrefs {
        let ladder = WindowLadder::parse(&cfg.window_ladder);
        let base = config_base(cfg, &ladder);
        MonitorPrefs {
            per_tab: [base; MonitorTab::ALL.len()],
            ladder,
            base,
            ..Default::default()
        }
    }

    /// Re-apply an edited `[monitor]` section (the config-reload Monitor hook).
    ///
    /// The ladder follows `new`. A tab whose style, scale or window still
    /// equals the OLD config's default follows the new default; a value the
    /// user picked (a key press, or a DB-persisted pref) is kept. Every window
    /// then re-snaps onto the new ladder, so `[`/`]` start from a rung. Pure:
    /// nothing is persisted here.
    pub fn reapply_config(
        &mut self,
        old: &thegn_core::config::MonitorConfig,
        new: &thegn_core::config::MonitorConfig,
    ) {
        let old_base = config_base(old, &WindowLadder::parse(&old.window_ladder));
        let ladder = WindowLadder::parse(&new.window_ladder);
        let new_base = config_base(new, &ladder);
        for tab in &mut self.per_tab {
            if tab.style == old_base.style {
                tab.style = new_base.style;
            }
            if tab.scale == old_base.scale {
                tab.scale = new_base.scale;
            }
            if tab.window == old_base.window {
                tab.window = new_base.window;
            }
        }
        self.ladder = ladder;
        self.base = new_base;
        self.snap_windows();
    }

    /// Snap every tab's window onto the current ladder, so `[`/`]` start from
    /// a rung.
    fn snap_windows(&mut self) {
        for tab in &mut self.per_tab {
            tab.window = self.ladder.nearest(tab.window);
        }
    }

    #[allow(dead_code)] // first readers are the Phase-2 tab lanes (THE-836 F6c)
    pub fn kv(&self, t: MonitorTab, name: &str) -> Option<&str> {
        self.tab_kv[t.index()].get(name).map(String::as_str)
    }

    #[allow(dead_code)] // first writers are the Phase-2 tab lanes (THE-836 F6c)
    pub fn set_kv(&mut self, t: MonitorTab, name: &str, value: &str) -> bool {
        if !valid_kv_name(name) || value.len() > 128 {
            return false;
        }
        let values = &mut self.tab_kv[t.index()];
        if !values.contains_key(name) && values.len() >= 16 {
            return false;
        }
        values.insert(name.to_string(), value.to_string());
        true
    }

    pub fn tab(&self, t: MonitorTab) -> TabPrefs {
        self.per_tab[t.index()]
    }

    pub fn tab_mut(&mut self, t: MonitorTab) -> &mut TabPrefs {
        &mut self.per_tab[t.index()]
    }

    #[allow(dead_code)] // read by tests; the key handlers go through widen/narrow
    pub fn ladder(&self) -> &WindowLadder {
        &self.ladder
    }

    /// Widen `t`'s window one rung.
    ///
    /// A method rather than an exposed ladder because `tab_mut` borrows `self`
    /// mutably — a caller reading `self.ladder` alongside it would not
    /// borrow-check.
    pub fn widen(&mut self, t: MonitorTab) {
        let next = self.ladder.wider(self.tab(t).window);
        self.tab_mut(t).window = next;
    }

    /// Narrow `t`'s window one rung.
    pub fn narrow(&mut self, t: MonitorTab) {
        let next = self.ladder.narrower(self.tab(t).window);
        self.tab_mut(t).window = next;
    }

    /// Fold one persisted `(key, value)` pair in. Unrecognized keys are ignored
    /// so an older or newer thegn's leftovers can't break startup.
    pub fn apply(&mut self, key: &str, value: &str) {
        match key {
            "proc_sort" => {
                if let Some(s) = ProcSort::from_key(value) {
                    self.proc_sort = s;
                }
            }
            "proc_desc" => self.proc_desc = value == "1",
            "proc_tree" => self.proc_tree = value == "1",
            "last_tab" => {
                if let Some(t) = MonitorTab::from_key(value) {
                    self.last_tab = t;
                }
            }
            _ => {
                let Some((tab, field)) = key.split_once('.') else {
                    return;
                };
                let Some(tab) = MonitorTab::from_key(tab) else {
                    return;
                };
                match field {
                    "style" => {
                        if let Some(v) = GraphStyle::from_key(value) {
                            self.tab_mut(tab).style = v;
                        }
                    }
                    "scale" => {
                        if let Some(v) = ScaleMode::from_key(value) {
                            self.tab_mut(tab).scale = v;
                        }
                    }
                    "window" => {
                        if let Some(v) = Window::from_key(value) {
                            self.tab_mut(tab).window = v;
                        }
                    }
                    field if field.starts_with("kv.") => {
                        self.set_kv(tab, &field[3..], value);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Every `(key, value)` pair to persist: the cross-tab toggles, each tab's
    /// kv, and only the tab fields that differ from the config defaults.
    pub fn entries(&self) -> Vec<(String, String)> {
        let mut out = vec![
            ("proc_sort".into(), self.proc_sort.key().to_string()),
            (
                "proc_desc".into(),
                if self.proc_desc { "1" } else { "0" }.into(),
            ),
            (
                "proc_tree".into(),
                if self.proc_tree { "1" } else { "0" }.into(),
            ),
            ("last_tab".into(), self.last_tab.key().to_string()),
        ];
        for t in MonitorTab::ALL {
            let p = self.tab(t);
            if p.style != self.base.style {
                out.push((format!("{}.style", t.key()), p.style.key().into()));
            }
            if p.scale != self.base.scale {
                out.push((format!("{}.scale", t.key()), p.scale.key().into()));
            }
            if p.window != self.base.window {
                // `key()` already yields an owned String now that a window is a
                // duration rather than a `&'static str` variant.
                out.push((format!("{}.window", t.key()), p.window.key()));
            }
            out.extend(
                self.tab_kv[t.index()]
                    .iter()
                    .map(|(name, value)| (format!("{}.kv.{name}", t.key()), value.clone())),
            );
        }
        out
    }

    /// The tab-field keys [`Self::entries`] skips because their value equals
    /// the config default. [`persist`] removes them from the document, so a
    /// row left by an older build (which saved every field) or by a toggle
    /// cycled back to the default stops outvoting config.
    fn defaulted_keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        for t in MonitorTab::ALL {
            let p = self.tab(t);
            if p.style == self.base.style {
                out.push(format!("{}.style", t.key()));
            }
            if p.scale == self.base.scale {
                out.push(format!("{}.scale", t.key()));
            }
            if p.window == self.base.window {
                out.push(format!("{}.window", t.key()));
            }
        }
        out
    }
}

/// The per-tab defaults `[monitor]` seeds, with the configured window snapped
/// onto `ladder` so `[`/`]` always start from a rung they can walk rather than
/// from a value between two.
fn config_base(cfg: &thegn_core::config::MonitorConfig, ladder: &WindowLadder) -> TabPrefs {
    let window = Window::from_key(&cfg.default_window)
        .map(|w| ladder.nearest(w))
        .unwrap_or_else(|| ladder.nearest(Window::DEFAULT));
    TabPrefs {
        style: GraphStyle::from_key(&cfg.default_style).unwrap_or_default(),
        scale: ScaleMode::from_key(&cfg.default_scale).unwrap_or_default(),
        window,
    }
}

/// Read the saved preferences, layered over the config defaults. A window saved
/// under a different ladder snaps onto the current one.
pub(crate) fn load(cfg: &thegn_core::config::MonitorConfig) -> MonitorPrefs {
    let mut prefs = MonitorPrefs::from_config(cfg);
    crate::client_prefs::read(|saved| {
        for (k, v) in saved.monitor.entries() {
            prefs.apply(k, v);
        }
    });
    prefs.snap_windows();
    prefs
}

/// Write the preferences back. The change lands in the in-memory document at
/// once and is written off the event loop by the preferences writer.
///
/// Best-effort: a preference is a convenience, and a failed write must never
/// interrupt the user's keystroke.
pub(crate) fn persist(prefs: &MonitorPrefs) {
    let entries = prefs.entries();
    let defaulted = prefs.defaulted_keys();
    crate::client_prefs::update(|saved| {
        // Remove first: `merge` refuses new keys once the table is full.
        for key in &defaulted {
            saved.monitor.remove(key);
        }
        saved.monitor.merge(entries);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_round_trip_through_their_entries() {
        let mut p = MonitorPrefs::default();
        p.tab_mut(MonitorTab::Cpu).style = GraphStyle::Line;
        p.tab_mut(MonitorTab::Cpu).window = Window::from_secs(3600);
        p.tab_mut(MonitorTab::Network).scale = ScaleMode::Log;
        p.proc_sort = ProcSort::Rss;
        p.proc_desc = false;
        p.last_tab = MonitorTab::Disk;

        let mut back = MonitorPrefs::default();
        for (k, v) in p.entries() {
            back.apply(&k, &v);
        }
        assert_eq!(back, p);
    }

    #[test]
    fn a_toggle_is_scoped_to_its_own_tab() {
        // Changing CPU's style must not silently restyle every other tab.
        let mut p = MonitorPrefs::default();
        p.tab_mut(MonitorTab::Cpu).style = GraphStyle::Spark;
        assert_eq!(p.tab(MonitorTab::Cpu).style, GraphStyle::Spark);
        assert_eq!(p.tab(MonitorTab::Memory).style, GraphStyle::Area);
    }

    #[test]
    fn unknown_and_malformed_keys_are_ignored() {
        // Leftovers from a different thegn version must not break startup or
        // corrupt a valid preference.
        let mut p = MonitorPrefs::default();
        let before = p.clone();
        for (k, v) in [
            ("nonsense", "1"),
            ("cpu.nonsense", "1"),
            ("nosuchtab.style", "line"),
            ("cpu.style", "not-a-style"),
            ("cpu.window", "17 fortnights"),
            ("proc_sort", "by-vibes"),
            ("last_tab", "atlantis"),
            ("", ""),
        ] {
            p.apply(k, v);
        }
        assert_eq!(p, before);
    }

    #[test]
    fn config_defaults_seed_every_tab() {
        let cfg = thegn_core::config::MonitorConfig {
            default_style: "line".into(),
            default_scale: "log".into(),
            default_window: "10m".into(),
            ..Default::default()
        };
        let p = MonitorPrefs::from_config(&cfg);
        for t in MonitorTab::ALL {
            assert_eq!(p.tab(t).style, GraphStyle::Line, "{t:?}");
            assert_eq!(p.tab(t).scale, ScaleMode::Log, "{t:?}");
            assert_eq!(p.tab(t).window, Window::from_secs(600), "{t:?}");
        }
        // Descending by default — the heaviest process is the point.
        assert!(p.proc_desc);
        // A nonsense config value falls back rather than refusing to start.
        let bad = thegn_core::config::MonitorConfig {
            default_style: "hologram".into(),
            ..Default::default()
        };
        assert_eq!(
            MonitorPrefs::from_config(&bad).tab(MonitorTab::Cpu).style,
            GraphStyle::Area
        );
    }

    #[test]
    fn the_window_ladder_comes_from_config() {
        let cfg = thegn_core::config::MonitorConfig {
            window_ladder: vec!["1m".into(), "1h".into(), "12h".into()],
            default_window: "1m".into(),
            ..Default::default()
        };
        let mut p = MonitorPrefs::from_config(&cfg);
        assert_eq!(p.tab(MonitorTab::Cpu).window, Window::from_secs(60));
        p.widen(MonitorTab::Cpu);
        assert_eq!(p.tab(MonitorTab::Cpu).window, Window::from_secs(3600));
        p.widen(MonitorTab::Cpu);
        assert_eq!(p.tab(MonitorTab::Cpu).window, Window::from_secs(43_200));
        // Saturating at the configured top, not wrapping to the bottom.
        p.widen(MonitorTab::Cpu);
        assert_eq!(p.tab(MonitorTab::Cpu).window, Window::from_secs(43_200));
        // And a rung the ladder does NOT carry is unreachable by key.
        assert!(!p.ladder().contains(Window::from_secs(600)));
    }

    #[test]
    fn the_shipped_default_reaches_a_day() {
        // The requirement, pinned where a config edit would break it.
        let p = MonitorPrefs::from_config(&thegn_core::config::MonitorConfig::default());
        assert!(p.ladder().contains(Window::from_secs(86_400)));
        assert!(!p.ladder().contains(Window::EVERYTHING));
        // The shipped default window must itself be a rung, or the first
        // `[`/`]` press would visibly snap somewhere the user didn't ask for.
        let w = p.tab(MonitorTab::Cpu).window;
        assert!(p.ladder().contains(w), "default {w} is off-ladder");
    }

    #[test]
    fn a_configured_default_off_the_ladder_snaps_onto_it() {
        // `2m` was the old shipped default and is no longer a rung; an upgraded
        // config must land somewhere the keys can walk from.
        let cfg = thegn_core::config::MonitorConfig {
            default_window: "2m".into(),
            ..Default::default()
        };
        let p = MonitorPrefs::from_config(&cfg);
        let w = p.tab(MonitorTab::Cpu).window;
        assert!(p.ladder().contains(w), "{w} is off-ladder");
        assert_eq!(w, Window::from_secs(60), "2m should snap to the nearer 1m");
    }

    #[test]
    fn a_junk_ladder_falls_back_rather_than_disabling_the_keys() {
        let cfg = thegn_core::config::MonitorConfig {
            window_ladder: vec!["17 fortnights".into(), "banana".into()],
            ..Default::default()
        };
        let p = MonitorPrefs::from_config(&cfg);
        assert!(p.ladder().windows().len() > 1, "keys must stay usable");
    }

    #[test]
    fn the_ladder_is_not_persisted_so_config_edits_still_win() {
        // `load` layers the DB over config. If the ladder round-tripped through
        // `entries`, a stale row would outvote a later `config.toml` edit and
        // the edit would appear to do nothing.
        let p = MonitorPrefs::from_config(&thegn_core::config::MonitorConfig {
            window_ladder: vec!["1m".into(), "1h".into()],
            ..Default::default()
        });
        assert!(
            !p.entries().iter().any(|(k, _)| k.contains("ladder")),
            "the ladder must not be persisted: {:?}",
            p.entries()
        );
    }

    #[test]
    fn an_off_ladder_saved_window_is_kept_not_discarded() {
        // A preference saved under a wider ladder is still a valid window:
        // `apply` keeps it as is, and `load` snaps it once every key is in.
        let mut p = MonitorPrefs::from_config(&thegn_core::config::MonitorConfig {
            window_ladder: vec!["1m".into(), "1h".into()],
            ..Default::default()
        });
        p.apply("cpu.window", "10m");
        assert_eq!(p.tab(MonitorTab::Cpu).window, Window::from_secs(600));
        p.widen(MonitorTab::Cpu);
        assert_eq!(p.tab(MonitorTab::Cpu).window, Window::from_secs(3600));
    }

    fn mcfg(
        ladder: &[&str],
        window: &str,
        style: &str,
        scale: &str,
    ) -> thegn_core::config::MonitorConfig {
        let base = thegn_core::config::MonitorConfig::default();
        thegn_core::config::MonitorConfig {
            window_ladder: if ladder.is_empty() {
                base.window_ladder.clone()
            } else {
                ladder.iter().map(|s| (*s).to_string()).collect()
            },
            default_window: window.into(),
            default_style: style.into(),
            default_scale: scale.into(),
            ..base
        }
    }

    #[test]
    fn reapply_config_follows_unchanged_defaults_and_keeps_user_choices() {
        let old = mcfg(&[], "1m", "area", "window");
        let new = mcfg(&[], "1m", "line", "log");
        let mut p = MonitorPrefs::from_config(&old);
        // The user picked a style on CPU and a scale on Memory.
        p.tab_mut(MonitorTab::Cpu).style = GraphStyle::Spark;
        p.tab_mut(MonitorTab::Memory).scale = ScaleMode::Fixed;
        p.last_tab = MonitorTab::Disk;
        p.reapply_config(&old, &new);
        // Kept: the user-changed values.
        assert_eq!(p.tab(MonitorTab::Cpu).style, GraphStyle::Spark);
        assert_eq!(p.tab(MonitorTab::Memory).scale, ScaleMode::Fixed);
        // Followed: the unchanged defaults.
        assert_eq!(p.tab(MonitorTab::Cpu).scale, ScaleMode::Log);
        assert_eq!(p.tab(MonitorTab::Memory).style, GraphStyle::Line);
        assert_eq!(p.tab(MonitorTab::Network).style, GraphStyle::Line);
        assert_eq!(p.tab(MonitorTab::Network).scale, ScaleMode::Log);
        // Cross-tab prefs are untouched.
        assert_eq!(p.last_tab, MonitorTab::Disk);
    }

    #[test]
    fn reapply_config_moves_an_unchanged_default_window() {
        let old = mcfg(&["1m", "10m", "1h"], "1m", "area", "window");
        let new = mcfg(&["1m", "10m", "1h"], "10m", "area", "window");
        let mut p = MonitorPrefs::from_config(&old);
        p.tab_mut(MonitorTab::Cpu).window = Window::from_secs(3600);
        p.reapply_config(&old, &new);
        assert_eq!(p.tab(MonitorTab::Cpu).window, Window::from_secs(3600));
        assert_eq!(p.tab(MonitorTab::Memory).window, Window::from_secs(600));
    }

    #[test]
    fn reapply_config_snaps_windows_onto_a_shrunk_ladder() {
        let old = mcfg(&["1m", "10m", "1h", "12h"], "1m", "area", "window");
        let new = mcfg(&["1m", "1h"], "1m", "area", "window");
        let mut p = MonitorPrefs::from_config(&old);
        // A user-chosen 12h rung no longer exists: snap to the nearest rung.
        p.tab_mut(MonitorTab::Cpu).window = Window::from_secs(43_200);
        p.reapply_config(&old, &new);
        let cpu = p.tab(MonitorTab::Cpu).window;
        assert!(p.ladder().contains(cpu), "{cpu} is off-ladder");
        assert_eq!(cpu, Window::from_secs(3600));
        assert!(!p.ladder().contains(Window::from_secs(600)));
        for t in MonitorTab::ALL {
            assert!(p.ladder().contains(p.tab(t).window), "{t:?}");
        }
    }

    #[test]
    fn reapply_config_with_an_empty_ladder_falls_back_to_the_default() {
        let old = mcfg(&["1m", "1h"], "1m", "area", "window");
        let mut new = mcfg(&[], "1m", "area", "window");
        new.window_ladder = Vec::new();
        let mut p = MonitorPrefs::from_config(&old);
        p.reapply_config(&old, &new);
        assert_eq!(p.ladder(), &WindowLadder::default_ladder());
        assert!(p.ladder().windows().len() > 1, "keys must stay usable");
        for t in MonitorTab::ALL {
            assert!(p.ladder().contains(p.tab(t).window), "{t:?}");
        }
    }

    #[test]
    fn reapply_config_with_no_change_is_a_no_op() {
        let cfg = mcfg(&[], "1m", "line", "log");
        let mut p = MonitorPrefs::from_config(&cfg);
        p.tab_mut(MonitorTab::Cpu).style = GraphStyle::Spark;
        let before = p.clone();
        p.reapply_config(&cfg, &cfg);
        assert_eq!(p, before);
    }

    #[test]
    fn tab_kv_round_trips_through_entries() {
        let mut prefs = MonitorPrefs::default();
        assert!(prefs.set_kv(MonitorTab::Cpu, "heatmap", "compact"));
        assert!(prefs.set_kv(MonitorTab::Memory, "unit", "gib"));
        let mut back = MonitorPrefs::default();
        for (key, value) in prefs.entries() {
            back.apply(&key, &value);
        }
        assert_eq!(back, prefs);
        assert_eq!(back.kv(MonitorTab::Cpu, "heatmap"), Some("compact"));
        assert_eq!(back.kv(MonitorTab::Memory, "unit"), Some("gib"));
    }

    #[test]
    fn tab_kv_is_scoped_and_validated() {
        let mut prefs = MonitorPrefs::default();
        assert!(prefs.set_kv(MonitorTab::Cpu, "valid_name9", "ok"));
        assert_eq!(prefs.kv(MonitorTab::Memory, "valid_name9"), None);
        for name in ["Bad-Name", "", "abcdefghijklmnopqrstuvwxyz1234567"] {
            assert!(!prefs.set_kv(MonitorTab::Cpu, name, "x"));
        }
        assert!(!prefs.set_kv(MonitorTab::Cpu, "long", &"x".repeat(129)));
        for i in 0..15 {
            assert!(prefs.set_kv(MonitorTab::Cpu, &format!("n{i}"), "v"));
        }
        assert!(!prefs.set_kv(MonitorTab::Cpu, "seventeenth", "v"));
        let before = prefs.clone();
        for (key, value) in [
            ("cpu.kv.Bad-Name", "x"),
            ("cpu.kv.", "x"),
            (
                "cpu.kv.long",
                "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            ),
            ("cpu.kvx", "x"),
            ("cpu.kv", "x"),
            ("cpu.kv.seventeenth", "v"),
        ] {
            prefs.apply(key, value);
        }
        assert_eq!(prefs, before);
    }

    #[test]
    fn persist_then_load_restores_the_toggles_over_config_defaults() {
        crate::client_prefs::reset_for_test();
        let cfg = thegn_core::config::MonitorConfig::default();
        let mut p = MonitorPrefs::from_config(&cfg);
        p.tab_mut(MonitorTab::Cpu).style = GraphStyle::Line;
        p.proc_desc = false;
        p.last_tab = MonitorTab::Disk;
        persist(&p);
        assert_eq!(load(&cfg), p);
        crate::client_prefs::reset_for_test();
    }

    #[test]
    fn only_changed_tab_fields_are_persisted() {
        let mut p = MonitorPrefs::from_config(&mcfg(&[], "5m", "area", "window"));
        p.tab_mut(MonitorTab::Cpu).style = GraphStyle::Line;
        let fields: Vec<_> = p
            .entries()
            .into_iter()
            .filter(|(k, _)| k.contains('.'))
            .collect();
        assert_eq!(fields, [("cpu.style".to_string(), "line".to_string())]);
    }

    #[test]
    fn a_default_window_edit_reaches_every_untouched_tab() {
        crate::client_prefs::reset_for_test();
        let old = mcfg(&["1m", "5m", "1h"], "5m", "area", "window");
        let new = mcfg(&["1m", "5m", "1h"], "1h", "area", "window");
        let mut p = MonitorPrefs::from_config(&old);
        p.tab_mut(MonitorTab::Cpu).style = GraphStyle::Line;

        let mut applied = MonitorPrefs::from_config(&new);
        for (k, v) in p.entries() {
            applied.apply(&k, &v);
        }
        // And through the real document, as a restart would.
        persist(&p);
        let loaded = load(&new);
        crate::client_prefs::reset_for_test();

        for restarted in [applied, loaded] {
            for t in MonitorTab::ALL {
                assert_eq!(restarted.tab(t).window, Window::from_secs(3600), "{t:?}");
            }
            assert_eq!(restarted.tab(MonitorTab::Cpu).style, GraphStyle::Line);
        }
    }

    #[test]
    fn persist_drops_rows_that_equal_the_config_default() {
        crate::client_prefs::reset_for_test();
        crate::client_prefs::update(|saved| {
            saved.monitor.set("cpu.window", "5m");
            saved.monitor.set("mem.style", "area");
            saved.monitor.set("mem.scale", "log");
        });
        let cfg = mcfg(&["1m", "5m", "1h"], "5m", "area", "window");
        persist(&load(&cfg));
        let fields = crate::client_prefs::read(|saved| {
            saved
                .monitor
                .entries()
                .filter(|(k, _)| k.contains('.'))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>()
        });
        crate::client_prefs::reset_for_test();
        assert_eq!(fields, [("mem.scale".to_string(), "log".to_string())]);
    }

    #[test]
    fn load_snaps_a_saved_window_onto_the_ladder() {
        crate::client_prefs::reset_for_test();
        crate::client_prefs::update(|saved| {
            saved.monitor.set("cpu.window", "10m");
        });
        let p = load(&mcfg(&["30s", "5m", "1h"], "30s", "area", "window"));
        crate::client_prefs::reset_for_test();
        let cpu = p.tab(MonitorTab::Cpu).window;
        assert!(p.ladder().contains(cpu), "{cpu} is off-ladder");
        assert_eq!(cpu, Window::from_secs(300));
    }

    #[test]
    fn a_reapplied_default_is_not_persisted_as_a_choice() {
        let old = mcfg(&[], "1m", "area", "window");
        let new = mcfg(&[], "1h", "line", "log");
        let mut p = MonitorPrefs::from_config(&old);
        p.reapply_config(&old, &new);
        assert_eq!(p, MonitorPrefs::from_config(&new));
        assert!(!p.entries().iter().any(|(k, _)| k.contains('.')));
    }

    #[test]
    fn load_with_nothing_saved_is_the_config_defaults() {
        crate::client_prefs::reset_for_test();
        let cfg = thegn_core::config::MonitorConfig::default();
        assert_eq!(load(&cfg), MonitorPrefs::from_config(&cfg));
    }

    #[test]
    fn a_stored_toggle_from_another_version_is_ignored_on_load_and_kept_on_save() {
        crate::client_prefs::reset_for_test();
        crate::client_prefs::update(|saved| {
            saved.monitor.set("cpu.hologram", "on");
            saved.monitor.set("proc_sort", "by-vibes");
        });
        let cfg = thegn_core::config::MonitorConfig::default();
        let p = load(&cfg);
        assert_eq!(p, MonitorPrefs::from_config(&cfg), "junk changes nothing");
        persist(&p);
        let kept = crate::client_prefs::read(|saved| {
            saved
                .monitor
                .entries()
                .any(|(k, v)| k == "cpu.hologram" && v == "on")
        });
        assert!(kept, "another client's toggle survives our save");
        crate::client_prefs::reset_for_test();
    }
}
