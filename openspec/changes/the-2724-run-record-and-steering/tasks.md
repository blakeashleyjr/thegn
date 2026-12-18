# Tasks

## 1. Run identity and durable evidence

- [ ] 1.1 Define the core run/event model, bounded fields, evidence provenance,
      and lifecycle states; include core unit tests for ordering, limits,
      truncation, and unknown evidence.
- [ ] 1.2 Add the SQLite run index/event migration using `migrate_vNEXT` and
      `verify_vNEXT_schema`; persist and restore runs across daemon restart.
- [ ] 1.3 Assign a run ID to interactive and headless agent launches, correlate
      THE-2714 hook reports to that ID, and capture host-observable start,
      stop, exit, command/test and diff evidence without blocking the event
      loop.
- [ ] 1.4 Capture bounded transcript, diff, usage and links with explicit
      unsupported/unavailable/truncated states; coordinate artifact retention
      with database cleanup.
- [ ] 1.5 Add export of a versioned archive, including manifest and section
      provenance; test redaction, omission, truncation and archive round-trip.

## 2. Focused-worktree run timeline

- [ ] 2.1 Add a Runs section in the existing right panel, scoped to the focused
      worktree, with active/recent rows and a selected run's bounded timeline.
- [ ] 2.2 Hydrate run rows and artifacts off-loop; invalidate through the
      existing worker/channel path and test stale-worktree/run responses.
- [ ] 2.3 Add run detail/transcript/evidence rendering and update
      `docs/help/panel.md`; preserve the existing `panel:*` context mapping and
      render damage rules.

## 3. Stop, steer and fork

- [ ] 3.1 Add palette actions for the selected/live run and notification
      actions for notifications carrying a valid run ID; update action/help
      ratchets and `docs/help/panel.md` as required by the recipes.
- [ ] 3.2 Stop through host-owned process lifecycle; test idempotence, observed
      exit reporting, stale IDs and failure feedback.
- [ ] 3.3 Add explicit harness live-input capability and steer flow; test
      supported and unsupported harnesses, and preserve authored messages as
      run events.
- [ ] 3.4 Fork current HEAD plus captured tracked diff and non-ignored
      untracked files into a new worktree off-loop; test conflict refusal,
      ignored/credential exclusions, original-worktree preservation, and
      generation fencing.

## 4. User documentation and gates

- [ ] 4.1 Document run records, export/redaction, timeline and controls in
      `docs/help/panel.md`; state clearly that export is local and uploads are
      not performed.
- [ ] 4.2 Add regression coverage beside each affected module and update
      delivery state, schema fixtures/ratchets, and any capability/action
      registries required by the extension recipes.
- [ ] 4.3 Run `just ci` (fmt-check + lint + build + test + core coverage +
      smoke + nix-build + strict OpenSpec validation).
