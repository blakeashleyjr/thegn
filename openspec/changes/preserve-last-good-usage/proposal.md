# Preserve last-good account usage across failed polls

Linear: THE-2782

## Why

A failed provider poll currently replaces an account's last successful usage
windows with an unavailable row. A transient network or provider error therefore
erases the most useful known state until the next successful poll.

## What Changes

- Stamp successful account usage snapshots with their fetch time.
- Merge each poll against the previous snapshot by provider and credential home.
- Keep previous windows and timestamp on a failed refresh, while retaining the
  current failure reason and marking the row stale.
- Render retained windows dimmed and show how long ago they were fetched.

## Impact

- **Core:** pure merge logic and age formatting; no filesystem, network, or UI.
- **Host:** apply the merge at the existing usage refresh point; dim stale
  windows in the overlay and statusbar badge.
- **Help:** explain last-good behavior in the AI usage page.
- **No database or configuration change.**
