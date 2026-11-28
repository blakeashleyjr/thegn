# Design: preserve last-good account usage

The refresh payload remains the result of the current poll. At application time,
core merges each new row with the previous model snapshot using `(provider,
home)` as the identity. A successful row replaces its predecessor and receives
the poll time if it has no timestamp. A failed row borrows only the previous
successful windows and fetch timestamp, keeps the new failure metadata, and is
marked stale. The output contains exactly the accounts in the new poll, so
removed accounts disappear.

The shared usage view carries stale state and fetch time to host renderers. The
overlay dims stale account/window tones and appends `as of <age> ago` to the
failure note. The statusbar badge does the same for its selected peak window.
Age formatting stays pure in core; the host supplies the current time.
