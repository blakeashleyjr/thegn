//! Frontend-neutral state for a worktree file drawer.
//!
//! Filesystem access belongs to the authenticated client/authority boundary;
//! this module only accepts the resulting listing and bounded read. Keeping
//! selection and focus here lets frontends render the same drawer behavior
//! without owning filesystem policy.

use std::sync::atomic::{AtomicU64, Ordering};

/// Request handles cross async boundaries and may outlive their drawer state.
/// Allocate IDs process-wide so a response from another worktree or an earlier
/// drawer incarnation can never match a newly created state by counter alone.
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn next_request_id() -> u64 {
    NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

/// A directory or file returned by an authenticated listing operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// Path relative to the selected worktree.
    pub path: String,
    /// Whether this row can be opened as a directory or read as a file.
    pub kind: EntryKind,
    /// File size when known.
    pub size: Option<u64>,
}

/// The kind of an entry in the drawer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A directory that can be listed.
    Directory,
    /// A regular file that can be read.
    File,
}

/// A bounded read result from an authenticated file-read operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRead {
    /// Path relative to the selected worktree.
    pub path: String,
    /// Bytes returned by the authority.
    pub bytes: Vec<u8>,
    /// True when the authority stopped at its read limit.
    pub truncated: bool,
}

/// Opaque identity for one directory-list request.
#[derive(Debug, PartialEq, Eq)]
pub struct ListingRequest {
    id: u64,
    path: String,
}

/// Opaque identity for one preview request.
#[derive(Debug, PartialEq, Eq)]
pub struct ReadRequest {
    id: u64,
    path: String,
}

/// Per-worktree drawer presentation state.
///
/// A frontend may keep one value per worktree. Replacing a listing preserves
/// selection by path when possible; closing hides the drawer without dropping
/// its cached listing, selection, or read, so reopening reuses that data.
#[derive(Debug, Default)]
pub struct FileDrawerState {
    open: bool,
    focused: bool,
    entries: Vec<FileEntry>,
    selected: Option<usize>,
    current_path: String,
    read: Option<FileRead>,
    listing_request_id: Option<u64>,
    read_request_id: Option<u64>,
}

// Request identities are ownership capabilities, not presentation state. A
// presentation clone intentionally drops them, so value equality does too.
impl PartialEq for FileDrawerState {
    fn eq(&self, other: &Self) -> bool {
        self.open == other.open
            && self.focused == other.focused
            && self.entries == other.entries
            && self.selected == other.selected
            && self.current_path == other.current_path
            && self.read == other.read
    }
}

impl Eq for FileDrawerState {}

impl Clone for FileDrawerState {
    /// Copy the visible drawer state without inheriting requests owned by the
    /// original instance. Async completions must remain bound to their creator.
    fn clone(&self) -> Self {
        Self {
            open: self.open,
            focused: self.focused,
            entries: self.entries.clone(),
            selected: self.selected,
            current_path: self.current_path.clone(),
            read: self.read.clone(),
            listing_request_id: None,
            read_request_id: None,
        }
    }
}

impl FileDrawerState {
    /// Whether the drawer is visible.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Whether keyboard input belongs to the drawer in this frontend.
    pub fn is_focused(&self) -> bool {
        self.focused
    }

    /// The currently displayed directory, relative to its worktree.
    pub fn current_path(&self) -> &str {
        &self.current_path
    }

    /// The current listing.
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// The selected entry, if the listing is nonempty.
    pub fn selected(&self) -> Option<&FileEntry> {
        self.selected.and_then(|index| self.entries.get(index))
    }

    /// The most recent bounded read, if one was supplied for the selection.
    pub fn read(&self) -> Option<&FileRead> {
        self.read.as_ref()
    }

    /// Open or reuse the drawer and focus it for this frontend.
    pub fn open(&mut self) {
        self.open = true;
        self.focused = true;
    }

