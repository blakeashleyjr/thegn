# Egress proxy

## ADDED Requirements

### Requirement: Host patterns have one grammar

Egress host rules SHALL use one grammar. A bare `x.com` matches `x.com` and
every subdomain; `*.x.com` matches strict subdomains but not the apex; `=x.com`
matches exactly that host; and `*` matches any host and is valid only alone.
An entry MAY have a port suffix of `:443`, `:8000-8100`, or `:*`; without a
suffix, the policy's `ports` apply. A block entry without a port suffix blocks
every port for that host, regardless of the policy's default ports. Names
SHALL be trimmed, lowercased, have one trailing dot removed, and be converted
to IDNA A-labels. Canonical strings SHALL preserve their meaning when parsed
again, and normalized names SHALL be validated after percent-decoding and IDNA
mapping. Empty labels,
names longer than 253 bytes, and IP literals in any spelling, including
inet_aton forms such as `2852039166`, `0x7f.1`, and `127.1`, MUST be rejected
with guidance to use `allow_ip` for an IP destination.

#### Scenario: Bare, wildcard, and exact entries have distinct matching

- **WHEN** a policy parses `x.com`, `*.x.com`, `=x.com`, and `*`
- **THEN** the bare entry includes the apex and descendants, the wildcard
  excludes the apex, the exact entry matches only the apex, and `*` is the
  universal host pattern

#### Scenario: Invalid names and IP spellings are rejected

- **WHEN** a pattern has an empty label, exceeds 253 bytes, or contains an IP
  literal such as `2852039166`, `0x7f.1`, or `127.1`
- **THEN** parsing rejects it and IP-literal guidance points to `allow_ip`

#### Scenario: Canonical patterns round-trip and encoded markers are refused

- **WHEN** a canonical pattern is parsed and serialized again, or an entry
  uses percent-encoded or IDNA-mapped markers such as `%2a.example.com`
- **THEN** canonical patterns preserve their meaning, and encoded or mapped
  markers are rejected

#### Scenario: Portless deny rules block every port

- **WHEN** the allow list includes `x.com:8080` and the deny list includes
  portless `x.com`
- **THEN** a request to `x.com` on port 8080 is denied

#### Scenario: Names are normalized before matching

- **WHEN** a pattern contains surrounding whitespace, uppercase letters, a
  trailing dot, or a Unicode IDN
- **THEN** it is normalized to lowercase without the trailing dot and IDNA
  A-label form before matching

### Requirement: Destinations pass a post-resolution guard

After resolving a destination, the policy SHALL check every returned address.
RFC1918, loopback, link-local, CGNAT, and the host's own interface addresses
are denied by default. An exact `local` rule or a `guard_allow` class MAY waive
RFC1918, loopback, CGNAT, and host-interface denials. Link-local addresses are
not waivable. Cloud metadata addresses MUST remain denied and SHALL NOT be
waivable.

#### Scenario: Every resolved address is guarded

- **WHEN** a name resolves to both a public address and an RFC1918 address
- **THEN** the destination is denied because every resolved address is
  checked

#### Scenario: Exact local rules and guard classes waive permitted classes

- **WHEN** a guarded RFC1918, loopback, CGNAT, or host-interface address
  matches an exact `local` rule or an allowed `guard_allow` class
- **THEN** that address may pass the guard, but link-local addresses remain
  denied

#### Scenario: Cloud metadata remains denied

- **WHEN** a destination resolves to a cloud metadata address and a policy has
  a matching allow rule or guard exception
- **THEN** the destination remains denied

#### Scenario: Metadata cannot use the exact-local exception

- **WHEN** a cloud metadata address matches an exact `local` rule
- **THEN** the destination remains denied unconditionally

### Requirement: Policy precedence

Policy evaluation SHALL use this order: malformed host or metadata name hard
floor, deny rules, allow rules, IP literal (allowed only by `allow_ip` or
`local`), ask when approvals are enabled, then deny. A later step MUST NOT
override a decision made by an earlier step.

#### Scenario: Deny wins over allow

- **WHEN** a destination matches both a deny rule and an allow rule
- **THEN** the destination is denied

#### Scenario: Hard floors precede user rules

- **WHEN** a malformed host or cloud metadata name matches an allow rule
- **THEN** the destination is denied before ordinary rules are considered

#### Scenario: IP literals need an explicit exception

- **WHEN** the destination is an IP literal and neither `allow_ip` nor an
  matching exact `local` rule permits it
- **THEN** the destination is denied at the IP-literal precedence step

#### Scenario: Unmatched destinations ask only when enabled

- **WHEN** no earlier rule decides and approvals are enabled
- **THEN** the policy asks for approval; when approvals are disabled it denies

### Requirement: Presets are versioned data

Built-in presets SHALL be versioned data with identifiers `agent@1`,
`development@1`, and `unrestricted@1`. `agent@1` permits agent groups only.
`unrestricted@1` permits `*` through the proxy while retaining destination
guarding and auditing. A reference using `@N` SHALL remain pinned to version
N. Widening a preset MUST require a user-owned grant.

#### Scenario: A version reference remains frozen

- **WHEN** a policy selects `agent@1` and a later preset version is added
- **THEN** the existing reference continues to resolve to version 1

#### Scenario: Unrestricted still uses the guarded proxy path

- **WHEN** a policy selects `unrestricted@1`
- **THEN** `*` is routed through the proxy and destination guards and audit
  still apply

#### Scenario: Preset widening requires owner authority

- **WHEN** a repo-authored request attempts to widen a preset without a
  user-owned grant
- **THEN** the widening is denied

### Requirement: Allowlist never yields a direct route

Until an egress datapath exists, `network = "allowlist"` SHALL be lowered to
`none`, and the launch SHALL record that egress was requested. It MUST NOT
fall through to a `nat` or `host` route.

#### Scenario: Allowlist fails closed before a datapath exists

- **WHEN** a launch requests `network = "allowlist"` while no datapath exists
- **THEN** its effective network is `none`, its launch records the egress
  request, and no direct route is selected
