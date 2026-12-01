# Bound sandbox reverse-tunnel resources process-wide

The sandbox reverse-tunnel endpoint currently limits connections per listener.
When one process runs multiple tunnel endpoints, their accepted sockets and
connection workers can exceed that per-listener bound in aggregate. Share a
process-wide admission semaphore across sandbox endpoints so each admitted
connection holds one permit for the lifetime of its socket and worker.

This is a narrow remediation slice for THE-181. Host-side process-wide
connection admission already exists. Connection permits bound sandbox worker
tasks and accepted tunnel sockets together, but the host and sandbox use
separate ceilings; confirm whether THE-181 requires a unified cross-role cap
or explicit OS descriptor budgeting before closing the issue.