    /// Change local keyboard focus without changing shared drawer visibility.
    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused && self.open;
    }

    /// Hide the drawer and return focus to the frontend's center surface.
    /// Cached listing and selection remain available for the next open.
    pub fn close(&mut self) {
        self.open = false;
        self.focused = false;
    }

    /// Start a listing request. Only the newest request can update this state.
    pub fn begin_listing(&mut self, path: impl Into<String>) -> ListingRequest {
        let id = next_request_id();
        self.listing_request_id = Some(id);
        ListingRequest {
            id,
            path: path.into(),
        }
    }

    /// Apply a listing if it still belongs to the newest request.
    pub fn set_listing(&mut self, request: ListingRequest, entries: Vec<FileEntry>) -> bool {
        if Some(request.id) != self.listing_request_id {
            return false;
        }
        self.listing_request_id = None;
        let selected_path = self.selected().map(|entry| entry.path.clone());
        self.current_path = request.path;
        self.entries = entries;
        self.selected = selected_path
            .and_then(|path| self.entries.iter().position(|entry| entry.path == path))
            .or_else(|| (!self.entries.is_empty()).then_some(0));
        self.read_request_id = Some(next_request_id());
        if self.read.as_ref().is_some_and(|read| {
            self.selected()
                .is_none_or(|entry| entry.path != read.path || entry.kind != EntryKind::File)
        }) {
            self.read = None;
        }
        true
    }

    /// Select a row by index. Returns false when the listing is empty or the
    /// index is outside it; an unchanged selection is still a successful pick.
    pub fn pick(&mut self, index: usize) -> bool {
        if index >= self.entries.len() {
            return false;
        }
        if self.selected != Some(index) {
            self.selected = Some(index);
            self.read = None;
            self.read_request_id = Some(next_request_id());
        }
        true
    }

    /// Cycle selection by a signed number of rows, wrapping at either end.
    /// Returns false when there are no entries.
    pub fn cycle(&mut self, delta: isize) -> bool {
        if self.entries.is_empty() {
            self.selected = None;
            return false;
        }
        let current = self.selected.unwrap_or(0).min(self.entries.len() - 1);
        let len = self.entries.len() as i128;
        let next = (current as i128 + delta as i128).rem_euclid(len) as usize;
        self.pick(next)
    }

    /// Start a preview request for the selected file, if there is one.
    pub fn begin_read(&mut self) -> Option<ReadRequest> {
        let entry = self.selected()?;
        if entry.kind != EntryKind::File {
            return None;
        }
        let path = entry.path.clone();
        let id = next_request_id();
        self.read_request_id = Some(id);
        Some(ReadRequest { id, path })
    }

    /// Associate an authenticated read with its selected file. A newer request
    /// for the same path supersedes an older response.
    pub fn set_read(&mut self, request: ReadRequest, read: FileRead) -> bool {
        if Some(request.id) != self.read_request_id || request.path != read.path {
            return false;
        }
        if !self.selected().is_some_and(|entry| {
            entry.kind == EntryKind::File && entry.path == read.path && entry.path == request.path
        }) {
            return false;
        }
        self.read_request_id = None;
        self.read = Some(read);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> FileEntry {
        FileEntry {
            path: path.into(),
            kind: EntryKind::File,
            size: Some(3),
        }
    }

    #[test]
    fn open_close_and_reopen_reuse_the_worktree_listing_and_selection() {
        let mut drawer = FileDrawerState::default();
        let listing = drawer.begin_listing("src");
        assert!(drawer.set_listing(listing, vec![file("src/a.rs"), file("src/b.rs")]));
        assert!(drawer.pick(1));

        drawer.open();
        assert!(drawer.is_open() && drawer.is_focused());
        drawer.set_focused(false);
        assert!(drawer.is_open() && !drawer.is_focused());
        drawer.close();
        assert!(!drawer.is_open() && !drawer.is_focused());
        drawer.open();

        assert_eq!(drawer.current_path(), "src");
        assert_eq!(
            drawer.selected().map(|row| row.path.as_str()),
            Some("src/b.rs")
        );
    }

    #[test]
    fn selection_cycles_wrap_and_listing_refresh_preserves_path() {
        let mut drawer = FileDrawerState::default();
        let listing = drawer.begin_listing(".");
        assert!(drawer.set_listing(listing, vec![file("a"), file("b"), file("c")]));
        assert!(drawer.cycle(-1));
        assert_eq!(drawer.selected().map(|row| row.path.as_str()), Some("c"));
        assert!(drawer.cycle(1));
        assert_eq!(drawer.selected().map(|row| row.path.as_str()), Some("a"));
        assert!(drawer.pick(1));

        let listing = drawer.begin_listing(".");
        assert!(drawer.set_listing(listing, vec![file("b"), file("d")]));
        assert_eq!(drawer.selected().map(|row| row.path.as_str()), Some("b"));
        assert!(!drawer.pick(9));
    }

    #[test]
    fn only_the_current_selected_file_accepts_a_read_result() {
        let mut drawer = FileDrawerState::default();
        let listing = drawer.begin_listing(".");
        assert!(drawer.set_listing(listing, vec![file("a"), file("b")]));
        let request = drawer.begin_read().unwrap();
        let body = FileRead {
            path: "a".into(),
            bytes: b"one".to_vec(),
            truncated: false,
        };
        assert!(drawer.set_read(request, body.clone()));
        assert_eq!(drawer.read(), Some(&body));

        assert!(drawer.pick(1));
        assert!(drawer.read().is_none());
    }

    #[test]
    fn cloning_visible_state_does_not_copy_pending_requests() {
        let mut original = FileDrawerState::default();
        let listing = original.begin_listing("src");
        let mut clone = original.clone();
        assert_eq!(clone, original);
        assert!(!clone.set_listing(listing, vec![file("src/a.rs")]));
        let listing = original.begin_listing("src");
        assert!(original.set_listing(listing, vec![file("src/a.rs")]));

        let pending = original.begin_read().unwrap();
        clone = original.clone();
        assert_eq!(clone, original);
        assert!(!clone.set_read(
            pending,
            FileRead {
                path: "src/a.rs".into(),
                bytes: b"stale".to_vec(),
                truncated: false,
            },
        ));
    }

    #[test]
    fn stale_listing_and_same_path_read_responses_are_rejected() {
        let mut drawer = FileDrawerState::default();
        let old_listing = drawer.begin_listing("old");
        let latest_listing = drawer.begin_listing("new");
        assert!(!drawer.set_listing(old_listing, vec![file("old/a")]));
        assert!(drawer.set_listing(latest_listing, vec![file("new/a")]));

        let older = drawer.begin_read().unwrap();
        let newer = drawer.begin_read().unwrap();
        let response = |bytes: &'static [u8]| FileRead {
            path: "new/a".into(),
            bytes: bytes.to_vec(),
            truncated: false,
        };
        assert!(!drawer.set_read(older, response(b"stale")));
        assert!(drawer.set_read(newer, response(b"fresh")));
        assert_eq!(
            drawer.read().map(|read| read.bytes.as_slice()),
            Some(&b"fresh"[..])
        );
    }

    #[test]
    fn requests_cannot_cross_worktree_states_with_matching_paths() {
        let mut worktree_a = FileDrawerState::default();
        let mut worktree_b = FileDrawerState::default();

        let listing_a = worktree_a.begin_listing("src");
        let listing_b = worktree_b.begin_listing("src");
        assert!(!worktree_b.set_listing(listing_a, vec![file("src/main.rs")]));
        // The rejected move consumed the request, so A starts its own current
        // request. Both independent states now contain the same relative path.
        let listing_a = worktree_a.begin_listing("src");
        assert!(worktree_a.set_listing(listing_a, vec![file("src/main.rs")]));
        assert!(worktree_b.set_listing(listing_b, vec![file("src/main.rs")]));

        let read_a = worktree_a.begin_read().unwrap();
        let read_b = worktree_b.begin_read().unwrap();
        assert!(!worktree_b.set_read(
            read_a,
            FileRead {
                path: "src/main.rs".into(),
                bytes: b"worktree A".to_vec(),
                truncated: false,
            },
        ));
        assert!(worktree_b.set_read(
            read_b,
            FileRead {
                path: "src/main.rs".into(),
                bytes: b"worktree B".to_vec(),
                truncated: false,
            },
        ));
    }

    #[test]
    fn responses_from_a_discarded_drawer_are_rejected_by_its_replacement() {
        let mut old_drawer = FileDrawerState::default();
        let listing = old_drawer.begin_listing("src");

        let mut new_drawer = FileDrawerState::default();
        let replacement_listing = new_drawer.begin_listing("src");
        assert!(!new_drawer.set_listing(listing, vec![file("src/main.rs")]));
        assert!(new_drawer.set_listing(replacement_listing, vec![file("src/main.rs")]));

        let outstanding_read = new_drawer.begin_read().unwrap();
        let mut replacement = FileDrawerState::default();
        let listing = replacement.begin_listing("src");
        assert!(replacement.set_listing(listing, vec![file("src/main.rs")]));
        assert!(!replacement.set_read(
            outstanding_read,
            FileRead {
                path: "src/main.rs".into(),
                bytes: b"stale drawer".to_vec(),
                truncated: false,
            },
        ));
    }

    #[test]
    fn refreshed_file_to_directory_clears_cached_preview() {
        let mut drawer = FileDrawerState::default();
        let listing = drawer.begin_listing(".");
        assert!(drawer.set_listing(listing, vec![file("same")]));
        let request = drawer.begin_read().unwrap();
        assert!(drawer.set_read(
            request,
            FileRead {
                path: "same".into(),
                bytes: b"cached".to_vec(),
                truncated: false,
            },
        ));

        let listing = drawer.begin_listing(".");
        assert!(drawer.set_listing(
            listing,
            vec![FileEntry {
                path: "same".into(),
                kind: EntryKind::Directory,
                size: None,
            }],
        ));
        assert!(drawer.read().is_none());
        assert!(drawer.begin_read().is_none());
    }

    #[test]
    fn cycle_handles_signed_extremes_from_a_nonzero_index() {
        let mut drawer = FileDrawerState::default();
        let listing = drawer.begin_listing(".");
        assert!(drawer.set_listing(listing, vec![file("a"), file("b"), file("c")]));
        assert!(drawer.pick(1));

        assert!(drawer.cycle(isize::MAX));
        let max_index = (1_i128 + isize::MAX as i128).rem_euclid(3) as usize;
        assert_eq!(
            drawer.selected().map(|entry| entry.path.as_str()),
            Some(["a", "b", "c"][max_index])
        );
        assert!(drawer.pick(1));
        assert!(drawer.cycle(isize::MIN));
        let min_index = (1_i128 + isize::MIN as i128).rem_euclid(3) as usize;
        assert_eq!(
            drawer.selected().map(|entry| entry.path.as_str()),
            Some(["a", "b", "c"][min_index])
        );
    }
}
