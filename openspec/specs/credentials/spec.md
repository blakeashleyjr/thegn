# credentials Specification

## Purpose

TBD - created by archiving change add-credential-broker. Update Purpose after archive.

## Requirements

### Requirement: Credential inventory and audit persistence are value-free

The local `thegn creds list|show|audit` commands SHALL project configured
SecretRefs and existing account, login-home, native-pane grant, pairing,
route-to-host token, model-proxy key, and managed SSH metadata with their
location and consumers. Listing and showing SHALL NOT resolve credential
values, and unknown health SHALL be represented explicitly. The SQLite
`credentials`, `credential_leases`, and `credential_audit` tables SHALL store
metadata only and SHALL NOT contain credential values. Audit persistence SHALL
use an optional bounded asynchronous sink, preserve credential resolution when
the sink is disabled or unavailable, and retain no more than 90 days of rows;
reads SHALL enforce the retention boundary after idle periods.

#### Scenario: Credential inventory contains no values

- **WHEN** any configured or tracked credential source is listed or shown
- **THEN** output identifies its location and consumers without resolving or
  printing the referenced value, and reports unknown health when presence was
  not checked

#### Scenario: Credential audit retention is bounded

- **WHEN** a credential audit event is persisted or audit history is read
- **THEN** records older than 90 days are pruned, including after an idle period

#### Scenario: Audit persistence follows the active profile

- **WHEN** a process running under a named profile resolves a credential
- **THEN** its audit rows SHALL go to that profile's state DB, never the default
  profile's

#### Scenario: A process with no audit row does not open state

- **WHEN** a process resolves no credential
- **THEN** it SHALL NOT open the state DB for auditing

#### Scenario: Bridges and read-only verbs have no audit sink

- **WHEN** a process runs a stdio bridge or a state read-only verb
- **THEN** it SHALL NOT install the persistence sink or open the state DB for
  auditing

### Requirement: A typed SecretRef is the single secret-reference vocabulary

Every configuration field that names a secret SHALL parse, once at config
load, into a typed `SecretRef` (`keyring:<account>`, `env:VAR`, `file:PATH`,
or a legacy literal), with each field's historic bare-string meaning preserved
explicitly (bare-as-env-name for `api_key_env`-family fields, bare-as-literal
for legacy token fields). The typed form MUST NOT expose a literal's value via
`Display`, `Debug`, or serialization. All ref schemes SHALL be accepted
uniformly on every secret field, including issue-tracker and CI tokens.

#### Scenario: Existing bare env-name config keeps working

- **WHEN** a config has `api_key_env = "FLY_API_TOKEN"`
- **THEN** it parses as an env-var reference and resolves from that variable,
  byte-for-byte as before

#### Scenario: keyring refs work for issue-tracker tokens

- **WHEN** an `[[issues.accounts]]` entry sets `token = "keyring:work-linear"`
- **THEN** the token resolves through the keyring backend at fetch time (today
  this string would be sent to the tracker as the literal token)

#### Scenario: A literal token warns and migrates

- **WHEN** `thegn config validate` runs against a config with a raw token
  pasted in a legacy issue-account or GitLab CI token field
- **THEN** it warns naming the field and the ref syntax to use, and
  `thegn secret migrate` stores the value in an owner-only `0600` file,
  rewrites the field to the returned ref via the comment-preserving config
  write path, and the raw value no longer appears in the file

#### Scenario: Migrate leaves an issue account from another layer alone

- **WHEN** `thegn secret migrate` finds a literal issue-account token whose
  account is not defined in the config file being rewritten, or whose token
  there is not the effective one
- **THEN** it stores nothing, writes no stub `[[issues.issue_accounts]]`
  entry, and prints a message to move the token by hand

### Requirement: All secret resolution goes through one broker seam

thegn SHALL resolve every secret through a single broker chokepoint backed by
a `SecretStore` provider seam: an object-safe trait with `keyring`, `file`,
and `env` backend kinds implemented and `exec` declared reserved, seam-classed
errors (unavailable / denied / not-found are distinguishable), and a Probe per
backend surfaced in `thegn doctor`. Consumers in substrate-free crates SHALL
receive the resolver by injection. Resolution failures MUST degrade gracefully
(an explicit unavailable `keyring:` ref surfaces unavailable rather than
silently changing identity; broker writes may choose the owner-only file
backend). Every keyring get/set/delete and availability probe MUST have a hard
deadline so no launch or cleanup wedges; presence caching MUST never cache a
secret value. A keyring call that started but exceeded its deadline MUST be
reported as outcome-unknown rather than unavailable or missing. Presence checks
MUST NOT cache an outcome-unknown result as a stable absent credential.
Presence checks MUST release their cache mutex before resolving a backend
reference. Store and forget mutations MUST invalidate the cache so a lookup
started before a mutation cannot repopulate it with an older result.
Keyring mutations through host `SecretStore` entry points MUST be serialized
through a cross-process lock, and the worker MUST retain that lock until a timed
out mutation reaches a terminal result. The current lock is rooted in the
configured secrets directory, so this guarantee applies to processes sharing
that directory; processes using different `THEGN_CONFIG_DIR` values are not yet
covered. A conflicting mutation MUST fail or wait truthfully while that lock
remains held; it MUST NOT be accepted and later overtaken by the timed-out
operation.

