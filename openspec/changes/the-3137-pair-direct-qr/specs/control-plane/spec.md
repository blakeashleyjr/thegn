## ADDED Requirements

### Requirement: Direct invitation can be shown as a terminal QR code

`thegn pair direct new` SHALL accept `--qr`. With `--qr`, the command SHALL
encode the shared invitation QR text form (`Invitation::qr_text`, compact JSON
after the `thegn-invite:` prefix, without base64url expansion) as a QR code at
error-correction level M and print it to stdout as Unicode half blocks with a
four-module quiet zone on every side. The shared `Invitation::parse` SHALL
round-trip that text, preserving the endpoint ID, addresses, relay URLs,
one-time code and label, and SHALL continue to accept legacy base64url-encoded
`thegn-invite:` texts. `--out` SHALL be optional when `--qr` is given and
required otherwise.

When both `--out` and `--qr` are given, the command SHALL write the versioned
invitation file and print the QR code. The command SHALL print a one-line
warning immediately above the code saying that it holds a one-time pairing
code and must not be screenshotted or shared. The code SHALL NOT appear in
argv or logs.

With `--qr`, the command SHALL also print a one-line warning before the code
saying that the invitation yields an ordinary control token, not a restricted
phone token, with no worktree fence, endpoint binding or idle expiry, until it
is revoked.

A typical invitation (64-character endpoint ID, one IPv4 and one IPv6 address,
one HTTPS relay URL, the 78-character `tgp1_` one-time code and a short label)
SHALL fit an 80-column terminal. When the QR code is wider than the terminal,
the command SHALL fail with a message naming the needed and available columns,
SHALL NOT store the pairing code, SHALL NOT write the invitation file and
SHALL NOT print any part of the code.

#### Scenario: QR printed after the warning

- **WHEN** an operator runs `thegn pair direct new --endpoint-id <id> --address <ip:port> --relay-url <https-url> --qr` in a terminal at least as wide as the code
- **THEN** the command stores the pairing code, prints the unrestricted-token and one-time-code warnings and then the complete QR block

#### Scenario: QR wider than the terminal is refused with nothing persisted

- **WHEN** the QR code needs more columns than the terminal has
- **THEN** the command fails naming both widths, and no pairing row, invitation file or partial QR is produced

#### Scenario: `--out` is optional only with `--qr`

- **WHEN** `thegn pair direct new` is given neither `--out` nor `--qr`
- **THEN** argument parsing fails with a missing required argument
