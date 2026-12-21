- [x] Require the live snapshot's playlist capability and matching host
      generation/player lease before playlist activation.
- [x] Carry the host generation fence through host transport dispatch and
      suppress actionable mpv queue rows without stable entry IDs.
- [x] Bind MPRIS playlist IDs to the unique owner and object path that listed
      them; keep provider capability probe failures distinct from confirmed
      interface absence.
- [x] Add unit regressions for live playlist capability, stale picker results,
      queue failure retention, and mpv queue identity admission.
- [x] Keep the direct mpv socket stale-generation regression as provider-path
      coverage; it does not cover host-to-mpv dispatch.
- [ ] Add deterministic MPRIS dispatch coverage proving a replaced owner
      receives zero `ActivatePlaylist` calls.
- [ ] Add host-to-mpv and MPD read/write barrier regressions; verify native
      WinRT dispatch behavior on Windows.
- [ ] Replace the process-global operation chain with a per-generation actor,
      joined cancellation, and request-correlated terminal outcomes.
- [ ] Run the integration verification gate outside this constrained lane.
