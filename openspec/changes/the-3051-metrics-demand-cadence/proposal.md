# Proposal — THE-3051 metrics demand and cadence

Gate base host metrics sampling on visible metric consumers, armed resource alerts, or the Observe feed. Keep targeted self, pane-daemon, and child process readings active for status, attribution, and the visible Memory monitor at the consumer's configured or fast cadence. Covered monitor surfaces do not keep targeted sampling active.

Reuse the targeted PID list and retain cgroup-slice pseudo-file handles. Keep the independent full process enumeration and deep monitor collectors behind their existing surface gates.

Owner: THE-3051, Workspace Product & Observability.
