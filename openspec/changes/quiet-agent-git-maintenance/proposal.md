# Quiet optional Git maintenance in managed agents

Managed agents can commit through writable lane refs while the shared Git
metadata, including `packed-refs`, remains read-only. Disable Git's optional
automatic maintenance for managed agent processes so a successful commit does
not start background maintenance that attempts to rewrite protected metadata.

This preserves the configured sandbox profile, credential and environment
passthrough, network policy, and Git mount policy.