#### Scenario: One seam serves MCP and the rest of the shell

- **WHEN** both an MCP upstream env ref and a provider token resolve
- **THEN** both go through the same `SecretStore` seam and the same keyring
  service namespace, and no second secret-resolution layer exists

#### Scenario: Doctor shows backends and configured refs

- **WHEN** `thegn doctor` runs
- **THEN** a Secrets section lists one probe row per backend kind (with `exec`
  shown as reserved) and, per configured secret field, its backend and a
  presence-only resolves/missing status — never a value

#### Scenario: Doctor continues scanning hard-linked files after an entry vanishes

- **WHEN** a file disappears after Doctor lists its directory but before its
  metadata is read, and a later entry remains hard-linked
- **THEN** the vanished entry is skipped and Doctor still reports the
  surviving hard-linked file

#### Scenario: Headless host degrades instead of wedging

- **WHEN** a `keyring:` ref is resolved on a host with no usable credential
  store
- **THEN** the broker reports it unavailable within the bounded probe deadline
  and the caller surfaces an actionable error, without hanging or resolving a
  different backend than the configured ref

#### Scenario: A file reference reports a symlink-loop path resolution failure

- **WHEN** a `file:` reference resolves through a symlink loop
- **THEN** resolution is refused with a path-resolution diagnostic and does
  not claim that the reference's leaf path itself is a symlink

#### Scenario: A managed file secret that was never stored is not found

- **WHEN** a managed `file:` reference has neither a token file nor an identity
  sidecar
- **THEN** resolution reports not-found, so first use of an identity can create it
- **AND** a token file that exists without its sidecar is still denied

#### Scenario: A timed-out keyring read remains explicitly uncertain

- **WHEN** a keyring read starts but does not return before its deadline
- **THEN** the resolver and audit outcome report `outcome_unknown`, and a
  presence check does not cache that result as a stable absence

#### Scenario: Presence resolution does not serialize cache readers

- **WHEN** a presence check waits for a keyring or file backend
- **THEN** other presence checks and secret mutations can acquire the cache
  mutex, and a result begun before a store or forget mutation is not cached

#### Scenario: Keyring success removes a stale file fallback

- **WHEN** an account previously stored in the managed file fallback is stored
  successfully in the keyring
- **THEN** the managed file token and its account sidecar are removed while the
  secrets lock is held, and a removal failure is reported

#### Scenario: A timed-out SecretStore mutation blocks same-root mutations

- **WHEN** a keyring `set` or `del` times out after starting
- **THEN** its worker keeps the cross-process secrets lock until the OS call
  returns, so a mutation using the same configured secrets directory cannot
  be accepted and then overtaken by it

### Requirement: Managed secret writes return resolvable references

`thegn secret set` SHALL trim submitted tokens before writing either backend
and refuse a token that is empty after trimming. Managed file writers SHALL
refuse tokens whose trimmed UTF-8 representation exceeds the 64 KiB file
resolution limit before writing account metadata or replacing a token. They
SHALL refuse managed paths that cannot be represented as UTF-8 SecretRefs
before writing a token or account metadata file.

#### Scenario: A pasted token is normalized consistently

- **WHEN** `thegn secret set` receives a token with surrounding whitespace
- **THEN** it stores and resolves the trimmed token, while a whitespace-only
  token is refused before the keyring is called

#### Scenario: A managed file write stays within the reader limit

- **WHEN** a managed file writer receives a token whose trimmed size exceeds
  64 KiB
- **THEN** it refuses the write before creating account metadata or replacing
  an existing token

#### Scenario: A managed path can be represented in configuration

- **WHEN** a managed file write would need to return a path that is not valid
  UTF-8
- **THEN** it refuses before creating account metadata or writing the token

### Requirement: Secret values never persist in config, argv, logs, or the DB

