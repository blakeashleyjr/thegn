# Truthful usage account states

Linear: THE-2782

## Why

The usage overlay currently describes an opt-in network consent setting as a
connectivity failure and reports provider failures as free-text notes. This
makes account state hard to understand and prevents the UI from using stable,
readable labels.

## What Changes

- Give account usage snapshots structured reasons for consent, credentials,
  expiry, rate limits, transport failures, HTTP errors, and local session state.
- Check Claude credential expiry before making a request and use the default
  Claude home identity file when its identity file lives beside the home.
- Omit a missing Antigravity home, classify network responses, and log one
  token-free reason per gathered account.
- Render familiar plan, tier, seat, organization, and account labels.

## Impact

- **Specs**: add the `usage-tracker` state and presentation requirements.
- **Help**: explain the state labels and the network consent boundary.
- **Scope**: no configuration keys, network destinations, or token storage are
  added.
