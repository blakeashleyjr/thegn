//! The help pages: every authored page under `docs/help/`, as the TUI compiles
//! the same files into its binary.
//!
//! The list is spelled out (an `include_str!` needs a literal path) and a test
//! checks it against the directory, so a page added to `docs/help/` and not
//! here fails the build rather than silently missing from the GUI.
//!
//! **The desktop client embeds every page. The browser bundle embeds only a
//! small core** (the welcome page, how to use the help, getting started, the
//! command palette: 12 KB of the 586 KB of pages) and **fetches the rest** from
//! `help-pages.txt`, built next to the wasm by `gui/web/build.sh`, the first
//! time the help is opened ([`needs_fetch`]). The pages are the largest single
//! thing in the bundle that most sessions never read. If the fetch fails (the
//! server is gone, the page is offline) the core pages keep working and the app
//! says so; opening the help again tries once more.
//!
//! The pages the TUI generates at runtime are generated here too: the
//! keybindings page is built from the GUI's own keymap ([`super::help`]).

use std::sync::Mutex;

use super::markdown::{Meta, split_frontmatter};

/// Every authored page's source, front matter included (the desktop client
/// embeds them all).
#[cfg(not(target_arch = "wasm32"))]
pub const SOURCES: &[&str] = &[
    include_str!("../../../../docs/help/acknowledgments.md"),
    include_str!("../../../../docs/help/agent-integrations.md"),
    include_str!("../../../../docs/help/ai-usage.md"),
    include_str!("../../../../docs/help/atuin.md"),
    include_str!("../../../../docs/help/automations.md"),
    include_str!("../../../../docs/help/bars.md"),
    include_str!("../../../../docs/help/best-practices.md"),
    include_str!("../../../../docs/help/builders.md"),
    include_str!("../../../../docs/help/calendar.md"),
    include_str!("../../../../docs/help/cli-ui-inventory.md"),
    include_str!("../../../../docs/help/cli.md"),
    include_str!("../../../../docs/help/cloud-workers.md"),
    include_str!("../../../../docs/help/command-palette.md"),
    include_str!("../../../../docs/help/comparison.md"),
    include_str!("../../../../docs/help/configuration.md"),
    include_str!("../../../../docs/help/copy-and-select.md"),
    include_str!("../../../../docs/help/daemon-and-sessions.md"),
    include_str!("../../../../docs/help/debugging.md"),
    include_str!("../../../../docs/help/device-pairing-security.md"),
    include_str!("../../../../docs/help/drawer-and-corner.md"),
    include_str!("../../../../docs/help/environments.md"),
    include_str!("../../../../docs/help/getting-started.md"),
    include_str!("../../../../docs/help/git-and-diffs.md"),
    include_str!("../../../../docs/help/help.md"),
    include_str!("../../../../docs/help/inbox.md"),
    include_str!("../../../../docs/help/index.md"),
    include_str!("../../../../docs/help/known-limitations.md"),
    include_str!("../../../../docs/help/lead.md"),
    include_str!("../../../../docs/help/media.md"),
    include_str!("../../../../docs/help/merge-queue.md"),
    include_str!("../../../../docs/help/mobile-access.md"),
    include_str!("../../../../docs/help/native-client.md"),
    include_str!("../../../../docs/help/notifications.md"),
    include_str!("../../../../docs/help/onboarding.md"),
    include_str!("../../../../docs/help/panel.md"),
    include_str!("../../../../docs/help/pipeline-board.md"),
    include_str!("../../../../docs/help/plugin-sandboxing.md"),
    include_str!("../../../../docs/help/plugins.md"),
    include_str!("../../../../docs/help/pr-queue.md"),
    include_str!("../../../../docs/help/privacy.md"),
    include_str!("../../../../docs/help/projects.md"),
    include_str!("../../../../docs/help/quick-reference.md"),
    include_str!("../../../../docs/help/release-channels.md"),
    include_str!("../../../../docs/help/remote-offload.md"),
    include_str!("../../../../docs/help/review-a-pr.md"),
    include_str!("../../../../docs/help/sandbox-backends.md"),
    include_str!("../../../../docs/help/sandbox-devcontainers.md"),
    include_str!("../../../../docs/help/sandbox-network.md"),
    include_str!("../../../../docs/help/sandbox-profiles.md"),
    include_str!("../../../../docs/help/sandbox-resources.md"),
    include_str!("../../../../docs/help/sandbox-security-model.md"),
    include_str!("../../../../docs/help/sandboxing.md"),
    include_str!("../../../../docs/help/search-replace.md"),
    include_str!("../../../../docs/help/search.md"),
    include_str!("../../../../docs/help/share-and-forward.md"),
    include_str!("../../../../docs/help/sidebar.md"),
    include_str!("../../../../docs/help/skills.md"),
    include_str!("../../../../docs/help/sprites.md"),
    include_str!("../../../../docs/help/stop-owned-work.md"),
    include_str!("../../../../docs/help/system-monitor.md"),
    include_str!("../../../../docs/help/terminal-and-panes.md"),
    include_str!("../../../../docs/help/terminal-compatibility.md"),
    include_str!("../../../../docs/help/theming.md"),
    include_str!("../../../../docs/help/troubleshooting.md"),
    include_str!("../../../../docs/help/two-instances.md"),
    include_str!("../../../../docs/help/upgrading-and-uninstalling.md"),
    include_str!("../../../../docs/help/vercel-sandbox.md"),
    include_str!("../../../../docs/help/voice.md"),
    include_str!("../../../../docs/help/workflows.md"),
    include_str!("../../../../docs/help/workspaces-and-worktrees.md"),
    include_str!("../../../../docs/help/wsl2.md"),
];

