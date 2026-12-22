# Design

Keep recording owned by the native UI process. Both terminal renderers pass
their composed frame bytes through the same recorder path, which writes
asciicast v2 output events. Start uses exclusive file creation so a repeated
start cannot truncate an earlier cast. Stop consumes the recorder, flushes the
file, and only then reports the saved path. Any write or flush error ends the
active recording and produces a visible failure toast. A frame-write error
removes the incomplete cast because the last JSON event may be partial; if that
cleanup fails, the toast includes the path that needs attention.

The daemon recorder remains a separate per-session PTY-output feature.
Profile switching and corner rendering do not participate in this lifecycle.
