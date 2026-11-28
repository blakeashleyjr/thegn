# Default sandbox security for untrusted worktrees

Linear: THE-419

## Why

The shipped backend chain and floor already refuse host-process fallback, but
the default still exposes network access, credential environment names, Git
configuration, and a compatibility profile with host-home visibility. A fresh
worktree should start with a private home, no network, no ambient credentials,
and an effective minimum isolation class.

## Scope

This slice tightens the core defaults, starter configuration, reference
configuration, and sandbox help. The broader launch-security attestation,
credential brokers, headless pipeline integration, Home Manager parity,
cross-platform integration matrix, hardening the reviewed shell and prompt
allowlist, and upgrade migration remain follow-up work.
