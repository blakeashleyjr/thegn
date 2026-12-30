# Tasks

- [x] Add the `qrcode` encoder (default features off) under the host `iroh`
      feature and a pure half-block renderer in `crates/thegn-host/src/qr.rs`.
- [x] Use the shared `Invitation::qr_text` compact JSON form and keep
      `Invitation::parse` compatible with legacy base64url texts.
- [x] Add `--qr` to `thegn pair direct new`; make `--out` optional with it and
      keep relay URLs, validation, versioned file encoding and redeem working.
- [x] Refuse with nothing persisted when the QR is wider than the terminal.
- [x] Print the one-time-code warning above the QR.
- [x] Document the flag in `docs/cli.md` and `docs/help/cli.md`.
- [x] Unit tests: module-matrix snapshot, quiet zone, width refusal,
      `--out` optional with `--qr`, typical relay invitation fits 80 columns
      with realistic `tgp1_` fixture and round-trips through `Invitation::parse`.
- [x] Print the unrestricted-token warning with the QR and cover it with a
      process test (`tests/pair_direct_qr_process.rs`, run by
      `just check-features`).
