# Hold injected input while the user is typing a draft

## Why

A message injected into an agent pane (`thegn session send`, a pipeline
prompt, a Lead wake, a queued prompt) lands in the middle of whatever the user
is typing there. The daemon sees every keystroke, so it can tell an unfinished
draft from an idle pane and wait for the user to finish or pause.

## What changes

- The daemon records the keystrokes the user types into a pane (attach
  socket input only) and whether a draft is open: keys typed since the last
  Enter.
- An injected send to a pane with an open draft waits until the pane has been
  quiet for 3 seconds, or 60 seconds have passed since the send was first
  held, whichever comes first. An idle pane, or one whose draft was submitted,
  takes the send at once.
- The hold is an async wait on the request; it blocks no other request and
  not the event loop. A held send writes one info log line to the daemon log.
- The CLI control client waits up to the long request deadline, so a held
  send is not reported as failed.

## Out of scope (first slice)

- The 3 s and 60 s delays are defaults configurable as
  `[daemon] input_hold_quiet_secs` and `input_hold_cap_secs`.
- Escape and Ctrl-C do not clear a draft; the draft is only cleared by Enter
  or the quiet period.
- The hold is not wired to the compositor's own local input path, only to the
  daemon's attach socket.
