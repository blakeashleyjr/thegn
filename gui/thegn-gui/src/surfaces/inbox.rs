//! The notification inbox: everything that was toasted (and, once the daemon
//! publishes them, everything the daemon wants this seat to know), newest
//! first, read or not.
//!
//! Entries combine the client's own events with the daemon's notification
//! topic. Daemon rows are replaced as snapshots arrive; client rows stay local.

use thegn_gfx::pacing::Instant;

use super::keys::OKey;
use super::toast::Level;
use crate::ui::text_input::Edit;

/// The most entries kept; older ones fall off.
pub const CAP: usize = 200;
/// The most daemon ids remembered as already shown.
const SEEN_CAP: usize = 4096;

/// One inbox entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Identity.
    pub id: u64,
    /// Severity.
    pub level: Level,
    /// The message.
    pub text: String,
    /// How many times in a row it arrived (`2` reads "×2").
    pub count: u32,
    /// When it arrived (the loop's clock).
    pub at: Instant,
    /// Seen.
    pub read: bool,
    /// The daemon's id for it, when it came from the daemon.
    pub remote: Option<String>,
    /// Notification URL, vetted only when opened.
    pub url: Option<String>,
    /// Worktree path associated with a daemon notification.
    pub worktree: Option<String>,
}

/// One row from the daemon's notification view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteNotification {
    /// The daemon's id.
    pub id: String,
    /// Notification kind (`info`, `warn`, `error`, `alert`, …).
    pub kind: String,
    /// Short title.
    pub title: String,
    /// Detail text.
    pub body: String,
    /// Associated worktree path.
    pub worktree: Option<String>,
    /// Optional external URL.
    pub url: Option<String>,
    /// Unix seconds, retained for adapter consumers.
    pub created_at: i64,
    /// Arrival time converted to the GUI's monotonic clock for age display.
    pub at: Instant,
    /// Already read (by any client).
    pub read: bool,
}

pub fn level_of(word: &str) -> Level {
    match word {
        "error" | "alert" | "critical" => Level::Error,
        "warn" | "warning" => Level::Warn,
        "success" | "ok" => Level::Success,
        _ => Level::Info,
    }
}

/// The inbox.
#[derive(Clone, Debug, Default)]
pub struct Inbox {
    /// Oldest first.
    items: Vec<Entry>,
    next_id: u64,
    daemon_unread: Option<u32>,
    busy: bool,
    /// Every daemon id this inbox has ever shown: a notification is news once,
    /// however many connections (epochs) deliver it again, and even if a later
    /// list leaves it out and a still later one brings it back.
    seen_remote: std::collections::HashSet<String>,
    /// The first daemon list has been taken as the baseline: what the daemon
    /// already held when this client connected is not news.
    baselined: bool,
}