/// The pages the browser bundle embeds: enough to open the help offline and
/// see what it is. The rest arrive with [`Pages::install`].
#[cfg(target_arch = "wasm32")]
pub const SOURCES: &[&str] = &[
    include_str!("../../../../docs/help/index.md"),
    include_str!("../../../../docs/help/help.md"),
    include_str!("../../../../docs/help/getting-started.md"),
    include_str!("../../../../docs/help/command-palette.md"),
];

/// Whether this build has more pages to fetch than it embeds.
pub const fn needs_fetch() -> bool {
    cfg!(target_arch = "wasm32")
}

/// The most pages and the most bytes of one page a fetched bundle may carry:
/// it is read from a server, so it is bounded, not trusted.
pub const MAX_PAGES: usize = 256;
/// The most bytes one fetched page may have.
pub const MAX_PAGE_BYTES: usize = 256 * 1024;
/// The separator between pages in the fetched bundle (ASCII record
/// separator: it cannot occur in the markdown).
pub const SEPARATOR: char = '\u{1e}';

/// The fetched bundle's pages, or why it is refused.
pub fn parse_bundle(text: &str) -> Result<Vec<String>, String> {
    let pages: Vec<String> = text
        .split(SEPARATOR)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    if pages.is_empty() {
        return Err("the help bundle has no pages".into());
    }
    if pages.len() > MAX_PAGES {
        return Err(format!("the help bundle has more than {MAX_PAGES} pages"));
    }
    if let Some(big) = pages.iter().find(|p| p.len() > MAX_PAGE_BYTES) {
        return Err(format!(
            "a help page is {} bytes; the limit is {MAX_PAGE_BYTES}",
            big.len()
        ));
    }
    Ok(pages)
}

/// The pages in force: what the build embeds until a fetched set is
/// installed, then that set. Strings are leaked once when installed (the pages
/// live as long as the program, and the index borrows them).
pub struct Pages {
    state: Mutex<State>,
    embedded: &'static [&'static str],
}

#[derive(Default)]
struct State {
    loaded: Option<&'static [&'static str]>,
    index: Option<&'static Index>,
}

