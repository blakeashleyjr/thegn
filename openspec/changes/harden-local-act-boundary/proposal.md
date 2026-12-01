# Harden the local act boundary

## Why

Local workflow runs must not discover a persistent secret file or retain mutable
runner state between revisions. Credential admission should be explicit and
limited to the secret used by the current workflow, while runner image
overrides must remain tied to the repository digest pin.

## Scope

Make act ignore `.secrets` by default, accept only an invocation-level
`NIX_GITHUB_TOKEN`, refuse secret configuration in actrc files, refuse runner
image mappings not admitted by `.actrc`, and prohibit reusable containers and
action caches. Document the remaining trust and isolation limits.

Approved source-revision binding, cache attestation, and post-run quarantine
remain follow-up work.
