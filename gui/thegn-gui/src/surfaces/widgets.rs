//! The status bar's widgets: what each topic says in one chip, and which chips
//! survive when the bar is too narrow.
//!
//! Every widget is **tolerant of absence**: a topic the daemon does not
//! publish (an older daemon, a feature that is off) simply has no chip. The
//! shed order mirrors the TUI's (`statusbar_fit.rs`): ambient widgets go
//! first, the usage gauge next, the inbox and queue badges later, and the
//! chips that say something is *on* (key lock) never go.

use super::toast::Level;
use crate::net::facts::{Health, MetricsFacts, PluginsFacts, UsageFacts, WeatherFacts};

/// Which widget a chip is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The repository measurement (LOC, size). No topic yet.
    Measure,
    /// The metrics scrape.
    Metrics,
    /// The weather.
    Weather,
    /// The next calendar event. No topic yet.
    Calendar,
    /// One plugin-contributed segment (the `plugins` topic).
    Plugin,
    /// The agent fleet. No topic yet.
    Fleet,
    /// The AI usage gauge.
    Usage,
    /// The notification inbox.
    Inbox,
    /// The key lock.
    Lock,
}

/// A priority that is never shed.
pub const KEEP: u8 = u8::MAX;

impl Kind {
    /// Shed order, lowest first (the TUI's table: optional widgets below 6,
    /// the usage badge 14, the inbox 20). The TUI's table has no entry for
    /// weather and metrics (they take the default widget rank); here the
    /// weather, the most ambient, goes before the metrics.
    pub fn priority(self) -> u8 {
        match self {
            Self::Measure => 0,
            Self::Weather => 1,
            Self::Metrics => 2,
            Self::Calendar => 3,
            Self::Plugin => 4,
            Self::Fleet => 6,
            Self::Usage => 14,
            Self::Inbox => 20,
            Self::Lock => KEEP,
        }
    }
}

/// How a chip is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tone {
    /// Ambient.
    Dim,
    /// Healthy.
    Ok,
    /// Needs a look.
    Warn,
    /// Wrong.
    Error,
    /// New information.
    Info,
}

/// One chip of the bar.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Chip {
    /// Which widget.
    pub kind: Kind,
    /// What it says.
    pub text: String,
    /// How it is coloured.
    pub tone: Tone,
}

fn chip(kind: Kind, text: String, tone: Tone) -> Chip {
    Chip { kind, text, tone }
}

/// The weather chip: `14°C partly cloudy`.
pub fn weather_chip(w: &WeatherFacts) -> Chip {
    let unit = if w.imperial { 'F' } else { 'C' };
    let what = if w.description.is_empty() {
        w.sky.as_str()
    } else {
        w.description.as_str()
    };
    let text = if what.is_empty() {
        format!("{:.0}\u{b0}{unit}", w.temp)
    } else {
        format!("{:.0}\u{b0}{unit} {}", w.temp, what.to_lowercase())
    };
    chip(Kind::Weather, text, Tone::Dim)
}

/// The metrics chip: `metrics 3/3` (how many targets are up), coloured by the
/// worst target. `None` without targets.
pub fn metrics_chip(m: &MetricsFacts) -> Option<Chip> {
    if m.targets.is_empty() {
        return None;
    }
    let up = m.targets.iter().filter(|t| t.health == Health::Up).count();
    let tone = if m.targets.iter().any(|t| t.health == Health::Error) {
        Tone::Error
    } else if up < m.targets.len() {
        Tone::Warn
    } else {
        Tone::Dim
    };
    Some(chip(
        Kind::Metrics,
        format!("metrics {up}/{}", m.targets.len()),
        tone,
    ))
}

/// One chip per plugin segment, in the daemon's order. Their text is plain on
/// the wire, so they draw as ambient chips; when the bar is narrow they shed
/// whole (the rightmost first), never cut mid-segment, as in the TUI.
pub fn plugin_chips(p: &PluginsFacts) -> impl Iterator<Item = Chip> + '_ {
    p.segments
        .iter()
        .map(|s| chip(Kind::Plugin, s.text.clone(), Tone::Dim))
}

