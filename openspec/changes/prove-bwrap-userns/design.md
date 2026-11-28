# Design

The core probe reads Linux sysctl and AppArmor facts, resolves the executable,
checks its setuid mode, then runs one two-second `bwrap` command that creates
user, pid, ipc and uts namespaces while mounting the host root read-only. The
classifier is pure and accepts file facts and process outcome as inputs.

The process-wide memo keeps `Available` indefinitely and expires other results
after 30 seconds. The local backend resolver translates every non-available
result to `Absent`, preserving its existing fail-closed chain semantics. Remote
placements keep the existing single remote runtime probe.

The probe is lazy: config construction does not run it. Callers only perform
the blocking bounded run in their existing off-loop availability paths.
