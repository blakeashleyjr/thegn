## Implementation

- [x] Add the `keychain:ACCOUNT` seal key source with bounded, thread-free startup reads and unit coverage.
- [x] Add the LaunchAgent template and a renderer that limits the bind to loopback or the tailnet.
- [x] Add install, upgrade and uninstall steps that store the seal key in the login Keychain without exposing it on a command line.
- [x] Add the smoke script and the recipe document; record the key source in user help and the credentials spec.
- [x] Check for a GUI login session and an unlocked login Keychain before the installer changes anything (THE-4697).

## Verification

- [ ] On a Mac, run `install.sh` and `smoke.sh --restart-check`; confirm `/ready` is green once the server core that serves it is installed.
- [ ] Reboot with automatic login and confirm `smoke.sh` passes without manual steps.