Legacy issue-account and GitLab CI plaintext token values MUST be warned and
migratable; other brokered fields MUST accept explicit non-literal refs and
report their backend/presence without claiming automatic nested-map rewrites.
Secret values MUST NOT appear in any process argv (host or remote — subprocesses receive secrets via
environment or stdin only, generalizing the ssh stdin-export discipline), in
logs or tracing output (audit events carry ref names, never values, enforced
by a redaction unit test), or in the SQLite state DB (stored tokens live in
the keyring or `0600` files; existing DB-resident token rows are migrated
out).

#### Scenario: A remote exec carries its secrets off-argv

- **WHEN** a provisioning step sends env values to a managed remote
- **THEN** the values ride the streamed stdin script (or process env), and
  neither local nor remote `ps` output can contain them

#### Scenario: Audit output is provably value-free

- **WHEN** the audit event type is rendered for a fixture containing a known
  sentinel secret
- **THEN** a unit test asserts the sentinel bytes appear in no `Display`,
  `Debug`, or serialized form of the event

### Requirement: Secret access is audited without values

Every broker resolution SHALL emit a structured tracing event (target
`thegn::secret::audit`) carrying the ref name, backend kind, consumer
component tag, and outcome. Managed SSH authorization, rotation, and custody
retirement SHALL persist the existing value-free lifecycle events with their
action, outcome, and identity context; retirement SHALL distinguish `absent`
custody from a successfully `revoked` record. Persistence MUST be optional,
bounded, asynchronous, and MUST NOT delay credential resolution, add event-loop
work, or add wake sources.
`thegn secret audit` SHALL summarize configured refs with backend and current
presence outcome. Tracing remains available independently of the optional
database sink.

#### Scenario: A resolution is attributable

- **WHEN** the fly provider resolves its API token during provisioning with
  tracing enabled
- **THEN** an audit event records the ref name, the backend that answered,
  `provider:fly` as consumer, and success — and contains no token bytes

#### Scenario: Destroy with no custody row is audited as absent

- **WHEN** provider destroy retires an instance that has no managed SSH
  custody row
- **THEN** the audit event reports `outcome="absent"`, distinct from a
  successful revocation

#### Scenario: A calendar token is brokered and listed value-free

- **WHEN** a remote calendar account (`ics_url` or `caldav`) configures `token`
  as a `keyring:`, `env:` or `file:` ref or as a bare literal
- **THEN** the token resolves through the broker under consumer
  `calendar:<account>`, emitting one value-free audit event; a configured ref
  that cannot be resolved sends no request; `thegn secret list` and
  `thegn secret audit` show the field as
  `calendar.accounts[<account>].token` with its backend and presence only; and
  `thegn secret migrate` moves a literal token into the broker and rewrites the
  field exactly once

### Requirement: Doctor reports headless secret custody posture

`thegn doctor` SHALL include a host-neutral headless posture report that flags
configured `keyring:` SecretRefs and referenced files whose full Unix
permission bits are not exactly `0600`. It SHALL also report unset
`model_credentials` for configured Sprites environments, live admin-scoped
remote pairings, and non-loopback TCP binds. The JSON and human-readable
reports SHALL name affected fields, observed file modes, environment names,
pairing labels, and bind addresses without reading or printing secret
contents. Missing files, metadata failures, platforms without Unix mode bits,
and unavailable pairing data SHALL remain unknown; unknown checks SHALL make
the overall posture incomplete when no known finding already determines the
result. An absent state database SHALL mean there are no persisted pairings.

#### Scenario: Keyring references are visible to headless operators

- **WHEN** doctor inspects a config containing a configured `keyring:` ref
- **THEN** the headless posture report lists that field as keyring-only without
  attempting to resolve or reveal its value

#### Scenario: A file reference has broader permissions

- **WHEN** a configured `file:` reference points to a file whose full mode is
  not `0600`
- **THEN** doctor reports the field and observed mode without reading its
  contents

#### Scenario: An uninspectable file remains unknown

- **WHEN** a configured file reference is missing, its metadata cannot be
  read, or the platform has no Unix mode bits
- **THEN** doctor names the field as unknown and does not report it as a
  verified private file

#### Scenario: An absent or unreadable pairing database is distinguished

- **WHEN** doctor checks remote pairings and the state database is absent or
  unavailable
- **THEN** an absent database reports an empty pairing set, while an
  unavailable database reports unknown pairing status

### Requirement: Managed SSH keys are scoped and rotatable