impl Inbox {
    /// An empty inbox.
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            next_id: 1,
            daemon_unread: None,
            busy: false,
            seen_remote: std::collections::HashSet::new(),
            baselined: false,
        }
    }

    /// Record a message. An identical one right before it only counts.
    pub fn push(&mut self, now: Instant, level: Level, text: &str) -> u64 {
        if let Some(last) = self.items.last_mut()
            && last.level == level
            && last.text == text
            && last.remote.is_none()
        {
            last.count += 1;
            last.at = now;
            last.read = false;
            return last.id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Entry {
            id,
            level,
            text: text.to_string(),
            count: 1,
            at: now,
            read: false,
            remote: None,
            url: None,
            worktree: None,
        });
        let over = self.items.len().saturating_sub(CAP);
        self.items.drain(..over);
        id
    }

    /// Replace the daemon-sourced entries with `list` (the client's own stay).
    /// Returns the ids that are **news**: not in any earlier list this inbox
    /// took, whichever connection delivered it. The first list is the
    /// baseline (what the daemon already held), so it returns none.
    pub fn apply_remote(&mut self, list: &[RemoteNotification], unread: u32) -> Vec<String> {
        let mut listed = std::collections::HashSet::new();
        let arrived: Vec<String> = list
            .iter()
            .filter(|n| listed.insert(n.id.clone()) && !self.seen_remote.contains(&n.id))
            .map(|n| n.id.clone())
            .collect();
        let news = if self.baselined { arrived } else { Vec::new() };
        self.baselined = true;
        // Bounded: past the cap only what the latest list names is kept, so
        // a long-lived client cannot grow the set without limit.
        if self.seen_remote.len() > SEEN_CAP {
            self.seen_remote.clear();
        }
        self.seen_remote.extend(list.iter().map(|n| n.id.clone()));
        self.items.retain(|e| e.remote.is_none());
        self.daemon_unread = Some(unread);
        let mut seen = std::collections::HashSet::new();
        for n in list {
            if !seen.insert(n.id.as_str()) {
                continue;
            }
            let id = self.next_id;
            self.next_id += 1;
            self.items.push(Entry {
                id,
                level: level_of(&n.kind),
                text: if n.body.is_empty() {
                    n.title.clone()
                } else {
                    format!("{}: {}", n.title, n.body)
                },
                count: 1,
                at: n.at,
                read: n.read,
                remote: Some(n.id.clone()),
                url: n.url.clone(),
                worktree: n.worktree.clone(),
            });
        }
        self.items.sort_by_key(|e| e.at);
        let over = self.items.len().saturating_sub(CAP);
        self.items.drain(..over);
        news
    }

    /// Every entry, newest first.
    pub fn newest_first(&self) -> impl Iterator<Item = &Entry> {
        self.items.iter().rev()
    }

    /// The entry at position `i` of the newest-first list.
    pub fn get(&self, i: usize) -> Option<&Entry> {
        self.items
            .len()
            .checked_sub(i + 1)
            .and_then(|k| self.items.get(k))
    }

    /// How many entries.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Whether a daemon mark-read request is pending.
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// Start or finish the single in-flight daemon mutation.
    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    /// How many are unread.
    pub fn unread(&self) -> usize {
        self.items
            .iter()
            .filter(|e| e.remote.is_none() && !e.read)
            .count()
            + self.daemon_unread.unwrap_or_else(|| {
                self.items
                    .iter()
                    .filter(|e| e.remote.is_some() && !e.read)
                    .count() as u32
            }) as usize
    }

    /// The highest level among the unread (the badge's tone).
    pub fn worst_unread(&self) -> Option<Level> {
        self.items.iter().filter(|e| !e.read).map(|e| e.level).max()
    }

    /// Mark the entry at newest-first position `i` read (or unread).
    pub fn set_read(&mut self, i: usize, read: bool) -> bool {
        let Some(k) = self.items.len().checked_sub(i + 1) else {
            return false;
        };
        match self.items.get_mut(k) {
            Some(e) if e.read != read => {
                e.read = read;
                true
            }
            _ => false,
        }
    }

    /// Apply a server-confirmed daemon read by its stable id.
    pub fn confirm_remote_read(&mut self, id: &str) -> bool {
        let Some(entry) = self
            .items
            .iter_mut()
            .find(|entry| entry.remote.as_deref() == Some(id))
        else {
            return false;
        };
        if entry.read {
            return false;
        }
        entry.read = true;
        if let Some(unread) = &mut self.daemon_unread {
            *unread = unread.saturating_sub(1);
        }
        true
    }

    /// Mark everything read. Returns whether anything changed.
    pub fn mark_all_read(&mut self) -> bool {
        let n = self.unread();
        self.items.iter_mut().for_each(|e| e.read = true);
        self.daemon_unread = Some(0);
        n > 0
    }

    /// Mark only client-owned entries read; daemon unread is server-owned.
    pub fn mark_client_all_read(&mut self) -> bool {
        let mut changed = false;
        for entry in self.items.iter_mut().filter(|entry| entry.remote.is_none()) {
            changed |= !entry.read;
            entry.read = true;
        }
        changed
    }

    /// Remove the entry at newest-first position `i`.
    pub fn remove(&mut self, i: usize) -> bool {
        match self.items.len().checked_sub(i + 1) {
            Some(k) if k < self.items.len() => {
                self.items.remove(k);
                true
            }
            _ => false,
        }
    }

    /// Remove everything. Returns whether anything was there.
    pub fn clear(&mut self) -> bool {
        !std::mem::take(&mut self.items).is_empty()
    }

    /// Remove only client-owned entries; the daemon owns its rows.
    pub fn clear_client(&mut self) -> bool {
        let before = self.items.len();
        self.items.retain(|entry| entry.remote.is_some());
        before != self.items.len()
    }
}

