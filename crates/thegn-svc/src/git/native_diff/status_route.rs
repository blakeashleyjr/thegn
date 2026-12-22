//! Verify required persistent-filter status candidates through the owned client.
//!
//! gix's status iterator has no filter hook and hard-codes raw blob comparison.
//! Its repository clone therefore strips `process` and `clean` for the exact
//! required drivers handled here, then this route removes false positives by
//! cleaning candidate files through the shared process registry. Unavailable
//! registry routes fall back to the cache's waited one-shot pipeline. Diff
//! paths may be cleaned once during status verification and again during diff;
//! carrying bytes across that boundary is deferred. Non-required and clean-less
//! process drivers keep gix's existing behavior (THE-701). Because `clean` is
//! stripped, raw bytes matching the index blob are reported clean even when a
//! non-idempotent clean filter would change them, unlike Git. A hung routed
//! filter can block `is_dirty` for about 30 seconds across request, respawn,
//! and retry budgets; the read deadline cannot interrupt that wait. A candidate
//! too large to buffer is hashed by a `git hash-object` child when its `filter`
//! attribute selects one of those drivers, or when its length exceeds `u32::MAX`
//! so gix's full-width size shortcut can disagree with Git's truncated-size
//! rule; any other candidate is kept as gix reported it.

use anyhow::{Context, Result};
use gix::bstr::ByteSlice;
use thegn_core::remote::GitLoc;

use super::{ReapingCache, filter_route};

const STATUS_CLEAN_WHOLE_BUFFER_LIMIT: u64 = 16 * 1024 * 1024;

pub(in crate::git) struct StatusRoute {
    repo: gix::Repository,
    workdir: std::path::PathBuf,
    state: Option<(filter_route::ProcessDrivers, ReapingCache)>,
}

impl StatusRoute {
    pub(super) fn new(repo: gix::Repository, workdir: std::path::PathBuf) -> Self {
        Self {
            repo,
            workdir,
            state: None,
        }
    }

    pub(crate) fn keep(&mut self, item: &gix::status::Item) -> Result<bool> {
        let gix::status::Item::IndexWorktree(gix::status::index_worktree::Item::Modification {
            entry,
            rela_path,
            status:
                gix::status::plumbing::index_as_worktree::EntryStatus::Change(
                    gix::status::plumbing::index_as_worktree::Change::Modification {
                        executable_bit_changed: false,
                        content_change: Some(()),
                        ..
                    },
                ),
            ..
        }) = item
        else {
            return Ok(true);
        };
        let Some(path) = rela_path.to_str().ok() else {
            return Ok(true);
        };
        let pathname = self.workdir.join(path);
        let metadata = match std::fs::symlink_metadata(&pathname) {
            Ok(metadata) if metadata.file_type().is_file() => metadata,
            _ => return Ok(true),
        };
        if size_differs(entry.stat.size, entry.id.is_empty_blob(), metadata.len()) {
            return Ok(true);
        }

        if self.state.is_none() {
            let mut platform = self
                .repo
                .diff_resource_cache(
                    gix::diff::blob::pipeline::Mode::ToGit,
                    gix::diff::blob::pipeline::WorktreeRoots {
                        old_root: None,
                        new_root: Some(self.workdir.clone()),
                    },
                )
                .context("status filter resource cache")?;
            let mut drivers = filter_route::ProcessDrivers::capture(&mut platform);
            drivers.retain_rerouted();
            self.state = Some((drivers, super::new_cache(platform)));
        }

        let Some((drivers, cache)) = self.state.as_mut() else {
            return Ok(true);
        };
        if !may_clean_whole(
            metadata.len(),
            cache
                .platform_mut()
                .filter
                .options
                .large_file_threshold_bytes,
        ) {
            // Only a path routed to a required process driver, or a length
            // above `u32::MAX` where gix's full-width size shortcut can disagree
            // with Git's truncated-size rule, needs its clean result verified.
            // For any other path gix's own comparison already decided the
            // candidate is modified, so hashing the whole file again in a
            // `git hash-object` child would change nothing.
            let routed = drivers.routes(&self.repo, rela_path.as_ref(), cache.platform_mut())?;
            if !needs_streaming_verification(routed, metadata.len()) {
                return Ok(true);
            }
            return clean_hash_streaming(&self.workdir, path)
                .map(|hash| hash != entry.id);
        }
        let cleaned = match drivers.route_status_side(
            &self.repo,
            &self.workdir,
            rela_path.as_ref(),
            path,
            cache.platform_mut(),
        )? {
            filter_route::StatusClean::Cleaned(bytes) => bytes,
            filter_route::StatusClean::NotRouted => return Ok(true),
            filter_route::StatusClean::Unavailable => {
                let raw = std::fs::read(&pathname)
                    .with_context(|| format!("read status filter input {}", pathname.display()))?;
                let platform = cache.platform_mut();
                filter_route::ProcessDrivers::convert_pipeline(
                    &self.repo,
                    &mut platform.filter.worktree_filter,
                    &mut platform.attr_stack,
                    path,
                    &raw,
                )?
            }
        };
        let id = gix::objs::compute_hash(entry.id.kind(), gix::objs::Kind::Blob, &cleaned)?;
        Ok(id != entry.id)
    }
}

/// Ask Git to hash this path through its clean-filter pipeline. Git reads the
/// file and streams it through process filters, so large status candidates do
/// not become a worktree-sized Rust allocation. `run_status` supplies the
/// shared read deadline and child cleanup.
fn clean_hash_streaming(workdir: &std::path::Path, path: &str) -> Result<String> {
    let loc = GitLoc::Local(workdir.to_owned());
    let filter_path = format!("--path={path}");
    let absolute_path = workdir.join(path);
    let absolute_path = absolute_path
        .to_str()
        .context("large status filter path is not valid UTF-8")?;
    let (status, output) =
        super::super::run_status(&loc, &["hash-object", &filter_path, absolute_path])?;
    if status != 0 {
        anyhow::bail!("git hash-object failed while verifying a large status candidate");
    }
    Ok(output.trim().to_owned())
}

/// gix's `FastEq` size shortcut, but with git's rule for the index's 32-bit
/// size field: the index stores `st_size` truncated to u32, so the worktree
/// length is truncated the same way (`(unsigned int) st_size`) before the
/// comparison. Comparing the full u64 made every file of 4 GiB or more look
/// dirty without the clean-filter check.
pub(super) fn size_differs(entry_size: u32, empty_blob: bool, len: u64) -> bool {
    entry_size != len as u32 && (empty_blob || entry_size != 0)
}

/// Whether a worktree file may be buffered for a clean check. The configured
/// threshold can lower the limit; it cannot raise the bounded in-memory cap.
pub(super) fn may_clean_whole(len: u64, large_file_threshold: u64) -> bool {
    len <= STATUS_CLEAN_WHOLE_BUFFER_LIMIT
        && (large_file_threshold == 0 || len <= large_file_threshold)
}

/// Whether a candidate beyond the whole-buffer limit must be verified by
/// hashing instead of being kept as gix reported it. Routed process drivers
/// need their clean result checked. Lengths above `u32::MAX` also need
/// verification because gix compares the full worktree length against the
/// index's 32-bit size and reports a modification without hashing, while Git
/// truncates the length to 32 bits; `size_differs` has already ruled out a real
/// truncated-size difference.
pub(super) fn needs_streaming_verification(routed: bool, len: u64) -> bool {
    routed || len > u64::from(u32::MAX)
}
