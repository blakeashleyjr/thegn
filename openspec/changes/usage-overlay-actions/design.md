# Design

The Usage detail handler owns a session-only visibility toggle. Its rendering
filters configured hidden labels and expanded home paths; refreshing account
data reuses the same toggle state. The badge applies the same filtering before
selecting the worst window.

Live-fetch consent uses the existing yes/no menu. The affirmative result writes
`usage.allow_network` with `set_key_checked` on the blocking pool, validates the
resulting config, then starts a gather with network access enabled. Cancellation
does not invoke the writer.

The usage configuration remains Live-reloadable and refreshes the existing
usage view through the current bars reload hook. Home Manager intentionally
omits `usage.hidden`, since it is a presentation preference rather than a
machine-wide setting.
