## ADDED Requirements

### Requirement: Direct peer profiles store their relay policy

Redeeming a direct invitation SHALL save a relay policy in the peer profile:
`disabled` when the invitation lists no relay URLs, otherwise `custom` with
exactly the invitation's relay URLs. A profile SHALL never hold the n0 default
relays. `pair direct me` SHALL dial only under the saved policy and SHALL
re-validate it before dialling: a relay URL that is not HTTPS or carries
credentials, a query or a fragment SHALL be refused, and the error SHALL name
the URL's index without echoing the URL. A profile saved before the policy
existed SHALL load, and its legacy relay URL list SHALL become the policy.

#### Scenario: A relay-only invitation redeems and `me` uses the relay

- **WHEN** an invitation lists only a relay URL served by an in-process relay
- **THEN** redemption saves a `custom` policy with that URL, and `me` under the
  saved policy succeeds and reports a relay path

#### Scenario: A saved profile without its relay policy cannot use the relay

- **WHEN** `me` dials a relay-only target under a `disabled` policy
- **THEN** the client refuses the relay address

#### Scenario: A credentialed relay URL in a saved profile is refused

- **WHEN** a saved profile's policy lists a relay URL with credentials
- **THEN** `me` fails before dialling, naming the index and not the secret

#### Scenario: A legacy profile loads

- **WHEN** a profile has `relay_urls` and no `relay` field
- **THEN** it loads with a `custom` policy containing those URLs