/// Usage at which the gauge turns amber / red.
pub const USAGE_WARN: f32 = 70.0;
/// See [`USAGE_WARN`].
pub const USAGE_CRIT: f32 = 90.0;

/// The usage chip: the fullest window of any account, `claude 5h 42%`. `None`
/// when no account has a known window.
pub fn usage_chip(u: &UsageFacts) -> Option<Chip> {
    let (acct, win) = u
        .accounts
        .iter()
        .flat_map(|a| a.windows.iter().map(move |w| (a, w)))
        .max_by(|a, b| a.1.used_percent.total_cmp(&b.1.used_percent))?;
    let p = win.used_percent.clamp(0.0, 100.0);
    let tone = if p >= USAGE_CRIT {
        Tone::Error
    } else if p >= USAGE_WARN {
        Tone::Warn
    } else {
        Tone::Dim
    };
    let who = if acct.provider.is_empty() {
        acct.label.as_str()
    } else {
        acct.provider.as_str()
    };
    Some(chip(
        Kind::Usage,
        format!("{who} {} {p:.0}%", win.label),
        tone,
    ))
}

/// The chip of a topic the daemon refused: it says so instead of showing the
/// last figure it had, which would read as live data it is no longer
/// entitled to.
pub fn refused_chip(kind: Kind, noun: &str) -> Chip {
    chip(kind, format!("{noun} refused"), Tone::Warn)
}

/// The inbox chip: `3 new`, coloured by the worst unread. `None` when all is read.
pub fn inbox_chip(unread: usize, worst: Option<Level>) -> Option<Chip> {
    (unread > 0).then(|| {
        let tone = match worst {
            Some(Level::Error) => Tone::Error,
            Some(Level::Warn) => Tone::Warn,
            _ => Tone::Info,
        };
        chip(Kind::Inbox, format!("{unread} new"), tone)
    })
}

/// The key-lock chip.
pub fn lock_chip() -> Chip {
    chip(Kind::Lock, "KEY LOCK".into(), Tone::Warn)
}

