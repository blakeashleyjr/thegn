# Bound idle network refresh cadence

Linear: THE-3055

Tracker issue-list refreshes currently run once per minute from the shared
background ticker, even when the UI is idle and the issue list is unchanged.
The refresh already coalesces repository work and preserves cached results on
provider errors, but each scheduled pass can still make one list request per
configured account.

## Change

Run scheduled tracker list refreshes every five minutes. Keep explicit refreshes
and event-driven refresh paths available, and document the default request
bounds and unchanged-result costs for tracker, forge, CI, usage, and release
refreshes.

## Impact

New tracker list results may appear up to five minutes later during idle
periodic refresh. An explicit refresh or other existing event-driven path can
still request a fresher result sooner.
