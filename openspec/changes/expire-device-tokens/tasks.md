# THE-3150 implementation checklist

- [x] Add validated `[serve]` idle and maximum device-token lifetimes with
      30-day and 90-day defaults.
- [x] Mint phone tokens with idle expiry and slide live device tokens below
      half of the idle window, capped from creation.
- [x] Report device expiry timestamps from HTTP `/v1/me` and preserve the
      ordinary reply shape.
- [x] Add auth, HTTP, and config regression coverage.
- [x] Update the control API route reference and the config example.
- [x] B10 Ratchets: pin both file-only keys in `test/env-overlay-ratchet.txt`;
      Home Manager omission is recorded because `[serve]` is not rendered.
- [ ] Run the remote config, service, and host gates.
