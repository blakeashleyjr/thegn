## ADDED Requirements

### Requirement: Device credentials expire after an idle window with a hard cap

The daemon SHALL mint phone device tokens with an idle expiry configured by
`serve.device_token_idle_days` (default 30) and a hard lifetime configured by
`serve.device_token_max_days` (default 90). The idle value SHALL be between 1
and the maximum, and the maximum SHALL be between 1 and 365 days. When an
authenticated device token has less than half its idle window remaining, the
daemon SHALL move its expiry to the earlier of `now + idle` and
`created_at + max`. Expired tokens SHALL remain unauthorized and SHALL NOT be
revived. The HTTP `/v1/me` response for a device token SHALL include
`expires_at` and `hard_expires_at` as epoch milliseconds (nullable where the
corresponding deadline is unavailable); ordinary token replies SHALL retain
their existing shape.

#### Scenario: A phone token is minted with its idle expiry

- **WHEN** a phone pairing code is redeemed with a configured idle lifetime
- **THEN** the new device token expires at `now + idle`

#### Scenario: A device token slides only below half of its idle window

- **WHEN** an authenticated device token has less than half of its idle window
  remaining
- **THEN** its expiry moves to the earlier of `now + idle` and the hard cap
- **WHEN** at least half of the idle window remains
- **THEN** its expiry is unchanged

#### Scenario: A mismatched transport peer does not slide a device token

- **WHEN** a bound device token is presented from a peer other than its bound
  Iroh endpoint with less than half its idle window remaining
- **THEN** the request receives HTTP 401 and the token's expiry is unchanged

#### Scenario: A device token never slides past its hard cap

- **WHEN** sliding would move a device token beyond `created_at + max`
- **THEN** its expiry is set to the hard cap and does not move beyond it

#### Scenario: An expired device token is not revived

- **WHEN** a device token has expired
- **THEN** the request receives the usual HTTP 401 response and its expiry is
  not changed

#### Scenario: A legacy device token is rejected at its hard cap

- **WHEN** a legacy device token has no stored idle expiry and its creation-based
  hard cap has been reached
- **THEN** the request receives the usual HTTP 401 response without backfilling
  an expiry

#### Scenario: `/v1/me` reports expiry only for device credentials

- **WHEN** a device token requests `/v1/me`
- **THEN** the reply includes `expires_at` and `hard_expires_at` in epoch
  milliseconds
- **WHEN** an ordinary token requests `/v1/me`
- **THEN** the reply contains only its existing pairing ID, label, and scopes
