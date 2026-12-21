## Requirements

### Requirement: Read a committed image baseline safely

The host SHALL resolve the active worktree's `HEAD` to one commit and resolve
the requested normalized relative image path to a regular blob in that commit.
It SHALL return the commit id, blob id, and blob bytes together so callers can
label and retain an immutable baseline.

The lookup SHALL use literal path matching, SHALL NOT follow replacement
objects or trigger lazy fetches, and SHALL NOT modify the checkout or index.
The Git operation SHALL run through the bounded process runner with a deadline
and a maximum captured size of 32 MiB. Paths outside the image preview route
and paths that escape the worktree SHALL be rejected. Paths ending in a path
separator SHALL be rejected. On Unix, the discovered worktree root SHALL be
handled as an operating-system path so non-UTF-8 directory names remain valid.
A path absent from the commit SHALL be reported as absent, allowing the caller
to identify an added image.

#### Scenario: Read a tracked image

- **WHEN** an image path exists in the active worktree's current `HEAD`
- **THEN** the reader returns that commit id, its exact blob id, and bounded
  bytes from that blob
- **AND** working-tree edits do not change the returned baseline

#### Scenario: Read an added or renamed image path

- **WHEN** an image path is absent from the active worktree's current `HEAD`
- **THEN** the reader reports no baseline for that path

#### Scenario: Same path in separate worktrees

- **WHEN** two authorized worktrees contain the same image path at different
  `HEAD` commits
- **THEN** each lookup returns the blob from the `HEAD` of the supplied
  worktree

#### Scenario: Reject unsafe or oversized input

- **WHEN** the requested path is not a normalized relative image path, Git
  cannot resolve the repository, or the blob exceeds 32 MiB
- **THEN** the reader returns an error without returning partial image bytes

#### Scenario: Accept non-UTF-8 worktree roots and reject trailing separators

- **WHEN** the authorized Unix worktree root contains non-UTF-8 bytes
- **THEN** the reader can resolve an image committed at that root
- **WHEN** the requested image path ends in a path separator
- **THEN** the reader rejects it as an invalid image path

### Requirement: Compare the working image with its pinned baseline

The Files image preview SHALL offer a deliberate comparison action for its
currently selected relative image path. The comparison worker SHALL receive
the active authorized worktree root and resolve HEAD once for that request.
The viewer SHALL identify the working-copy image and the baseline commit, or
state explicitly that the path is added, history is unavailable, or the
baseline could not be decoded. A decode failure for the baseline SHALL leave a
usable working-copy image visible.

The comparison viewer SHALL render both images side by side with shared fit,
zoom, and pan state. The shared scale and focal point SHALL remain aligned
when the two images have different dimensions. A working-copy file update
SHALL replace only the working image and retain the pinned baseline. A
deliberate refresh action SHALL resolve HEAD again and replace the baseline.
Every result SHALL be bound to the worktree, path, and comparison request that
created it; stale results SHALL not replace the current viewer after a
worktree switch or refresh. Both images SHALL be read and decoded off the
event loop.

#### Scenario: Compare a tracked image and refresh its baseline

- **WHEN** the user starts comparison for a tracked image
- **THEN** the viewer shows the working copy beside the blob from the resolved
  HEAD commit and labels both sides
- **WHEN** HEAD advances and the user chooses refresh
- **THEN** the viewer resolves HEAD again and pins the newly committed blob

#### Scenario: Compare an added image or a baseline that cannot be decoded

- **WHEN** the selected image is absent from HEAD
- **THEN** the viewer labels it as added and identifies the baseline as absent
- **WHEN** a committed blob exists but cannot be decoded
- **THEN** the viewer reports baseline decode failure and keeps the working
  image available

#### Scenario: Keep transforms aligned and reject stale completions

- **WHEN** the user changes fit, zoom, or pan for images with mismatched
  dimensions
- **THEN** both images use the same magnification and normalized focal point
- **WHEN** a live file update or an old worker completes after refresh or a
  worktree switch
- **THEN** only the current request may update its matching side of the view
