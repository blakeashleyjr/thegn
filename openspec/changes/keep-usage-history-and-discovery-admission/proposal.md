# Keep Usage history and discovered accounts consistent

Undated Codex observations must not become new history samples, while readable
windows must continue to receive their bounded stored history. Gather and
cache-only readers must share the profile-root admission policy for enabled
providers.

## Scope

This change adds observation timestamps to Codex usage rows, separates history
read targets from history write eligibility, and exposes the gather discovery
root policy to cache readers. Existing provider and explicit account filters
remain authoritative.
