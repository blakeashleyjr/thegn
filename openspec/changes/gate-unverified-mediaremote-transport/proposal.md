# Gate unverified MediaRemote transport controls

The Darwin MediaRemote `get` adapter contract returns now-playing metadata but
does not report whether the current track supports next or previous. The
decoder currently marks both controls available for every track, causing the
media panel to offer actions without evidence. Default both per-track
capabilities to unavailable until the helper contract supplies explicit
capability evidence.

This change affects only MediaRemote snapshot capability reporting. The
adapter's existing `next` and `previous` command verbs remain unchanged.
