## ADDED Requirements

### Requirement: Sprites API versions are separate accounts

The Sprites account fingerprint SHALL name the API version, so environments that
share a credential reference but use different versions are listed and judged
separately. A ledger record written before the fingerprint named the version
SHALL move to another version's account only when that version's sprite carries
this controller's own creation marker or the user adopts the sprite explicitly; a
sprite of the same name SHALL NOT be evidence. The move SHALL apply only to the
exact row the evidence was gathered for and SHALL leave a create in flight alone.
The background pass SHALL NOT remove such a record because its sprite is absent.

#### Scenario: Two versions share a credential reference

- **WHEN** two Sprites environments use one credential reference with API
  versions 1 and 2
- **THEN** each has its own account and each account is listed

#### Scenario: An older record belongs to version 2

- **WHEN** a version 2 environment reuses or destroys the sprite of an older record
  and that sprite carries this controller's creation marker
- **THEN** the record moves to version 2's account and still proves ownership

#### Scenario: Version 2 has an unrelated sprite of the same name

- **WHEN** a version 2 environment destroys a sprite named in an older record and
  that sprite does not carry this controller's creation marker
- **THEN** the destroy is refused, no DELETE is sent and the record is unchanged

#### Scenario: The version 2 environment is no longer configured

- **WHEN** a complete version 1 listing holds a current record's sprite and none of
  the older records' sprites
- **THEN** the older records are kept

#### Scenario: The record is replaced while the evidence is gathered

- **WHEN** a create replaces the checked row before the move is written
- **THEN** the create's intent is left alone and can still be marked ready

#### Scenario: An exec session for an older record

- **WHEN** environments for both versions are configured and `sprite-exec` names the
  sprite of an older record
- **THEN** the version whose sprite carries this controller's marker is used, and the
  command is refused when that is not exactly one version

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
