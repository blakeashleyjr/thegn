//! The keymap as a help model: bindings grouped by context with human
//! labels, for the palette's hints and the F1 help overlay to render. Pure
//! data over a [`Keymap`], so user overrides show up as they are bound.

use super::keymap::{Binding, Ctx, Ctxs, Keymap, Source};
use super::{UiAction, browser_safe};

/// One way to trigger an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpKey {
    /// The trigger as text (`Ctrl+Shift+P`, `Ctrl+Shift+Space P`).
    pub label: String,
    /// In an interactive pane a terminal program keeps this chord (unless the
    /// keymap is app-first); the app only sees it elsewhere.
    pub yields: bool,
    /// Whether a browser lets this trigger reach the page.
    pub browser_safe: bool,
    /// Bound by the user rather than the default table.
    pub user: bool,
}

/// One action and its triggers.
#[derive(Clone, Debug, PartialEq)]
pub struct HelpEntry {
    /// What it does.
    pub label: String,
    /// The stable action id (`palette`, `gui-refresh`), when bindable.
    pub id: Option<String>,
    /// The id is the TUI's, so the same `[keybinds]` line works in both.
    pub tui: bool,
    /// Triggers, in table order.
    pub keys: Vec<HelpKey>,
}

/// Entries for one context.
#[derive(Clone, Debug, PartialEq)]
pub struct HelpGroup {
    /// The heading.
    pub title: &'static str,
    /// The context, or `None` for the global group.
    pub ctx: Option<Ctx>,
    /// Entries, in first-bound order.
    pub entries: Vec<HelpEntry>,
}

fn entry_for<'a>(entries: &'a mut Vec<HelpEntry>, action: &UiAction) -> &'a mut HelpEntry {
    let label = action.label();
    if let Some(i) = entries.iter().position(|e| e.label == label) {
        return &mut entries[i];
    }
    entries.push(HelpEntry {
        label,
        id: action.id(),
        tui: action.tui_id().is_some(),
        keys: Vec::new(),
    });
    entries.last_mut().expect("just pushed")
}

fn key_of(km: &Keymap, b: &Binding) -> HelpKey {
    HelpKey {
        label: b.label(&km.leader),
        yields: b.yields && !km.app_first,
        browser_safe: browser_safe(b),
        user: b.source == Source::User,
    }
}

/// The help model: a Global group, then one group per context that has
/// context-specific bindings. Empty groups are omitted.
pub fn help(km: &Keymap) -> Vec<HelpGroup> {
    let mut global = Vec::new();
    // Mode-scoped bindings (Vim, Emacs) are not listed: this is the help for
    // the ordinary keymap, and they only resolve inside their own mode.
    for b in km
        .bindings()
        .iter()
        .filter(|b| b.mode.is_none() && b.when == Ctxs::GLOBAL)
    {
        entry_for(&mut global, &b.action).keys.push(key_of(km, b));
    }
    let mut groups = vec![HelpGroup {
        title: "Global",
        ctx: None,
        entries: global,
    }];
    for ctx in [
        Ctx::PaneInteractive,
        Ctx::Chrome,
        Ctx::Panel,
        Ctx::PaneObserver,
        Ctx::Palette,
        Ctx::TextInput,
    ] {
        let mut entries = Vec::new();
        for b in km
            .bindings()
            .iter()
            .filter(|b| b.mode.is_none() && b.when != Ctxs::GLOBAL && b.when.has(ctx))
        {
            entry_for(&mut entries, &b.action).keys.push(key_of(km, b));
        }
        groups.push(HelpGroup {
            title: ctx.title(),
            ctx: Some(ctx),
            entries,
        });
    }
    groups.retain(|g| !g.entries.is_empty());
    groups
}

/// A plain-text rendering of [`help`] (one line per entry).
pub fn render_text(groups: &[HelpGroup]) -> String {
    let mut out = String::new();
    for g in groups {
        out.push_str(g.title);
        out.push('\n');
        for e in &g.entries {
            let keys: Vec<&str> = e.keys.iter().map(|k| k.label.as_str()).collect();
            out.push_str(&format!("  {:<44} {}\n", e.label, keys.join(" · ")));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_are_by_context_and_global_comes_first() {
        let g = help(&Keymap::new());
        assert_eq!(g[0].title, "Global");
        let titles: Vec<&str> = g.iter().map(|g| g.title).collect();
        assert_eq!(
            titles,
            [
                "Global",
                "Sidebar",
                "Panel",
                "Observer pane",
                "Command palette",
                "Text input"
            ]
        );
    }

    #[test]
    fn an_entry_lists_every_trigger_with_its_flags() {
        let g = help(&Keymap::new());
        let pal = g[0]
            .entries
            .iter()
            .find(|e| e.label == "Command palette")
            .unwrap();
        assert_eq!(pal.id.as_deref(), Some("palette"));
        assert!(pal.tui);
        let by = |l: &str| pal.keys.iter().find(|k| k.label == l).unwrap();
        assert!(!by("Ctrl+Shift+P").yields);
        assert!(by("Ctrl+Space").yields);
        let help = g[0]
            .entries
            .iter()
            .find(|e| e.id.as_deref() == Some("help"))
            .unwrap();
        assert!(
            help.keys
                .iter()
                .any(|key| key.label == "F1" && key.browser_safe)
        );
        assert!(by("Ctrl+Shift+Space P").browser_safe && !by("Ctrl+Shift+Space P").yields);
        assert!(!by("Ctrl+Shift+P").browser_safe);
    }

    #[test]
    fn app_first_clears_the_yield_flag_and_overrides_are_marked() {
        let mut km = Keymap::new();
        km.app_first = true;
        km.apply_overrides(&[("palette", "Alt Shift x")]);
        let g = help(&km);
        let pal = g[0]
            .entries
            .iter()
            .find(|e| e.label == "Command palette")
            .unwrap();
        assert!(pal.keys.iter().all(|k| !k.yields));
        assert!(pal.keys.iter().any(|k| k.user && k.label == "Alt+Shift+X"));
    }

    #[test]
    fn text_rendering_has_a_line_per_entry() {
        let t = render_text(&help(&Keymap::new()));
        assert!(t.starts_with("Global\n"));
        assert!(t.contains("Ctrl+Shift+Space P"));
        assert!(t.contains("Sidebar\n"));
    }
}