/// Keep the chips that fit in `avail` px, shedding whole chips lowest priority
/// first (the rightmost of equals first) until they do; `gap` is the space
/// between chips and `measure` a chip's width. Order is preserved; a
/// [`KEEP`] chip is never shed, even when it alone does not fit.
pub fn shed(
    mut chips: Vec<Chip>,
    avail: f32,
    gap: f32,
    measure: &mut dyn FnMut(&Chip) -> f32,
) -> Vec<Chip> {
    let total = |c: &[Chip], m: &mut dyn FnMut(&Chip) -> f32| -> f32 {
        let w: f32 = c.iter().map(&mut *m).sum();
        w + gap * c.len().saturating_sub(1) as f32
    };
    while total(&chips, measure) > avail {
        let victim = chips
            .iter()
            .enumerate()
            .filter(|(_, c)| c.kind.priority() != KEEP)
            .min_by_key(|(i, c)| (c.kind.priority(), std::cmp::Reverse(*i)))
            .map(|(i, _)| i);
        match victim {
            Some(i) => {
                chips.remove(i);
            }
            None => break,
        }
    }
    chips
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::facts::{MetricTarget, UsageAccount, UsageWindow};

    fn width(c: &Chip) -> f32 {
        c.text.chars().count() as f32 * 10.0
    }

    #[test]
    fn weather_reads_as_a_temperature_and_a_condition() {
        let mut w = WeatherFacts {
            temp: 13.6,
            sky: "partly cloudy".into(),
            ..WeatherFacts::default()
        };
        assert_eq!(weather_chip(&w).text, "14\u{b0}C partly cloudy");
        w.description = "Light Rain".into();
        w.imperial = true;
        assert_eq!(
            weather_chip(&w).text,
            "14\u{b0}F light rain",
            "the provider's words win, in lower case"
        );
        w.description.clear();
        w.sky.clear();
        assert_eq!(weather_chip(&w).text, "14\u{b0}F");
    }

    #[test]
    fn metrics_count_the_targets_that_are_up_and_take_the_worst_tone() {
        assert_eq!(
            metrics_chip(&MetricsFacts::default()),
            None,
            "no targets: no chip"
        );
        let t = |health| MetricTarget {
            name: "t".into(),
            health,
            samples: 1,
            ..MetricTarget::default()
        };
        let all = MetricsFacts {
            targets: vec![t(Health::Up), t(Health::Up)],
            ..MetricsFacts::default()
        };
        assert_eq!(
            metrics_chip(&all).map(|c| (c.text, c.tone)),
            Some(("metrics 2/2".into(), Tone::Dim))
        );
        let stale = MetricsFacts {
            targets: vec![t(Health::Up), t(Health::Stale)],
            ..MetricsFacts::default()
        };
        assert_eq!(
            metrics_chip(&stale).map(|c| (c.text, c.tone)),
            Some(("metrics 1/2".into(), Tone::Warn))
        );
        let down = MetricsFacts {
            targets: vec![t(Health::Stale), t(Health::Error)],
            ..MetricsFacts::default()
        };
        assert_eq!(metrics_chip(&down).map(|c| c.tone), Some(Tone::Error));
    }

    #[test]
    fn usage_shows_the_fullest_window_and_turns_amber_then_red() {
        let acct = |provider: &str, wins: &[(&str, f32)]| UsageAccount {
            provider: provider.into(),
            label: "x".into(),
            windows: wins
                .iter()
                .map(|(l, p)| UsageWindow {
                    label: (*l).into(),
                    used_percent: *p,
                    ..UsageWindow::default()
                })
                .collect(),
            ..UsageAccount::default()
        };
        assert_eq!(usage_chip(&UsageFacts::default()), None);
        assert_eq!(
            usage_chip(&UsageFacts {
                accounts: vec![acct("claude", &[])],
                ..UsageFacts::default()
            }),
            None,
            "an account with no known window"
        );
        let u = UsageFacts {
            accounts: vec![
                acct("claude", &[("5h", 42.4), ("weekly", 18.0)]),
                acct("codex", &[("7d", 91.6)]),
            ],
            ..UsageFacts::default()
        };
        let c = usage_chip(&u).expect("chip");
        assert_eq!((c.text.as_str(), c.tone), ("codex 7d 92%", Tone::Error));
        let warm = UsageFacts {
            accounts: vec![acct("claude", &[("5h", 70.0)])],
            ..UsageFacts::default()
        };
        assert_eq!(usage_chip(&warm).map(|c| c.tone), Some(Tone::Warn));
        let cool = UsageFacts {
            accounts: vec![acct("claude", &[("5h", 69.9)])],
            ..UsageFacts::default()
        };
        assert_eq!(usage_chip(&cool).map(|c| c.tone), Some(Tone::Dim));
        let over = UsageFacts {
            accounts: vec![acct("claude", &[("5h", 140.0)])],
            ..UsageFacts::default()
        };
        assert_eq!(
            usage_chip(&over).map(|c| c.text),
            Some("claude 5h 100%".into()),
            "clamped"
        );
    }

    #[test]
    fn the_inbox_chip_appears_only_while_something_is_unread() {
        assert_eq!(inbox_chip(0, None), None);
        assert_eq!(
            inbox_chip(3, Some(Level::Info)).map(|c| (c.text, c.tone)),
            Some(("3 new".into(), Tone::Info))
        );
        assert_eq!(
            inbox_chip(1, Some(Level::Warn)).map(|c| c.tone),
            Some(Tone::Warn)
        );
        assert_eq!(
            inbox_chip(1, Some(Level::Error)).map(|c| c.tone),
            Some(Tone::Error)
        );
    }

    fn bar() -> Vec<Chip> {
        vec![
            chip(Kind::Weather, "14C clear".into(), Tone::Dim),
            chip(Kind::Metrics, "metrics 1/1".into(), Tone::Dim),
            chip(Kind::Usage, "claude 5h 42%".into(), Tone::Dim),
            chip(Kind::Inbox, "2 new".into(), Tone::Info),
            lock_chip(),
        ]
    }

    #[test]
    fn nothing_is_shed_when_it_fits_and_the_order_is_kept() {
        let all = bar();
        let total: f32 = all.iter().map(width).sum::<f32>() + 4.0 * 8.0;
        let kept = shed(all.clone(), total, 8.0, &mut |c| width(c));
        assert_eq!(kept, all);
    }

    #[test]
    fn narrow_bars_shed_the_ambient_widgets_first_like_the_tui() {
        let all = bar();
        let w = |n: usize| -> Vec<Kind> {
            let total: f32 = all.iter().map(width).sum::<f32>() + 4.0 * 8.0;
            // Shave `n` chips' worth: leave room for fewer.
            let mut avail = total;
            let mut order: Vec<&Chip> = all.iter().collect();
            order.sort_by_key(|c| c.kind.priority());
            for c in order.iter().take(n) {
                avail -= width(c) + 8.0;
            }
            shed(all.clone(), avail, 8.0, &mut |c| width(c))
                .iter()
                .map(|c| c.kind)
                .collect()
        };
        assert_eq!(
            w(1),
            vec![Kind::Metrics, Kind::Usage, Kind::Inbox, Kind::Lock],
            "the weather goes first"
        );
        assert_eq!(
            w(2),
            vec![Kind::Usage, Kind::Inbox, Kind::Lock],
            "then the metrics"
        );
        assert_eq!(w(3), vec![Kind::Inbox, Kind::Lock], "then the usage gauge");
        assert_eq!(
            w(4),
            vec![Kind::Lock],
            "the inbox goes last of the optional ones"
        );
    }

    #[test]
    fn a_kept_chip_stays_even_when_it_alone_does_not_fit() {
        let kept = shed(bar(), 1.0, 8.0, &mut |c| width(c));
        assert_eq!(
            kept.iter().map(|c| c.kind).collect::<Vec<_>>(),
            vec![Kind::Lock]
        );
        assert!(shed(Vec::new(), 0.0, 8.0, &mut |c| width(c)).is_empty());
    }

    #[test]
    fn equal_priorities_shed_the_rightmost_first() {
        let two = vec![
            chip(Kind::Inbox, "a".into(), Tone::Info),
            chip(Kind::Inbox, "b".into(), Tone::Info),
        ];
        let kept = shed(two, 15.0, 8.0, &mut |c| width(c));
        assert_eq!(
            kept.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["a"]
        );
    }

    #[test]
    fn the_priority_table_is_the_tuis_order() {
        let order = [
            Kind::Measure,
            Kind::Weather,
            Kind::Metrics,
            Kind::Calendar,
            Kind::Plugin,
            Kind::Fleet,
            Kind::Usage,
            Kind::Inbox,
        ];
        assert!(order.windows(2).all(|p| p[0].priority() < p[1].priority()));
        assert_eq!(Kind::Lock.priority(), KEEP);
    }

    #[test]
    fn plugin_segments_shed_whole_rightmost_first_before_the_usage_gauge() {
        use crate::net::facts::PluginSegment;
        let seg = |t: &str| PluginSegment {
            plugin: "p".into(),
            label: "l".into(),
            text: t.into(),
        };
        let facts = PluginsFacts {
            segments: vec![seg("aaaa"), seg("bbbb")],
        };
        let mut chips: Vec<Chip> = plugin_chips(&facts).collect();
        assert!(
            chips
                .iter()
                .all(|c| c.kind == Kind::Plugin && c.tone == Tone::Dim)
        );
        chips.push(chip(Kind::Usage, "usage".into(), Tone::Dim));
        // Room for everything but one segment: the right one goes, whole.
        let kept = shed(chips.clone(), 40.0 + 50.0 + 8.0, 8.0, &mut |c| width(c));
        assert_eq!(
            kept.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            ["aaaa", "usage"],
            "the rightmost segment drops whole; the gauge outranks it"
        );
        let kept = shed(chips, 50.0, 8.0, &mut |c| width(c));
        assert_eq!(
            kept.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            ["usage"]
        );
    }
}
