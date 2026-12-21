//! Conversion to and from what the host persists today, so the host can adopt
//! the model without a behaviour change or a lost field.
//!
//! The host writes one `group_tabs` row per tab: `pane_tree` (the
//! [`CenterTree`] as JSON), `focused_pane`, and four JSON maps keyed by pane id
//! — `pane_cwds`, `pane_cmds`, `pane_sessions` and the scrollback snapshot.
//! [`PersistedTab`] is exactly those columns (plus two additive ones, below);
//! the group's name, kind and path and the tab's ordinal are columns of the
//! group/tab rows and map onto [`Group`] fields and the tab's position.
//!
//! **Daemon sessions have one source of truth.** The host persists the pane
//! daemon's session id as `ProviderSession { provider: "daemon", id, session }`
//! inside `pane_sessions` (`snapshot::capture_pane_sessions`), reattaches from
//! it on resurrect (`panes.rs` materialize) and kills orphans by it
//! (`session::resurrect`). The model reads those entries into
//! [`PaneSlot::session`] and writes `slot.session` back the same way, so a
//! restored pane reattaches instead of respawning. Any other provider stays in
//! [`PaneSlot::provider`].
//!
//! **Two additive columns**, `pane_tools` and `pane_titles`, carry the tool
//! name and the pane name. The host has no column for either today (it loses
//! tool identity on restart); a host that adopts the model adds them, or
//! ignores the fields and loses them exactly as it does now.
//!
//! **The cwd, last command and scrollback are not in the model**
//! ([`Captures`]): loading yields them beside the tab, saving takes them.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::center::{CenterTree, PaneId};
use crate::geom::Rect;

use super::repair::{leftmost_visible, repair_tree};
use super::{
    Captures, DAEMON_PROVIDER, Group, IdKind, LOCAL_ID_BASE, OpError, PaneCapture, PaneCmd,
    PaneSlot, ProviderSession, SessionModel, SessionOp, Tab, TabId, TreeFault,
};

/// The rectangle a restored tab's stale focus is resolved over. The host
/// resolves it over the live center rect; none exists at load time, and which
/// pane is leftmost does not depend on the size for any real layout.
const CANONICAL_CENTER: Rect = Rect {
    x: 0,
    y: 0,
    cols: 200,
    rows: 50,
};

/// The persisted columns of one tab (the host's `GroupTabRow`, minus the
/// group name and ordinal). Empty strings mean "none", as in the host.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedTab {
    /// Chip title; empty falls back to the ordinal.
    pub title: String,
    /// `CenterTree` JSON (`{"Leaf":0}`, `{"Split":{"dir":"Row","children":[…]}}`).
    pub pane_tree: String,
    /// The focused leaf.
    pub focused_pane: i64,
    /// `{"<pane id>": "<cwd>"}`.
    pub pane_cwds: String,
    /// `{"<pane id>": {"argv": […], "cwd": …}}`.
    pub pane_cmds: String,
    /// `{"<pane id>": {"provider": …, "id": …, "session": …}}`.
    pub pane_sessions: String,
    /// `{"<pane id>": "<scrollback tail>"}`.
    pub scrollback_snapshot: String,
    /// `{"<pane id>": "<tool name>"}`. Additive: the host has no such column.
    pub pane_tools: String,
    /// `{"<pane id>": "<pane name>"}`. Additive: the host has no such column.
    pub pane_titles: String,
}

/// A tab rebuilt from its persisted row, with what must not live in the model.
#[derive(Debug, Clone, PartialEq)]
pub struct Restored {
    /// The tab, with ids as persisted (use [`SessionModel::adopt_group_op`] to
    /// move a whole group onto fresh ids).
    pub tab: Tab,
    /// The per-pane cwd, last command and scrollback tail, for the authority's
    /// [`Captures`] table.
    pub captures: Captures,
    /// Whether the tree had to be repaired or fell back to a single pane.
    pub repaired: bool,
}

/// Parse a persisted JSON map; empty or malformed is an empty map, as the host
/// does.
fn parse_map<T: serde::de::DeserializeOwned>(json: &str) -> BTreeMap<PaneId, T> {
    if json.is_empty() {
        return BTreeMap::new();
    }
    serde_json::from_str(json).unwrap_or_default()
}

/// Serialize a per-pane map; an empty map is the empty string.
fn dump_map<T: Serialize>(map: &BTreeMap<PaneId, T>) -> String {
    if map.is_empty() {
        String::new()
    } else {
        serde_json::to_string(map).unwrap_or_default()
    }
}

