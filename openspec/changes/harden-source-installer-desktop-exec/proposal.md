# Quote desktop launcher arguments safely

The source installer already stages and validates its freedesktop launcher, but
its `Exec` and `TryExec` values need to represent user-selected executable paths
without shell interpolation or field-code expansion. Encode the executable as
one freedesktop argument, escape literal percent signs, and reject paths that
cannot be represented before the installer builds or writes files.

This is a launch-safety slice of THE-415. Full no-follow handling for every
ancestor directory, app bundle journaling, and crash-durable cross-directory
recovery remain separate work.
