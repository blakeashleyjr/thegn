# THE-3444 devcontainer startup follow-ups

Fix three low-severity findings from the HUNT-host-58 bug hunt in
`crates/thegn-host/src/devcontainer_startup.rs`:

- A nonzero `up` exit is reported as the exit integer, or as termination by
  a signal, instead of Rust `Option` debug text.
- A retry that arrives while a previous NotStarted owner is still disposing
  of its resources waits briefly for that owner. If the owner does not finish
  in time, or never ran, the retry is refused as not started (`Busy`), not as
  held work that may still be running, so the existing OCI fallback applies.
- The bounded stderr diagnostic keeps the last line that mentions "error",
  or else the last non-blank line, with control bytes and ANSI escapes removed.