/// How long ago `at` was, as the inbox says it.
pub fn age(now: Instant, at: Instant) -> String {
    let s = now.saturating_duration_since(at).as_secs();
    match s {
        0..10 => "just now".into(),
        10..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86_400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

/// The open inbox: a selection over [`Inbox`].
#[derive(Clone, Debug)]
pub struct InboxState {
    /// The selected entry (newest-first position).
    pub sel: usize,
    /// The first visible entry.
    pub top: usize,
    /// The clock the ages are drawn against (taken when the inbox opened or
    /// last changed: the view never reads a clock).
    pub now: Instant,
    /// Bumps on every change the painter must see.
    pub rev: u64,
}

/// What a key in the inbox asks for besides moving the selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Nothing.
    None,
    /// Close.
    Close,
    /// Mark the entry at this position read.
    Read(usize),
    /// Remove the entry at this position.
    Remove(usize),
    /// Mark everything read.
    MarkAll,
    /// Remove everything.
    ClearAll,
}

impl InboxState {
    /// The inbox opened at `now`.
    pub fn open(now: Instant) -> Self {
        Self {
            sel: 0,
            top: 0,
            now,
            rev: 0,
        }
    }

    /// Keep the selection inside `len` entries and in view in a window of `rows`.
    pub fn clamp(&mut self, len: usize, rows: usize) {
        let rows = rows.max(1);
        self.sel = self.sel.min(len.saturating_sub(1));
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + rows {
            self.top = self.sel + 1 - rows;
        }
        self.top = self.top.min(len.saturating_sub(rows));
        self.rev += 1;
    }

    /// Scroll the window without moving the selection (the wheel).
    pub fn scroll(&mut self, delta: isize, len: usize, rows: usize) {
        let max = len.saturating_sub(rows.max(1));
        self.top = (self.top as isize + delta).clamp(0, max as isize) as usize;
        self.rev += 1;
    }

    /// One key over an inbox of `len` entries with `rows` visible.
    pub fn key(&mut self, k: &OKey, len: usize, rows: usize) -> Act {
        let rows_i = rows.max(1) as isize;
        let by = |s: &mut Self, d: isize| {
            if len > 0 {
                s.sel = (s.sel as isize + d).clamp(0, len as isize - 1) as usize;
            }
            s.clamp(len, rows);
        };
        match k {
            OKey::Close => Act::Close,
            OKey::Up | OKey::BackTab => {
                by(self, -1);
                Act::None
            }
            OKey::Down | OKey::Tab => {
                by(self, 1);
                Act::None
            }
            OKey::PageUp => {
                by(self, -rows_i);
                Act::None
            }
            OKey::PageDown => {
                by(self, rows_i);
                Act::None
            }
            OKey::Top => {
                by(self, isize::MIN / 2);
                Act::None
            }
            OKey::Bottom => {
                by(self, isize::MAX / 2);
                Act::None
            }
            OKey::Enter | OKey::Space if len > 0 => Act::Read(self.sel),
            OKey::Edit(Edit::Delete | Edit::Backspace) if len > 0 => Act::Remove(self.sel),
            OKey::Edit(Edit::Insert(s)) if s == "m" || s == "M" => Act::MarkAll,
            OKey::Edit(Edit::Insert(s)) if s == "c" || s == "C" => Act::ClearAll,
            _ => Act::None,
        }
    }

    /// Hash everything the painter shows.
    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.rev).put(&self.sel).put(&self.top);
    }
}

#[cfg(test)]
mod tests;
