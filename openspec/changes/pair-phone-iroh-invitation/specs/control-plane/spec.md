## ADDED Requirements

### Requirement: Phone pairings are issued as Iroh invitations

`thegn pair phone` SHALL issue its phone pairing code inside the versioned
Iroh invitation that `thegn pair direct new` uses. It SHALL print the
invitation as a terminal QR code, or write it to a new owner-only file when
`--out` is given, and SHALL print both when `--out` and `--qr` are given. It
SHALL NOT print an HTTP or HTTPS pairing link. It SHALL name the
`thegn pair approve <id>` step, and SHALL NOT print the ordinary control token
warning of `thegn pair direct new --qr`.

The peer ID, direct addresses and relay URLs SHALL default to those of the live
`thegn serve` for the same state directory. Any `--address` or `--relay-url`
SHALL replace all of the server's paths. When no live server is known and the
operator gives no complete endpoint, the command SHALL fail without storing a
pairing code. An `--endpoint-id` that differs from the live server's SHALL NOT
be combined with that server's paths.

When a live phone code is presented with its correct secret by a caller with no
authenticated Iroh endpoint identity, `/v1/pair` SHALL answer 401 with a message
that names Iroh, and SHALL NOT consume the code. A wrong secret, an unknown code
and an expired, revoked or redeemed code SHALL get the generic refusal.

#### Scenario: A phone redeems an invitation from the running server

- **WHEN** `thegn serve --iroh-direct` is running, `thegn pair phone --worktree <path>` issues an invitation, and a peer redeems its code over Iroh
- **THEN** the peer gets a token pending approval, with device kind `phone`, bound to its endpoint ID

#### Scenario: No HTTP link is printed

- **WHEN** `thegn pair phone` succeeds
- **THEN** its output contains no `http://` or `https://` pairing link

#### Scenario: The output describes a restricted phone token

- **WHEN** `thegn pair phone` prints a QR code
- **THEN** its output names the `thegn pair approve <id>` step and does not call the token an ordinary control token

#### Scenario: No server and no endpoint

- **WHEN** `thegn pair phone` runs with no live server and no `--endpoint-id`
- **THEN** it fails naming both ways to supply the endpoint, and no pairing code is stored

#### Scenario: A phone code is sent over HTTP

- **WHEN** a live phone code with its correct secret is posted to `/v1/pair` over TCP
- **THEN** the reply is 401, says the code must be redeemed over Iroh, and the code stays redeemable

#### Scenario: A wrong secret learns nothing

- **WHEN** a phone code's ID is posted with a wrong secret over TCP
- **THEN** the reply is the same generic refusal as for an unknown code
