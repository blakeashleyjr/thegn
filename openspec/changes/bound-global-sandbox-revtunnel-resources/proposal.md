# Bound reverse-tunnel resources process-wide

The reverse-tunnel endpoints currently limit connections per listener. When
one process runs multiple host or sandbox tunnel endpoints, their sockets and
connection workers can exceed those per-listener bounds in aggregate. Share
one process-wide admission semaphore across both endpoint roles so each
admitted connection holds one permit for the lifetime of its socket and worker.

This is a narrow remediation slice for THE-181. It applies the existing host
ceiling to sandbox connections too, making the default process-wide cap shared
across both roles. Explicit `HostLimits` callers continue to supply the shared
semaphore they want their host runs to use.
