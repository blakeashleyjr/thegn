## ADDED Requirements

### Requirement: A sprite created by another thegn instance is recovered without a manual adopt

When a listed sprite has no ledger record under this scope, the Sprites
provider SHALL read the creation marker on the sprite and record the sprite as
ours only if the marker names this sprite and this account and either belongs to
this controller or its lease has lapsed. It SHALL refuse a marker that is
missing, unreadable, names another sprite or account, or holds a live lease for
another controller, and the refusal SHALL name `thegn env adopt`. The record
SHALL prove ownership only after this controller's own marker is written to the
sprite; until then the provider SHALL neither use nor delete the sprite, and a
later attempt SHALL resume the adoption. It SHALL never rewrite a ledger record
that another controller, account or provider holds, or one the user disowned.

#### Scenario: Dev reattaches to a sprite stable created

- **WHEN** the marker on a listed, unrecorded sprite names another controller
  on the same account and its lease has lapsed
- **THEN** reattach records the sprite as ours and does not create or delete it

#### Scenario: A live lease refuses

- **WHEN** the marker's lease for another controller has not lapsed
- **THEN** reattach refuses and the ledger is unchanged

#### Scenario: The new owner's marker cannot be written

- **WHEN** the marker's lease has lapsed but writing the new marker fails
- **THEN** reattach refuses, a destroy sends no DELETE, and a later reattach can
  finish the adoption

#### Scenario: The user disowned the sprite

- **WHEN** the user ran `thegn env disown` and the marker names another
  controller whose lease has lapsed
- **THEN** reattach refuses and the record stays `disowned`

### Requirement: A sprite another instance took over is never destroyed or restamped

Immediately before each DELETE of a recorded sprite, including a retry, and
before it reattaches to, restores or renews the lease of one, the Sprites
provider SHALL read the creation marker on the sprite. If the marker names
another controller and the ledger holds no evidence of a handover to this one,
the provider SHALL refuse, SHALL send no DELETE and no marker write, and SHALL
mark its own ledger record `disowned`, whether or not that lease is still live
and whatever account fingerprint the marker carries. Reattach MAY then adopt the
sprite again once that lease has lapsed. Evidence of a handover SHALL be an
explicit `thegn env adopt` or this controller's own checkpoint restore, never a
comparison of stamp times. With such evidence the provider SHALL refuse a DELETE
only until that lease has lapsed or a reattach has stamped the sprite, and SHALL
keep its record. A missing marker SHALL NOT block any of these operations.

#### Scenario: The old controller tears down an adopted sprite

- **WHEN** controller A created a sprite, its lease lapsed, controller B adopted
  it, and A destroys it, reattaches to it or renews its lease
- **THEN** A sends no DELETE, does not write the marker, and its record becomes
  `disowned`

#### Scenario: The sprite is adopted while a delete is being retried

- **WHEN** a DELETE fails and another controller stamps the marker before the
  retry
- **THEN** no second DELETE is sent

### Requirement: A checkpoint restore keeps the current owner

A checkpoint can hold an earlier owner's marker or none. After a restore the
Sprites provider SHALL write this controller's marker again before it reports
success. If that fails it SHALL report an error and SHALL keep evidence in the
ledger that the restored marker is not a takeover.

#### Scenario: Restore of a checkpoint made by the previous owner

- **WHEN** controller B adopted a sprite from A and restores a checkpoint that
  carries A's marker
- **THEN** the marker names B again and A cannot delete the sprite

### Requirement: An unreadable marker keeps the sprite unless the user forces it

When the marker cannot be read or is not a marker for this sprite, the provider
SHALL NOT renew the lease, and SHALL refuse to delete and keep its record,
unless provisioning is rolling back a sprite its own create made less than one
lease ago, or the user ran `thegn env down --force`. `--force` SHALL NOT override
a marker that names another controller. If the sprite is already gone, the
provider SHALL clear its record without sending a DELETE. The lifetime reaper SHALL never force, and SHALL NOT
retry such a sprite on every pass.

#### Scenario: Forced teardown with a broken marker

- **WHEN** a recorded sprite has an unreadable marker
- **THEN** `thegn env down` refuses and `thegn env down --force` deletes it
