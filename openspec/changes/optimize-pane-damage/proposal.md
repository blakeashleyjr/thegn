# Compose pane output from emulator damage

Pane-only frames already avoid rebuilding chrome, but each dirty pane still
copies its full emulator grid, composes every visible row, and scans its full
surface rectangle. Use alacritty's accumulated row and column damage so this
work scales with the PTY changes while preserving full-frame behavior and the
cell/caret snapshot invariant.
