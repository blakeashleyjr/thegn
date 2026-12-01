# Gate unverified MediaRemote transport controls

Linear: THE-498

## Impact

Darwin MediaRemote transport capability reporting; historical issue THE-498.
This slice closes the remaining false-positive for next/previous controls.

The Darwin MediaRemote `get` adapter contract returns now-playing metadata but
does not report whether the current track supports next or previous. The
decoder currently marks both controls available for every track, causing the
media panel to offer actions without evidence. Default both per-track
capabilities to unavailable until the helper contract supplies explicit
capability evidence.

This change affects only MediaRemote snapshot capability reporting. The
adapter's existing `next` and `previous` command verbs remain unchanged.

## Follow-ups

- Verify the installed helper's versioned output contract on Darwin and add
  explicit per-session next/previous capability fields before enabling either
  control.
- Add deterministic fake-helper lifecycle coverage for stream startup, EOF,
  oversized records, and active-session changes; attach native Darwin evidence
  for the installed adapter's skip behavior.
