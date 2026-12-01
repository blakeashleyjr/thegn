# Persist SQLite attempt recovery

Add a local durable consumer for lease transitions: retain attempt identity and
usage, fence superseded workers, and replay accepted artifacts after restart.
This does not qualify hosted pools, Postgres, replicated storage, or availability.