impl Tab {
    /// Rebuild a tab from its persisted columns, as the host's
    /// `Tab::from_row` does — with the host's *keep what is there* attitude to
    /// a tree it wrote itself. A tree that does not parse degrades to a single
    /// pane `0` (the host's fallback); a tree that parses but is unsound (an
    /// empty stack from the old `remove` bug, a repeated leaf, a stale stack
    /// `active`, a bad weight) is **repaired** ([`repair_tree`]) rather than
    /// discarded, so its other panes — and their daemon sessions — survive.
    /// A `focused_pane` that is not a leaf becomes the host's choice, the
    /// leftmost visible pane. Malformed maps yield no hints; an empty title
    /// becomes `ordinal + 1`.
    pub fn from_persisted(id: TabId, ordinal: i64, row: &PersistedTab) -> Restored {
        // A tree that does not parse is the host's single-pane fallback below.
        let parsed = serde_json::from_str::<CenterTree>(&row.pane_tree);
        let mut repaired = parsed.is_err();
        let tree = parsed
            .ok()
            .and_then(|t| {
                let fixed = repair_tree(&t);
                repaired |= fixed.as_ref() != Some(&t);
                fixed
            })
            .unwrap_or(CenterTree::Leaf(0));
        let cwds: BTreeMap<PaneId, String> = parse_map(&row.pane_cwds);
        let cmds: BTreeMap<PaneId, PaneCmd> = parse_map(&row.pane_cmds);
        let providers: BTreeMap<PaneId, ProviderSession> = parse_map(&row.pane_sessions);
        let scrollback: BTreeMap<PaneId, String> = parse_map(&row.scrollback_snapshot);
        let tools: BTreeMap<PaneId, String> = parse_map(&row.pane_tools);
        let titles: BTreeMap<PaneId, String> = parse_map(&row.pane_titles);
        let leaves = tree.pane_ids();
        let mut sessions_seen = BTreeSet::new();
        let mut panes = BTreeMap::new();
        let mut captures = Captures::new();
        for p in &leaves {
            let mut slot = PaneSlot {
                tool: tools.get(p).cloned().filter(|t| !t.is_empty()),
                title: titles.get(p).cloned().filter(|t| !t.is_empty()),
                ..PaneSlot::default()
            };
            match providers.get(p) {
                Some(ps) if ps.provider == DAEMON_PROVIDER => {
                    // One daemon session, one pane: a persisted duplicate (the
                    // tree it came from was already inconsistent) loses it.
                    if !ps.session.is_empty() && sessions_seen.insert(ps.session.clone()) {
                        slot.session = Some(ps.session.clone());
                        slot.sandbox = Some(ps.id.clone()).filter(|i| !i.is_empty());
                    }
                }
                Some(ps) => slot.provider = Some(ps.clone()),
                None => {}
            }
            panes.insert(*p, slot);
            let capture = PaneCapture {
                cwd: cwds.get(p).cloned(),
                program: cmds.get(p).cloned(),
                scrollback: scrollback.get(p).cloned(),
            };
            if !capture.is_empty() {
                captures.insert(*p, capture);
            }
        }
        let focused = u32::try_from(row.focused_pane.max(0))
            .ok()
            .filter(|f| leaves.contains(f))
            .or_else(|| leftmost_visible(&tree, CANONICAL_CENTER))
            .or_else(|| leaves.first().copied())
            .unwrap_or(0);
        let tab = Tab {
            id,
            title: if row.title.is_empty() {
                ordinal.saturating_add(1).to_string()
            } else {
                row.title.clone()
            },
            tree,
            focused,
            panes,
        };
        Restored {
            tab,
            captures,
            repaired,
        }
    }