impl Pages {
    /// Pages over `embedded`.
    pub const fn new(embedded: &'static [&'static str]) -> Self {
        Self {
            state: Mutex::new(State {
                loaded: None,
                index: None,
            }),
            embedded,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The sources in force.
    pub fn sources(&self) -> &'static [&'static str] {
        self.lock().loaded.unwrap_or(self.embedded)
    }

    /// The index of the sources in force, built on first use and again after
    /// an install.
    pub fn index(&self) -> &'static Index {
        let mut st = self.lock();
        if let Some(i) = st.index {
            return i;
        }
        let sources = st.loaded.unwrap_or(self.embedded);
        let index: &'static Index = Box::leak(Box::new(Index::build(sources)));
        st.index = Some(index);
        index
    }

    /// Replace the pages with a fetched set. The embedded pages stay in the
    /// set (a bundle that lacks one must not lose it). `true` when the pages
    /// in force changed.
    pub fn install(&self, fetched: Vec<String>) -> bool {
        if fetched.is_empty() {
            return false;
        }
        let mut all: Vec<&'static str> = Vec::with_capacity(self.embedded.len() + fetched.len());
        let fetched: Vec<&'static str> = fetched
            .into_iter()
            .map(|p| &*Box::leak(p.into_boxed_str()))
            .collect();
        let ids: std::collections::HashSet<String> =
            fetched.iter().map(|p| split_frontmatter(p).0.id).collect();
        all.extend(
            self.embedded
                .iter()
                .copied()
                .filter(|e| !ids.contains(&split_frontmatter(e).0.id)),
        );
        all.extend(fetched);
        let mut st = self.lock();
        st.loaded = Some(Box::leak(all.into_boxed_slice()));
        st.index = None;
        true
    }

    /// Whether a fetched set has been installed.
    pub fn is_complete(&self) -> bool {
        !needs_fetch() || self.lock().loaded.is_some()
    }
}

/// The pages this process shows.
pub static PAGES: Pages = Pages::new(SOURCES);

/// One page of the help.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageInfo {
    /// Id, title, order and parent from the front matter.
    pub meta: Meta,
    /// Index into the source list the index was built from.
    pub source: usize,
    /// Nesting depth in the contents (`0` top level).
    pub depth: u8,
}

/// The pages in contents order: roots by `order` then title, each followed by
/// its children.
#[derive(Debug)]
pub struct Index {
    /// The pages, in order.
    pub pages: Vec<PageInfo>,
}

impl Index {
    /// Build the index from `sources` (tests pass their own).
    pub fn build(sources: &[&str]) -> Self {
        let mut flat: Vec<PageInfo> = sources
            .iter()
            .enumerate()
            .map(|(source, s)| {
                let (mut meta, _) = split_frontmatter(s);
                if meta.title.is_empty() {
                    meta.title = meta.id.clone();
                }
                PageInfo {
                    meta,
                    source,
                    depth: 0,
                }
            })
            .filter(|p| !p.meta.id.is_empty())
            .collect();
        flat.sort_by(|a, b| {
            a.meta
                .order
                .cmp(&b.meta.order)
                .then_with(|| a.meta.title.cmp(&b.meta.title))
        });
        let ids: Vec<String> = flat.iter().map(|p| p.meta.id.clone()).collect();
        let is_child = |p: &PageInfo| {
            p.meta
                .parent
                .as_ref()
                .is_some_and(|par| ids.contains(par) && *par != p.meta.id)
        };
        let mut out: Vec<PageInfo> = Vec::with_capacity(flat.len());
        for root in flat.iter().filter(|p| !is_child(p)) {
            out.push(root.clone());
            for child in flat
                .iter()
                .filter(|c| is_child(c) && c.meta.parent.as_deref() == Some(root.meta.id.as_str()))
            {
                out.push(PageInfo {
                    depth: 1,
                    ..child.clone()
                });
            }
        }
        // A child whose parent is itself a child (never in the shipped pages)
        // would be dropped above: list it at the top level instead of losing it.
        for p in &flat {
            if !out.iter().any(|o| o.meta.id == p.meta.id) {
                out.push(p.clone());
            }
        }
        Self { pages: out }
    }

