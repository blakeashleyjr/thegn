# Design

The `just demo-hero` launcher starts Bash in privileged mode with only `PATH`,
`HOME`, and an optional `THEGN_BIN`. The capture driver clones a pinned public
repository and commits deterministic helper files into that synthetic
checkout. Thegn's default worktree mount then contains every path used by the
sandboxed shell and demo agent. Host-side capture commands run under an
explicit environment with temporary HOME, XDG, Git, Muse, and thegn state.

The shot list uses Muse input for picker choices and app actions. Fixed queue
and assertion step kinds locate the branch with the demo README change, enqueue
its worktree, and verify that Integrate placed the change on `main`. Step data
is validated as data: pauses are bounded integers and snapshots are safe
basenames.

On cleanup, trace the live session, close that session once, stop the private
Muse server, stop the thegn daemon, then remove the temporary runtime tree.
Signal cleanup follows the same order.

Rendered cues remain a human-reviewed timeline because terminal layouts and
font metrics can vary by host. Delivery requires a real recorded take and
export review; cue positions are not evidence until aligned to that take.
