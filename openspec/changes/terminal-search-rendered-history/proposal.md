# Search rendered terminal history

## Why

The terminal history overlay searches a byte-fed ring that cannot represent
cursor movement and overwrites, so it can return text that is no longer shown
on screen (THE-2237).

## What Changes

- Build the overlay's search source from the emulator's rendered scrollback and
  live screen, with a visible-grid fallback when scrollback text is unavailable.
- Ensure worker snapshots notice in-place rendered line changes.

## Impact

Terminal history search source construction and its owned worker snapshots.