thegn-managed SSH keys SHALL support per-provider-account scoping
(`[credentials.ssh] managed_key_scope = "shared" | "per-account"`, default
`per-account`): with `per-account`, newly provisioned instances
are authorized against a key private to that provider account, while existing
instances keep working against the shared key. `thegn secret ssh rotate` SHALL
generate a replacement key, authorize it on every recorded live instance in
scope, verify connectivity with the new key before de-authorizing the old one,
and roll back replacement authorization on authorization/verification failure.
Before any remote mutation, a value-free recovery entry SHALL persist the
replacement path/fingerprint and planned retiring path; any interrupted or
incomplete cleanup remains visible and retryable; a scope pass that only
settles an interrupted rotation SHALL report it as recovered, not rotated,
while other selected scopes may rotate in the same invocation. Retry advice
SHALL preserve the original account filter and explain that it processes the
full selection again. A later de-authorization
failure SHALL re-authorize the old key everywhere before local rollback; if
that repair is incomplete, the verified replacement stays canonical and the
retiring key remains recorded as auxiliary recovery custody so no instance is
stranded and no live key becomes invisible. This live connection-proof contract
covers direct-SSH providers (VPS, Fly, machine0) and Sprites SSH-over-WSS. A
Sprites record SHALL retain its value-free originating worktree, prove the
staged identity through `sprite-proxy`, bind that proxy resolution to the exact
provider/account/instance tuple, and disable ControlMaster reuse; legacy records
missing that context SHALL refuse before mutation. Rotation SHALL resolve each
custody record to exactly one configured provider credential identity; when a
record (for example a `shared`-scope row) matches several distinct configured
accounts of its provider, rotation SHALL refuse rather than pick one by config
order. Remote command output quoted in a rotation error SHALL have terminal
controls neutralized. Provider destroy SHALL
retire the exact provider/account/instance custody record only after remote
deletion succeeds or is confirmed already absent. A VPS destroy SHALL refuse
before any remote request when the ledger record and the configured
credentials both carry a provider account and the two differ, keeping the
ledger record and custody: another account's inventory cannot confirm absence.

Custody reads and complete inventory enumeration SHALL distinguish a missing
record from an unreadable or malformed record. Rotation, revocation, destroy,
and audit paths MUST fail closed on the latter and preserve the record as
evidence of a potentially live remote authorization.

#### Scenario: Rotation never bricks a fleet

- **WHEN** `thegn secret ssh rotate` fails to re-authorize one of three live
  instances
- **THEN** the old key remains authorized everywhere, any replacement
  authorization is removed where possible, local custody still points at the
  old key, and any incomplete cleanup remains recorded with its value-free path
  and fingerprint for the next recovery attempt

#### Scenario: Recovery restores a primary private key stranded during promotion

- **WHEN** recovery finds the primary private key stranded at its recorded
  backup path while the canonical public half still names the primary
- **THEN** it restores the primary private key before choosing a recovery
  direction

#### Scenario: Recovery probes the primary when auxiliary connection fails

- **WHEN** the auxiliary recovery transport cannot be constructed
- **THEN** recovery proceeds if a primary-key authorization probe succeeds, and
  retains the recovery state if the primary cannot be proven authorized

#### Scenario: Per-account scoping bounds a compromise

- **WHEN** `managed_key_scope = "per-account"` is set and a new DigitalOcean
  instance is provisioned
- **THEN** it authorizes the DigitalOcean account's key, and rotating or
  retiring that key does not affect instances of other provider accounts

#### Scenario: Destroy under another provider account keeps the record

- **WHEN** a VPS ledger record is stamped with provider account A and destroy
  runs with credentials for account B
- **THEN** destroy refuses before sending the DELETE, and the ledger record
  and SSH custody remain

#### Scenario: Corrupt custody is not treated as absent

- **WHEN** a managed-key custody JSON record is unreadable or malformed
- **THEN** inventory and the lifecycle mutation targeting that record return an
  actionable error, the file remains in place, and no remote deletion proceeds
  on the assumption that no key was authorized

### Requirement: SSH host-key verification follows one policy table

Every ssh invocation thegn constructs SHALL name one of four connection
classes — user-declared host, managed fresh instance, loopback over an
authenticated transport, in-sandbox bootstrap — and obtain its host-key
options from a single policy chokepoint: user-declared hosts defer to the
user's own ssh trust configuration; managed fresh instances use accept-new
against a per-instance known_hosts file deleted with the instance; loopback
endpoints tunneled over an already-authenticated transport may disable inner
host-key checking or pin via a host-key alias, with the class recorded;
in-sandbox bootstrap uses accept-new scoped inside the sandbox. No host-key
option literal SHALL appear outside the chokepoint (enforced by a shrink-only
ratchet), and `thegn doctor` SHALL print the class → policy table.

#### Scenario: A new call site cannot invent a fourth policy

