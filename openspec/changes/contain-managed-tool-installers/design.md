# Design

The host runs npm lifecycle scripts and Cargo build scripts only within the
existing fail-closed bubblewrap profile or an explicit interactive unsafe
install. The contained filesystem starts empty and receives only read-only
runtime/toolchain roots plus private staging and synthetic-home write mounts.
Captured truncation boundaries are discarded before pattern-based redaction.

Installer output is checked before provenance is written. The expected binary
must be a regular executable. Marker publication uses an owner-only atomic
write anchored at the managed directory. On Linux GNU, replacement uses an
atomic directory exchange; platforms without that operation refuse replacing
an existing installation.

No registry broker is implemented in this pass. Network remains isolated and
contained npm/Cargo commands remain offline until an allowlisting broker can
enforce DNS and redirect policy and produce verified artifact provenance.
