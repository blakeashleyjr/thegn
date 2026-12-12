//! Which source site, thread and git subcommand spawn git processes.
//!
//! The global spawn counter says how many git processes start per second, not
//! who starts them. This module attributes spawns to `(source site, thread-name
//! prefix, subcommand)` in a small fixed table that the perf rollup drains on
//! its own cadence. No thread, no timer: a spawn takes one short mutex.
//!
//! Labels never contain paths or values. The subcommand is kept only when it
//! looks like a git subcommand name (`[a-z0-9-]{1,24}`), otherwise `other`.

use std::{panic::Location, sync::Mutex};

const CAPACITY: usize = 16;
const LABEL_CAP: usize = 24;

/// `(source site, thread prefix, subcommand, count)`.
pub type SpawnEntry = (String, String, String, u64);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Slot {
    site: String,
    thread: String,
    sub: String,
    count: u64,
    overestimate: u64,
}

#[derive(Debug, Default)]
struct Table {
    slots: Vec<Slot>,
}

impl Table {
    const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    fn record(&mut self, site: &str, thread: &str, sub: &str) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.site == site && s.thread == thread && s.sub == sub)
        {
            slot.count = slot.count.saturating_add(1);
            return;
        }
        let new = Slot {
            site: site.to_string(),
            thread: thread.to_string(),
            sub: sub.to_string(),
            count: 1,
            overestimate: 0,
        };
        if self.slots.len() < CAPACITY {
            self.slots.push(new);
            return;
        }
        // Space-Saving: displace the minimum; its count bounds the error.
        if let Some(min) = self.slots.iter_mut().min_by_key(|s| s.count) {
            let floor = min.count;
            *min = Slot {
                count: floor.saturating_add(1),
                overestimate: floor,
                ..new
            };
        }
    }
}

static TABLE: Mutex<Table> = Mutex::new(Table::new());

/// Reduce git argv to a safe subcommand label. Leading options are skipped
/// (`-c`/`-C` and the separated forms of `--git-dir`, `--work-tree`,
/// `--namespace`, `--super-prefix`, `--config-env`, `--attr-source` and
/// `--shallow-file` consume the next arg); only a `[a-z0-9-]{1,24}` word
/// survives.
pub fn subcommand_label(args: &[&str]) -> String {
    const TAKES_VALUE: &[&str] = &[
        "-c",
        "-C",
        "--git-dir",
        "--work-tree",
        "--namespace",
        "--super-prefix",
        "--config-env",
        "--attr-source",
        "--shallow-file",
    ];
    let mut it = args.iter();
    let mut first = None;
    while let Some(arg) = it.next() {
        if TAKES_VALUE.contains(arg) {
            it.next();
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            continue;
        }
        first = Some(*arg);
        break;
    }
    match first {
        None => "?".to_string(),
        Some(word)
            if (1..=LABEL_CAP).contains(&word.len())
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') =>
        {
            word.to_string()
        }
        Some(_) => "other".to_string(),
    }
}

fn thread_prefix(name: Option<&str>) -> String {
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return "?".to_string();
    };
    let cut = name
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(name.len());
    let prefix = name[..cut].trim_end_matches('-');
    if prefix.is_empty() {
        return "?".to_string();
    }
    prefix.chars().take(LABEL_CAP).collect()
}

/// Attribute one git spawn to its callsite, calling thread and argv's subcommand.
#[track_caller]
pub fn record(args: &[&str]) {
    record_at(args, Location::caller());
}

/// Attribute one git spawn using a callsite captured by a `#[track_caller]` API.
pub fn record_at(args: &[&str], caller: &'static Location<'static>) {
    let file = caller.file().rsplit(['/', '\\']).next().unwrap_or("?");
    let site = format!("{file}:{}", caller.line());
    let thread = thread_prefix(std::thread::current().name());
    let sub = subcommand_label(args);
    TABLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record(&site, &thread, &sub);
}

/// Swap the table out and return its entries, count descending (stable ties by
/// first-seen order).
pub fn take_window() -> Vec<SpawnEntry> {
    let table = std::mem::take(&mut *TABLE.lock().unwrap_or_else(|e| e.into_inner()));
    let mut out: Vec<SpawnEntry> = table
        .slots
        .into_iter()
        .map(|s| (s.site, s.thread, s.sub, s.count))
        .collect();
    out.sort_by_key(|e| std::cmp::Reverse(e.3));
    out
}

