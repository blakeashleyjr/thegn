## Why

A sprite pane stopped reattaching about 30 s into an outage. A laptop that slept
or lost Wi-Fi for longer lost the pane with exit 75 although the remote process
could still be running, and the last line did not say how to get back to it
(THE-4683).

## What Changes

- A TTY `sprite-exec` retries every 15 s after the 1, 2, 4, 8 and 15 s backoff,
  under a one-line notice, until the provider says that the session is gone, the
  local terminal closes, or the user presses Ctrl-C.
- Giving up on a session prints its id and the `--attach` command at once.
- `--attach` opens a PTY session interactively. When the roster cannot say which
  kind the session is, its own output decides.
- Input typed during an outage is held, bounded in bytes, for the next stream.