    /// The page with this id.
    pub fn find(&self, id: &str) -> Option<usize> {
        self.pages.iter().position(|p| p.meta.id == id)
    }
}

/// The index of the pages in force (see [`Pages::index`]).
pub fn index() -> &'static Index {
    PAGES.index()
}

/// The body (after the front matter) of the page at `idx` in the index.
pub fn body(idx: usize) -> &'static str {
    PAGES
        .index()
        .pages
        .get(idx)
        .map_or("", |p| split_frontmatter(PAGES.sources()[p.source]).1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CORE: &[&str] = &[
        "---\nid: welcome\ntitle: Welcome\norder: 0\n---\nhello",
        "---\nid: keep\ntitle: Keep\norder: 5\n---\nonly in the core",
    ];

    #[test]
    fn a_fetched_set_extends_the_embedded_core_and_wins_where_it_overlaps() {
        let pages = Pages::new(CORE);
        assert_eq!(pages.index().pages.len(), 2, "the core alone");
        assert_eq!(pages.sources().len(), 2);
        assert!(
            !pages.install(Vec::new()),
            "nothing fetched changes nothing"
        );
        assert!(pages.install(vec![
            "---\nid: welcome\ntitle: Welcome again\norder: 0\n---\nfetched".into(),
            "---\nid: more\ntitle: More\norder: 9\n---\nmore".into(),
        ]));
        let ids: Vec<&str> = pages
            .index()
            .pages
            .iter()
            .map(|p| p.meta.id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["welcome", "keep", "more"],
            "a page the bundle lacks is kept"
        );
        let welcome = pages.index().find("welcome").unwrap();
        assert_eq!(pages.index().pages[welcome].meta.title, "Welcome again");
        // The body is read from the sources in force.
        let body = split_frontmatter(pages.sources()[pages.index().pages[welcome].source]).1;
        assert_eq!(body.trim(), "fetched");
    }

    #[test]
    fn the_bundle_is_split_on_the_record_separator_and_bounded() {
        let bundle = format!("---\nid: a\n---\nx{SEPARATOR}\n---\nid: b\n---\ny\n{SEPARATOR}  ");
        let pages = parse_bundle(&bundle).unwrap();
        assert_eq!(pages.len(), 2, "empty trailing pages are dropped");
        assert!(parse_bundle("").is_err() && parse_bundle(" ").is_err());
        let many = (0..=MAX_PAGES)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join(&SEPARATOR.to_string());
        assert!(parse_bundle(&many).unwrap_err().contains("more than"));
        let big = "x".repeat(MAX_PAGE_BYTES + 1);
        assert!(parse_bundle(&big).unwrap_err().contains("limit"));
    }

    #[test]
    fn a_page_that_never_arrives_leaves_the_core_in_force() {
        let pages = Pages::new(CORE);
        // A failed fetch installs nothing: the embedded pages are what is shown.
        assert_eq!(pages.sources(), CORE);
        assert_eq!(pages.index().pages.len(), CORE.len());
    }

    #[test]
    fn the_list_is_the_directory() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/help");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".md"))
            .collect();
        on_disk.sort();
        let listed: Vec<&str> = vec![
            "acknowledgments.md",
            "agent-integrations.md",
            "ai-usage.md",
            "atuin.md",
            "automations.md",
            "bars.md",
            "best-practices.md",
            "builders.md",
            "calendar.md",
            "cli-ui-inventory.md",
            "cli.md",
            "cloud-workers.md",
            "command-palette.md",
            "comparison.md",
            "configuration.md",
            "copy-and-select.md",
            "daemon-and-sessions.md",
            "debugging.md",
            "device-pairing-security.md",
            "drawer-and-corner.md",
            "environments.md",
            "getting-started.md",
            "git-and-diffs.md",
            "help.md",
            "inbox.md",
            "index.md",
            "known-limitations.md",
            "lead.md",
            "media.md",
            "merge-queue.md",
            "mobile-access.md",
            "native-client.md",
            "notifications.md",
            "onboarding.md",
            "panel.md",
            "pipeline-board.md",
            "plugin-sandboxing.md",
            "plugins.md",
            "pr-queue.md",
            "privacy.md",
            "projects.md",
            "quick-reference.md",
            "release-channels.md",
            "remote-offload.md",
            "review-a-pr.md",
            "sandbox-backends.md",
            "sandbox-devcontainers.md",
            "sandbox-network.md",
            "sandbox-profiles.md",
            "sandbox-resources.md",
            "sandbox-security-model.md",
            "sandboxing.md",
            "search-replace.md",
            "search.md",
            "share-and-forward.md",
            "sidebar.md",
            "skills.md",
            "sprites.md",
            "stop-owned-work.md",
            "system-monitor.md",
            "terminal-and-panes.md",
            "terminal-compatibility.md",
            "theming.md",
            "troubleshooting.md",
            "two-instances.md",
            "upgrading-and-uninstalling.md",
            "vercel-sandbox.md",
            "voice.md",
            "workflows.md",
            "workspaces-and-worktrees.md",
            "wsl2.md",
        ];
        assert_eq!(
            on_disk, listed,
            "add the new page to SOURCES (and a name here)"
        );
        assert_eq!(SOURCES.len(), listed.len());
    }

    #[test]
    fn every_page_has_an_id_and_a_title_and_ids_are_unique() {
        let idx = index();
        assert_eq!(
            idx.pages.len(),
            SOURCES.len(),
            "no page lost to a missing id"
        );
        for (i, p) in idx.pages.iter().enumerate() {
            assert!(!p.meta.title.is_empty(), "{}", p.meta.id);
            assert!(
                idx.pages[i + 1..].iter().all(|o| o.meta.id != p.meta.id),
                "duplicate id {}",
                p.meta.id
            );
            assert!(!body(i).trim().is_empty(), "{} has no body", p.meta.id);
        }
    }

    #[test]
    fn children_follow_their_parent_and_roots_sort_by_order() {
        let src = [
            "---\nid: b\ntitle: B\norder: 2\n---\nx",
            "---\nid: a\ntitle: A\norder: 1\n---\nx",
            "---\nid: a2\ntitle: A2\norder: 9\nparent: a\n---\nx",
            "---\nid: a1\ntitle: A1\norder: 5\nparent: a\n---\nx",
            "---\nid: orphan\ntitle: O\norder: 3\nparent: nowhere\n---\nx",
        ];
        let idx = Index::build(&src);
        let order: Vec<(&str, u8)> = idx
            .pages
            .iter()
            .map(|p| (p.meta.id.as_str(), p.depth))
            .collect();
        assert_eq!(
            order,
            vec![("a", 0), ("a1", 1), ("a2", 1), ("b", 0), ("orphan", 0)]
        );
        assert_eq!(idx.find("b"), Some(3));
        assert_eq!(idx.find("zzz"), None);
    }

    #[test]
    fn every_internal_link_names_a_page_or_a_generated_one() {
        use super::super::markdown::{Block, Span, Target, parse};
        let idx = index();
        let generated = ["keybindings", "config-reference", "actions"];
        let mut missing = Vec::new();
        for (i, p) in idx.pages.iter().enumerate() {
            let mut spans: Vec<&Span> = Vec::new();
            let blocks = parse(body(i));
            for b in &blocks {
                match b {
                    Block::Heading { spans: s, .. } | Block::Para(s) | Block::Quote(s) => {
                        spans.extend(s)
                    }
                    Block::List(items) => items.iter().for_each(|it| spans.extend(&it.spans)),
                    _ => {}
                }
            }
            for s in spans {
                if let Span::Link {
                    target: Target::Page(id),
                    ..
                } = s
                    && idx.find(id).is_none()
                    && !generated.contains(&id.as_str())
                {
                    missing.push(format!("{} -> {id}", p.meta.id));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "links to pages that do not exist: {missing:?}"
        );
    }
}