/// `"thread:sub@file:line xN, ..."` for the top `n` entries; empty when none.
pub fn top_text(entries: &[SpawnEntry], n: usize) -> String {
    entries
        .iter()
        .take(n)
        .map(|(site, thread, sub, count)| format!("{thread}:{sub}@{site} x{count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    // best-effort: drop any previous window.
    drop(take_window());
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> std::sync::MutexGuard<'static, ()> {
        let g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_test();
        g
    }

    #[test]
    fn subcommand_label_table() {
        assert_eq!(subcommand_label(&["status", "--porcelain"]), "status");
        assert_eq!(
            subcommand_label(&["-c", "diff.noprefix=false", "diff", "HEAD"]),
            "diff"
        );
        assert_eq!(
            subcommand_label(&["-C", "/x", "rev-parse", "HEAD"]),
            "rev-parse"
        );
        assert_eq!(subcommand_label(&["--no-pager", "log"]), "log");
        assert_eq!(subcommand_label(&["/abs/path"]), "other");
        assert_eq!(subcommand_label(&[]), "?");
        assert_eq!(subcommand_label(&["-c"]), "?");
        assert_eq!(subcommand_label(&["Status"]), "other");
        assert_eq!(subcommand_label(&[&"a".repeat(30)]), "other");
        assert_eq!(subcommand_label(&[""]), "other");
    }

    #[test]
    fn separated_global_option_values_are_not_labels() {
        // git accepts these with the value as the NEXT argv entry; the value
        // (a path or namespace) must neither become nor hide the label.
        for opt in [
            "--git-dir",
            "--work-tree",
            "--namespace",
            "--super-prefix",
            "--config-env",
            "--attr-source",
            "--shallow-file",
        ] {
            assert_eq!(
                subcommand_label(&[opt, "cache", "rerere"]),
                "rerere",
                "{opt}"
            );
        }
        assert_eq!(
            subcommand_label(&["--shallow-file", "cache", "rev-parse", "HEAD"]),
            "rev-parse"
        );
        assert_eq!(subcommand_label(&["--git-dir=cache", "log"]), "log");
    }

    #[test]
    fn record_keys_on_thread_prefix() {
        let _g = guard();
        std::thread::Builder::new()
            .name("thegn-glyph-scan-3".into())
            .spawn(|| record(&["status"]))
            .unwrap()
            .join()
            .unwrap();
        let w = take_window();
        assert!(w.iter().any(|e| {
            e.0.starts_with("git_spawn_stats.rs:")
                && e.0
                    .split_once(':')
                    .is_some_and(|(_, line)| line.parse::<u32>().is_ok())
                && e.1 == "thegn-glyph-scan"
                && e.2 == "status"
                && e.3 == 1
        }));
        assert!(!w.iter().any(|e| e.1.ends_with("-3")));
        assert!(take_window().iter().all(|e| e.1 != "thegn-glyph-scan"));
    }

    #[test]
    fn direct_spawn_counter_records_its_callsite() {
        let _g = guard();
        let site_line = line!() + 1;
        crate::util::note_core_git_spawn_at_site();
        let window = take_window();
        assert!(window.iter().any(|entry| {
            entry.0 == format!("git_spawn_stats.rs:{site_line}") && entry.2 == "?" && entry.3 == 1
        }));
    }

    #[test]
    fn thread_prefix_cases() {
        assert_eq!(thread_prefix(None), "?");
        assert_eq!(thread_prefix(Some("")), "?");
        assert_eq!(thread_prefix(Some("7")), "?");
        assert_eq!(thread_prefix(Some("thegn-rt")), "thegn-rt");
        assert_eq!(thread_prefix(Some(&"x".repeat(40))).len(), 24);
    }

    #[test]
    fn eviction_is_monotone_and_marks_overestimate() {
        let mut t = Table::new();
        for i in 0..CAPACITY {
            t.record("site", "t", &format!("s{i}"));
        }
        t.record("site", "t", "s0");
        t.record("site", "t", "new");
        assert_eq!(t.slots.len(), CAPACITY);
        let new = t.slots.iter().find(|s| s.sub == "new").unwrap();
        assert_eq!(new.count, 2);
        assert_eq!(new.overestimate, 1);
        assert!(t.slots.iter().any(|s| s.sub == "s0" && s.count == 2));
    }

    #[test]
    fn top_text_orders_with_stable_ties() {
        let mut t = Table::new();
        for (sub, n) in [("b", 2), ("a", 1), ("c", 1), ("top", 3)] {
            for _ in 0..n {
                t.record("site", "t", sub);
            }
        }
        let mut out: Vec<SpawnEntry> = t
            .slots
            .into_iter()
            .map(|s| (s.site, s.thread, s.sub, s.count))
            .collect();
        out.sort_by_key(|e| std::cmp::Reverse(e.3));
        let names: Vec<_> = out.iter().map(|e| e.2.as_str()).collect();
        assert_eq!(names, ["top", "b", "a", "c"]);
        assert_eq!(top_text(&out, 2), "t:top@site x3, t:b@site x2");
        assert_eq!(top_text(&[], 3), "");
    }
}
