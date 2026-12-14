## ADDED Requirements

### Requirement: Automatic media selection survives an unavailable MPD credential

On Linux, automatic media selection SHALL skip the MPD source when its
configured credential is missing or credential resolution fails. Other
automatic sources MUST remain available. Explicit MPD selection SHALL continue
to fail closed when its configured credential cannot be resolved. Host
credential resolution MUST run on Tokio's blocking pool and MUST be resolved
and audited once per media credential configuration, then reused by its callers
until that configuration changes.

#### Scenario: Automatic media selection skips MPD after a credential refusal

- **WHEN** the automatic backend's MPD credential is missing, unavailable,
  denied, or has an unknown resolution outcome
- **THEN** the MPD socket is cleared and the other automatic sources remain
  eligible

#### Scenario: Explicit MPD selection refuses an unresolved credential

- **WHEN** the MPD backend is selected and its configured credential cannot
  be resolved
- **THEN** client construction fails before connecting to MPD

### Requirement: Cover-art requests reject special-purpose destinations

Cover-art HTTP destinations MUST reject IPv4 benchmarking (`198.18.0.0/15`),
protocol assignment (`192.0.0.0/24`), the local-use NAT64 prefix
(`64:ff9b:1::/48`), and Teredo (`2001::/32`), in addition to the existing
internal and special-purpose address checks. IPv4 addresses embedded in the
standard NAT64 prefix MUST be checked against the IPv4 destination policy.

#### Scenario: Cover-art destination resolves to a special-purpose address

- **WHEN** a cover-art URL resolves to one of the listed special-purpose
  ranges
- **THEN** the fetch is refused before connecting
