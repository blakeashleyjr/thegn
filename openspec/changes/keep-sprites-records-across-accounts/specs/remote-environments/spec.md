## ADDED Requirements

### Requirement: Sprites API versions are separate accounts

The Sprites account fingerprint SHALL name the API version, so environments that
share a credential reference but use different versions are listed and judged
separately. A ledger record written before the fingerprint named the version
SHALL move to a version's account only when that version holds the sprite, and
SHALL NOT be removed because one version lacks the sprite while another
configured version's listing is incomplete.

#### Scenario: Two versions share a credential reference

- **WHEN** two Sprites environments use one credential reference with API
  versions 1 and 2
- **THEN** each has its own account and each account is listed

#### Scenario: An older record belongs to version 2

- **WHEN** an older record's sprite is in version 2's complete listing and not in
  version 1's
- **THEN** the record moves to version 2's account and still proves ownership

### Requirement: A changed Sprites account does not erase ownership records

The background Sprites pass SHALL keep every record of an account and warn of a
possible account change when a complete listing contains none of the account's
recorded sprites and two or more `ready` records would otherwise be removed.

#### Scenario: The token now names another organisation

- **WHEN** three `ready` records exist and a complete listing has none of them
- **THEN** the pass warns, removes no record and names the explicit
  `thegn env reap` command

#### Scenario: One recorded sprite is still listed

- **WHEN** some recorded sprites are gone and another is in the listing
- **THEN** the records of the gone sprites are removed as before
