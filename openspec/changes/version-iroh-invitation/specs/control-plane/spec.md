## ADDED Requirements

### Requirement: Direct invitations are versioned and may carry relay URLs

Direct Iroh invitations SHALL be compact JSON with version 2 and may carry
explicit HTTPS relay URLs. Files without a version SHALL be read as version 1
with no relay URLs. Unknown fields and unsupported versions SHALL be refused,
and unsupported-version errors SHALL name the version. An invitation SHALL
contain at least one concrete IP address or relay URL, and its encoded JSON
SHALL be no larger than 4 KiB. QR text SHALL use the `thegn-invite:` prefix
followed by compact JSON, SHALL fit within the same 4 KiB input limit, and
SHALL parse to the same invitation; the parser SHALL also accept legacy
base64url-encoded QR texts after the prefix. Redeeming relay URLs SHALL use a
custom relay policy containing exactly those URLs, and the saved profile SHALL
retain them.

#### Scenario: An old invitation file redeems as version 1

- **WHEN** an invitation file has no `v` field and contains a valid direct
  address
- **THEN** it parses as version 1 with no relay URLs

#### Scenario: A relay-only invitation redeems and reconnects

- **WHEN** an invitation contains relay URLs and no direct addresses
- **THEN** redemption uses `RelayPolicy::Custom` with exactly those URLs and
  the saved profile retains them for reconnecting

#### Scenario: An unknown invitation version is refused by number

- **WHEN** an invitation has an unsupported version
- **THEN** parsing refuses it with an error that names that version

#### Scenario: QR invitation text parses like JSON

- **WHEN** an invitation is encoded with the `thegn-invite:` QR text form
- **THEN** parsing returns the same invitation as its JSON representation
