# Design

The host performs a bounded unauthenticated request for the ten most recent
GitHub releases on a detached worker. It skips drafts and selects the highest
applicable version by semantic version precedence: prerelease builds consider
prereleases and stable releases, while stable builds consider stable tags only
and require GitHub's `prerelease` flag to be clear. A state-directory cache
retains both selections, the ETag and the 24-hour check time so binaries that
share a state directory do not invalidate each other's TTL. A fresh empty
selection is cached as `no release found`; malformed data and request failures
preserve the previous valid fallback. Doctor reports `release found`, `no
release found`, or `request error`, and can refresh synchronously.

The worker publishes its result to the loop-owned statusbar through the refresh
channel. The notice can be dismissed for the running process. Doctor uses the
same cache and may refresh it with the same bounded request. Core remains free
of HTTP dependencies.
