# Gate unverified MediaRemote transport controls

Linear: THE-498

## Impact

Darwin MediaRemote transport capability reporting; historical issue THE-498.
This slice closes the remaining false-positive for next/previous controls.

The Darwin MediaRemote `get` adapter contract returns now-playing metadata but
does not report whether the current track supports next or previous. The
decoder now reports both controls as unavailable until the helper contract
supplies explicit per-track capability evidence. This keeps the media panel
from offering actions without evidence.

This change affects only MediaRemote snapshot capability reporting. The
adapter's existing `next` and `previous` command verbs remain unchanged.

## Follow-ups

- Verify the installed helper's versioned output contract on Darwin and add
  explicit per-session next/previous capability fields before enabling either
  control.
- Deterministic fake-helper coverage now exercises stream startup, EOF,
  oversized records, and snapshots across active-session changes. Native Darwin
  evidence for installed-adapter skip behavior remains outstanding.
