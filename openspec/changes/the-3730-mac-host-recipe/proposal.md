# Mac host recipe for `thegn serve` (launchd)

A Mac can host a long-lived `thegn serve` as a thin recipe over the
host-neutral server: a per-user LaunchAgent that starts at login, is kept alive
by launchd, keeps its state, config and logs in dedicated paths, and binds its
health and control backend to loopback or the tailnet only. The managed
secret store's pluggable key source gains a login-Keychain implementation so
the sealed store unlocks headlessly on the Mac.

## Scope

- `packaging/macos-host/`: LaunchAgent template, a renderer that refuses LAN
  and wildcard binds, install/upgrade/uninstall script, smoke script, and the
  recipe document.
- `keychain:ACCOUNT` key source for `[secrets].key_source`, read once at
  startup through `/usr/bin/security` from the login Keychain item
  `thegn-seal`, with a bounded wait and no host thread.

## Out of scope

- Any change to the `thegn serve` contract, its options, or its endpoints. The
  smoke probes `/ready`, which the host-neutral server core provides.
- A system LaunchDaemon: the login Keychain is only unlocked inside the user's
  login session.
