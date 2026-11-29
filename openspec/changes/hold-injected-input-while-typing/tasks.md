# Tasks

## 1. Draft tracking

- [x] 1.1 `thegn_core::input_hold`: `DraftTracker` (keystrokes, Enter, quiet
      and cap) and `HoldConfig` defaults — **unit tests** with simulated
      keystrokes: idle pane, quiet release, continuous typing hitting the cap,
      Enter submitting, text after Enter, custom delays.

## 2. Daemon wiring

- [x] 2.1 Control seam: `send_typed_input` (attach keystrokes) and
      `injected_hold_remaining` on `ControlApi`, defaults that never hold.
- [x] 2.2 Daemon: `SessionEntry::draft`; typed input records the draft; the
      injected-send route holds with a log line.
- [x] 2.3 The CLI control client uses the long request deadline for input.

## 3. Follow-ups

- [ ] 3.1 Daemon-level test: hold and release through `DaemonService` with a
      simulated attach keystroke stream.
- [x] 3.2 Configurable `quiet` and `cap` (`[daemon]` keys, example config and help).
- [ ] 3.3 Clear the draft on Escape or Ctrl-C.