- **WHEN** code outside the chokepoint adds a `StrictHostKeyChecking` literal
- **THEN** the host-key ratchet check in `just lint` fails until the site goes
  through the chokepoint with a named class

#### Scenario: Managed-instance pins die with the instance

- **WHEN** a managed VPS is destroyed
- **THEN** its per-instance known_hosts pin is removed and no entry for it was
  ever written to the user's global known_hosts

### Requirement: Agent forwarding and pane secret exposure are explicit policy

SSH agent forwarding SHALL be forced off for managed fresh instances and
loopback-tunneled endpoints, and SHALL default off for user-declared hosts unless
the user opts in. No sandbox tier SHALL mount the user session-bus runtime
directory by default; sealed and sealed-tunnel profiles SHALL additionally drop
`SSH_AUTH_SOCK` from environment passthrough. Explicit config may re-add either
capability and doctor flags it. `thegn doctor` SHALL enumerate, per
sandbox tier, exactly which secret-bearing env vars, sockets, and mounts that
tier's effective config would expose to a pane.

#### Scenario: A sealed pane cannot reach the OS keyring or the agent

- **WHEN** a pane runs under the sealed profile with default config
- **THEN** `SSH_AUTH_SOCK` is absent from its environment and the session-bus
  runtime directory is not mounted, so neither the user's ssh-agent nor the
  Secret Service is reachable from inside

#### Scenario: Exposure is visible before it bites

- **WHEN** `thegn doctor` runs with the default hardened config
- **THEN** the exposure listing shows the forge-token env vars, agent-socket env
  setting, and GPG home mount, while also showing that `/run/user` is not
  mounted and agent forwarding defaults off

#### Scenario: Runtime exposure follows accepted mount semantics

- **WHEN** `thegn doctor` checks configured mounts for `/run/user` exposure
- **THEN** it applies launch validation and tilde expansion before resolving
  symlinks, ignores mount specs launch would reject, and sanitizes the warning
  paths before terminal output

### Requirement: Credential-broker operations are operator-surface catalog rows

Every externally invokable broker operation (set, remove, list, migrate,
audit, ssh-rotate) SHALL be a `thegn_core::capability::CATALOG` row projected
on the operator surfaces only (CLI and control API — not MCP, not plugins),
gated by the single `required_scope(verb)` policy table. Listing operations
return ref names and backends only, and no surface SHALL expose a
secret-value read operation.

#### Scenario: An MCP client cannot enumerate secrets

- **WHEN** the MCP surface projects the capability catalog
- **THEN** no `secret.*` capability appears in its tool list, and the pinned
  surface-set test covers the rows

### Requirement: Kaneo logout removes only its recorded device-token reference

Kaneo login and logout mutations for one instance SHALL be serialized across
processes across both broker and DB updates. Logout SHALL remove the backend
entry named by the persisted SecretRef, using broker ownership checks, before
deleting the DB row. A cleanup failure SHALL be returned and SHALL preserve the
DB reference; an absent DB row SHALL NOT delete a broker entry by account name.

#### Scenario: Logout removes the recorded device token

- **WHEN** a Kaneo instance has a persisted device-token SecretRef and logout
  succeeds
- **THEN** the referenced broker entry and DB row are both removed

#### Scenario: Logout preserves a reference after refused cleanup

- **WHEN** the broker refuses to remove a referenced device token
- **THEN** logout reports the failure and retains the DB row for retry

#### Scenario: Logout without a row leaves an independent broker secret alone

- **WHEN** a Kaneo instance has no DB token row
- **THEN** logout does not remove any broker secret under the corresponding
  account name

### Requirement: Managed file secrets can be sealed with a pluggable key source

The managed 0600 file store SHALL support an optional `[secrets].key_source`
using an environment variable, an owner-only file, or (on macOS) an item in the
login Keychain. When configured, new managed file entries SHALL use an
authenticated envelope with a per-entry data key wrapped by the
key-encryption key; `thegn secret seal` SHALL migrate existing plaintext
managed entries. Before sealing it SHALL write the identity sidecar
for a sidecar-less managed token whose readable prefix hashes to its exact
filename, and SHALL leave unprovable tokens untouched. A configured
environment key SHALL be read once during single-threaded startup and removed
from the host process environment.
A configured `keychain:ACCOUNT` key SHALL be read once during startup from the
login Keychain item with service `thegn-seal` and that account, through
`/usr/bin/security` with a bounded wait and without starting a host thread; a
missing item, a locked or refusing Keychain, and a timeout SHALL each leave the
key source unavailable with a message naming the cause. Wrong-key
authentication SHALL be reported as denied, and an unavailable key source SHALL
be reported as unavailable with a repair hint. The managed secret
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