    /// The persisted columns of this tab, as the host's `Tab::to_row` writes
    /// them (empty maps as empty strings). Zoom is not persisted: a restart
    /// comes back tiled. `captures` supplies the cwd, last command and
    /// scrollback; a pane's daemon session is written as the
    /// `provider: "daemon"` entry the host writes and reads. A pane that has
    /// both a native-exec provider session and a daemon session persists the
    /// provider one (the host's map holds one entry per pane).
    pub fn to_persisted(&self, captures: &Captures) -> PersistedTab {
        let leaves: BTreeSet<PaneId> = self.panes.keys().copied().collect();
        let capture = |f: fn(&PaneCapture) -> Option<String>| -> BTreeMap<PaneId, String> {
            captures
                .iter()
                .filter(|(p, _)| leaves.contains(p))
                .filter_map(|(p, c)| f(c).map(|v| (*p, v)))
                .collect()
        };
        let slot_strings = |f: fn(&PaneSlot) -> Option<String>| -> BTreeMap<PaneId, String> {
            self.panes
                .iter()
                .filter_map(|(p, s)| f(s).map(|v| (*p, v)))
                .collect()
        };
        let cmds: BTreeMap<PaneId, &PaneCmd> = captures
            .iter()
            .filter(|(p, _)| leaves.contains(p))
            .filter_map(|(p, c)| c.program.as_ref().map(|c| (*p, c)))
            .collect();
        let sessions: BTreeMap<PaneId, ProviderSession> = self
            .panes
            .iter()
            .filter_map(|(p, s)| {
                s.provider
                    .clone()
                    .or_else(|| {
                        s.session.as_ref().map(|session| ProviderSession {
                            provider: DAEMON_PROVIDER.to_owned(),
                            id: s.sandbox.clone().unwrap_or_default(),
                            session: session.clone(),
                        })
                    })
                    .map(|ps| (*p, ps))
            })
            .collect();
        PersistedTab {
            title: self.title.clone(),
            pane_tree: serde_json::to_string(&self.tree).unwrap_or_else(|_| "0".into()),
            focused_pane: i64::from(self.focused),
            pane_cwds: dump_map(&capture(|c| c.cwd.clone())),
            pane_cmds: dump_map(&cmds),
            pane_sessions: dump_map(&sessions),
            scrollback_snapshot: dump_map(&capture(|c| c.scrollback.clone())),
            pane_tools: dump_map(&slot_strings(|s| s.tool.clone())),
            pane_titles: dump_map(&slot_strings(|s| s.title.clone())),
        }
    }
}

impl SessionModel {
    /// The op that appends a group built from persisted rows (a resurrect, a
    /// warm adoption), with fresh group, tab and pane ids numbered from this
    /// model's counters — the same job the host's `remap_pane_ids` does for a
    /// cold-resurrected workspace, and what keeps two groups that both came
    /// off the host's shared `Leaf(0)` placeholder from colliding.
    ///
    /// Adoption is an ordinary op ([`SessionOp::AddGroup`]), so followers get
    /// a delta for it. Pass `activate: false` for a warm adoption, which keeps
    /// the active pointers where they are. Nothing is spawned for it until the
    /// group is shown ([`SessionModel::materialize_plan`]), and a captured
    /// session is attached rather than respawned.
    ///
    /// Not a mutation: the caller applies the returned op. Rejects a name
    /// already in use and a group with a structurally unsound tree (run
    /// [`Tab::from_persisted`] first, which repairs). A daemon session that is
    /// already attached to a pane — in this model or earlier in the group — is
    /// dropped from the adopted slot rather than failing the whole group; that
    /// pane materializes fresh.
    pub fn adopt_group_op(&self, mut group: Group, activate: bool) -> Result<SessionOp, OpError> {
        if self.groups.iter().any(|g| g.name == group.name) {
            return Err(OpError::DuplicateGroupName(group.name));
        }
        let mint = |next: &mut u32, kind: IdKind| -> Result<u32, OpError> {
            if *next >= LOCAL_ID_BASE {
                return Err(OpError::IdSpaceExhausted(kind));
            }
            let id = *next;
            *next += 1;
            Ok(id)
        };
        let (mut next_tab, mut next_pane) = (self.next_tab, self.next_pane);
        let mut next_group = self.next_group;
        group.id = mint(&mut next_group, IdKind::Group)?;
        let mut used: BTreeSet<String> = self.sessions().cloned().collect();
        for t in &mut group.tabs {
            if let Some(fault) = TreeFault::of(&t.tree) {
                return Err(OpError::Malformed(super::Violation::MalformedTree {
                    tab: t.id,
                    fault,
                }));
            }
            let olds: BTreeSet<PaneId> = t
                .tree
                .pane_ids()
                .into_iter()
                .chain(t.panes.keys().copied())
                .chain([t.focused])
                .collect();
            let mut map: BTreeMap<PaneId, PaneId> = BTreeMap::new();
            for old in olds {
                map.insert(old, mint(&mut next_pane, IdKind::Pane)?);
            }
            t.id = mint(&mut next_tab, IdKind::Tab)?;
            let to_new = |old: PaneId| map.get(&old).copied().unwrap_or(old);
            t.tree.remap(&mut |p| to_new(p));
            t.panes = std::mem::take(&mut t.panes)
                .into_iter()
                .map(|(p, mut s)| {
                    if let Some(session) = &s.session
                        && !used.insert(session.clone())
                    {
                        s.session = None;
                    }
                    (to_new(p), s)
                })
                .collect();
            t.focused = to_new(t.focused);
        }
        if let Some(session) = &group.drawer.session
            && !used.insert(session.clone())
        {
            group.drawer.session = None;
        }
        Ok(SessionOp::AddGroup { group, activate })
    }
}
