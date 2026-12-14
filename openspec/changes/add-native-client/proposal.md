# Native client: desktop, web and mobile

## Summary

thegn is a TUI. This change adds a fully native graphical client for desktop
(Linux, macOS, Windows), web (wasm) and mobile (iOS, Android), written in Rust,
that keeps the TUI's structure — the same zones, the same actions, the same
0%-idle and pure-render-decision rules — and shares its logic rather than
re-implementing it.

It reopens the THE-40 decision
(`docs/superpowers/specs/2026-08-29-native-gui-frontend-lane-design.md`, "not
now"). That record's invariants still bind every phase here: the shell never
depends on the GUI, there is one capability catalog, there are no GUI branches
in `run.rs`/`chrome.rs`, and a client never opens the state database or a PTY.

Owner decisions (2026-11-17):

1. **Rendering** is a thegn-owned UI layer on wgpu + winit: retained scene,
   glyph atlas, redraw only on damage. One codebase for every target.
2. **Sharing** is by extraction: a substrate-free UI core moves out of
   `thegn-host` incrementally and both the TUI and the GUI consume it. The
   daemon comes to own the session.
3. **Chrome** is fully native layout: proportional fonts and pixel layout. The
   TUI's row/segment model is shared as data, not as cell geometry.

## Why now, and what is missing

Three facts shape the work:

- `thegn-host` is a binary-only crate. Its state, layout, action dispatch and
  hit-testing live inside one event-loop function, so no other crate can import
  them.
- The daemon streams pane bytes only. Sidebar, panel, tab and status data are
  hydrated inside the TUI process from SQLite and git. A browser or a phone has
  neither, so that data must be published by the daemon.
- The existing attach contract has gaps an independently released client cannot
  live with: an observer attach is write-scoped and accepts input, a same-id
  reconnect can detach its replacement, decode failures look like session exit,
  and a browser WebSocket cannot present a bearer token.

## What changes

Delivered as milestones, each independently landable with the TUI
behaviour-identical:

- **M0 — contract hardening.** Close the THE-40-F1 gaps, add browser WebSocket
  authentication, split the wire protocol into a wasm-clean `thegn-proto`
  crate, add a reconnecting `thegn-client`, and gate the shared crates on
  `wasm32-unknown-unknown`.
- **M1 — one pane in a window.** `thegn-ui-core` (geometry, pane tree, render
  decision, idle policy), `thegn-term` (emulator seam plus a key/mouse
  encoder), and the `gui/` workspace (`thegn-gfx`, `thegn-gui`) rendering one
  attached session.
- **M1.5 — web and Android spikes** of that same pane, before any chrome work.
- **M2 — split tree and tabs** through the session model and `SessionOp`
  reducer (phases 1–2 of `add-runtime-session-split`).
- **M3 — sidebar, panel and status** from a daemon-published view model.
- **M4 — actions, palette and keymap** through a routed action registry.
- **M5 — web product.** **M6 — mobile product.**

## Delivery

Delivery is tracked under epic THE-3198. The 68-slice landing sequence and
ownership map are in `tasks.md` §0.

## Impact

- Roadmap: `tasks.md` group **BD (native client)**, items BD.771–BD.778, one
  per milestone. Builds on **J.127** (auth-gated web terminal), **J.131** (phone
  pairing) and **K.135–145** (adaptive UI).
- Related changes: `add-runtime-session-split` (its phases 1–2 are M2; its
  session-model frames become typed bodies on the view stream),
  `add-ui-component-contract` (its phases 2–3 are the zone-builder split in M3).
- Specs: `control-plane` — ADDED read-only observer attach, connection-owned
  detach, hello-first decoding, browser WebSocket authentication, the view
  stream. `event-loop` — ADDED the frontend-neutral wake seam.
  `architecture-gates` — ADDED the shared-crate portability gate.
  New capability `native-client`.
- Code: new crates `thegn-proto`, `thegn-ui-core`, `thegn-term`,
  `thegn-client` in the root workspace; a second workspace `gui/` holding
  `thegn-gfx` and `thegn-gui`. `thegn-core` and `thegn-host` re-export what
  moves, so existing call sites do not change.
- Gates: `crate_boundaries.rs` owner table, the coverage recipe's crate list,
  a new `check-wasm` recipe, per-crate thread-name and platform-cfg ratchets,
  and two new shrink-only ratchets for un-routed actions.

## Non-goals

- Replacing or demoting the TUI. It stays the reference frontend and keeps
  working with `[daemon] enabled = false`.
- Moving terminal emulation to the server. Each client keeps its own emulator.
- A webview, an Electron shell, or a wrapper that hosts the TUI in a window.
- Public internet exposure. Remote web use still requires TLS termination or a
  tunnel, as the control plane already specifies.
- Shipping the GUI in the alpha tarball or the default flake output.
