# Credentials

## MODIFIED Requirements

### Requirement: Managed file secrets can be sealed with a pluggable key source

The managed 0600 file store SHALL support an optional `[secrets].key_source`
using an environment variable, an owner-only file, or (on macOS) an item in the
login Keychain. When configured, new managed
file entries SHALL use an authenticated envelope with a per-entry data key
wrapped by the key-encryption key; `thegn secret seal` SHALL migrate existing
plaintext managed entries. A configured environment key SHALL be read once
during single-threaded startup and removed from the host process environment.
A configured `keychain:ACCOUNT` key SHALL be read once during startup from the
login Keychain item with service `thegn-seal` and that account, through
`/usr/bin/security` with a bounded wait and without starting a host thread; a
missing item, a locked or refusing Keychain, and a timeout SHALL each leave the
key source unavailable with a message naming the cause. Wrong-key
authentication SHALL be reported as denied, and an unavailable key
source SHALL be reported as unavailable with a repair hint. The managed secret
directory SHALL be hidden from local `standard` sandboxes.

#### Scenario: Sealed managed values survive a restart

- **WHEN** a managed file secret is written with a configured key source and
  resolved after restart with the same key
- **THEN** the value resolves and its plaintext bytes are absent from the
  managed secret file

#### Scenario: A wrong or missing seal key is distinguished

- **WHEN** a sealed managed entry is read with the wrong key or with no
  available key source
- **THEN** the broker reports denied for the wrong key and unavailable with a
  configuration hint for the absent key

#### Scenario: The seal key comes from the login Keychain

- **WHEN** `[secrets].key_source` is `keychain:ACCOUNT` on macOS and the login
  Keychain holds a `thegn-seal` item for that account
- **THEN** startup reads the key through `/usr/bin/security` and sealed managed
  entries written with it resolve after a restart; without the item the key
  source is unavailable and the message names the missing item
