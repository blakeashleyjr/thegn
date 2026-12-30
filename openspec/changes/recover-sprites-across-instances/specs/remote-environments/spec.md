## ADDED Requirements

### Requirement: A sprite created by another thegn instance is recovered without a manual adopt

When a listed sprite has no ledger record under this scope, the Sprites
provider SHALL read the creation marker on the sprite and record the sprite as
ours only if the marker names this sprite and this account and either belongs to
this controller or its lease has lapsed. It SHALL refuse a marker that is
missing, unreadable, names another sprite or account, or holds a live lease for
another controller, and the refusal SHALL name `thegn env adopt`. It SHALL never
rewrite an existing ledger record.

#### Scenario: Dev reattaches to a sprite stable created

- **WHEN** the marker on a listed, unrecorded sprite names another controller
  on the same account and its lease has lapsed
- **THEN** reattach records the sprite as ours and does not create or delete it

#### Scenario: A live lease refuses

- **WHEN** the marker's lease for another controller has not lapsed
- **THEN** reattach refuses and the ledger is unchanged

### Requirement: A sprite another instance took over is never destroyed or restamped

Before it deletes a recorded sprite, and before it renews the lease of a running
one, the Sprites provider SHALL read the creation marker on the sprite. If
another controller stamped the marker at or after the time this controller
recorded the sprite, the provider SHALL refuse, SHALL send no DELETE and no
marker write, and SHALL mark its own ledger record `disowned`, whether or not
that lease is still live. If this controller recorded the sprite after the other
controller's last stamp, the provider SHALL refuse only while that lease is live
and SHALL keep its record. A missing marker SHALL NOT block either operation. A
`disowned` record SHALL become `ready` again on reattach only when the marker
names another controller whose lease has lapsed.

#### Scenario: The old controller tears down an adopted sprite

- **WHEN** controller A created a sprite, its lease lapsed, controller B adopted
  it, and A destroys it or renews its lease
- **THEN** A sends no DELETE, does not write the marker, and its record becomes
  `disowned`

### Requirement: An unreadable marker keeps the sprite unless the user forces it

When the marker cannot be read or is not a marker for this sprite, the provider
SHALL NOT renew the lease, and SHALL refuse to delete and keep its record,
unless the sprite is already gone, the record is younger than one lease, or the
user ran `thegn env down --force`. `--force` SHALL NOT override a marker that
names another controller. The lifetime reaper SHALL never force, and SHALL NOT
retry such a sprite on every pass.

#### Scenario: Forced teardown with a broken marker

- **WHEN** a sprite recorded two hours ago has an unreadable marker
- **THEN** `thegn env down` refuses and `thegn env down --force` deletes it
