# Issue phone pairings as Iroh invitations

Linear: THE-4617

## Why

`thegn pair phone` minted a phone code and printed HTTP pairing links. A phone
code redeems only over Iroh, so every one of those links failed with "invalid,
expired, or already-redeemed pairing code".

## What changes

- `thegn pair phone` builds the same versioned invitation as
  `thegn pair direct new`, prints it as a terminal QR code or writes it with
  `--out`, and prints no HTTP link. `--host` and `--port` are removed from it.
- `thegn serve` records its Iroh peer ID, addresses and relay URLs in the state
  database. `pair phone` uses them while that server is live, unless
  `--endpoint-id`, `--address` or `--relay-url` say otherwise.
- `/v1/pair` tells a caller that holds a live phone code's secret to redeem it
  over Iroh. Every other refusal keeps the generic message.
- The command needs a build with the `iroh` feature, like `pair direct`.

## Security boundary

The distinct refusal is returned only after the secret is verified and only for
a code that could still be redeemed, so it does not reveal which codes exist.
The published record holds no secret.

Out of scope: the `pairings.issue` API (THE-4227).
