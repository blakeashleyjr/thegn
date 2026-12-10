# Quote desktop launcher arguments safely

The source installer already stages and validates its freedesktop launcher, but
its `Exec` and `TryExec` values need to represent user-selected executable paths
without shell interpolation or field-code expansion. Encode the executable as
one freedesktop argument, escape literal percent signs, and reject paths that
cannot be represented before the installer builds or writes files. Upgrade
replacement also requires a matching manifest path and content hash; generated
marker text alone is not proof of ownership. Keep rollback backups beside each
target so a cross-directory install does not assume one filesystem.

This is a launch-safety and replacement-ownership slice of THE-415. Ancestor
symlinks are rejected during preflight, but descriptor-bound no-follow
publication, app bundle journaling, and crash-durable cross-directory recovery
remain open work.
