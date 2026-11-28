# Usage Tracker

## ADDED Requirements

### Requirement: Live usage fetch consent is confirmed in the overlay

When `[usage] allow_network` is false, the Usage overlay SHALL offer `n` to
open a confirmation that names the saved Claude token transmission destination
and cadence. A yes SHALL persist `usage.allow_network = true` through the
checked config writer and trigger a usage refresh; a no SHALL leave config
unchanged.

#### Scenario: User enables live fetch

- **WHEN** the user confirms the overlay prompt
- **THEN** consent is saved and an immediate usage refresh starts

#### Scenario: User declines live fetch

- **WHEN** the user dismisses or declines the prompt
- **THEN** consent remains off and no config write occurs

### Requirement: Hidden usage accounts can be revealed for one session

`[usage] hidden` SHALL default to an empty list of account labels or credential-
home paths. Hidden accounts SHALL be absent from the Usage overlay and statusbar
badge unless the user enables the overlay's session-only reveal toggle. The
toggle SHALL NOT write config. A statusbar badge describing accounts from only
one provider SHALL name that provider.

#### Scenario: Hidden accounts are normally omitted

- **WHEN** a hidden label or home path matches a gathered account
- **THEN** that account is omitted from the overlay and badge

#### Scenario: Hidden accounts are temporarily revealed

- **WHEN** the user toggles hidden accounts in the Usage overlay
- **THEN** they appear for the session without changing the saved hidden list
