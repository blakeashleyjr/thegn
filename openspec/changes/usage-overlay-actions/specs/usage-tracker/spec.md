# Usage Tracker

## ADDED Requirements

### Requirement: Live usage fetch consent is confirmed in the overlay

When `[usage] allow_network` is false, the Usage overlay SHALL offer `n` to
open a multiline confirmation naming the Claude OAuth token destination, the
Antigravity token destination, the Codex app-server quota query, and the usage
polling cadence. The prompt SHALL
state that Claude subscription OAuth is intended for native apps and that this
fallback is unsupported. The prompt SHALL default to cancel, so Enter, `n`, or
Esc leaves consent off. Explicit `y` SHALL persist `usage.allow_network = true`
through the checked config writer and trigger a usage refresh.

#### Scenario: User enables live fetch

- **WHEN** the user confirms the overlay prompt
- **THEN** consent is saved and an immediate usage refresh starts
- **AND** the user explicitly chose `y` rather than accepting the default

#### Scenario: User declines live fetch

- **WHEN** the user dismisses or declines the prompt
- **THEN** consent remains off and no config write occurs
- **AND** Enter alone selects cancel

### Requirement: Hidden usage accounts can be revealed for one session

`[usage] hidden` SHALL default to an empty list of account labels or credential-
home paths. Hidden accounts SHALL be absent from the Usage overlay and statusbar
badge unless the user enables the overlay's session-only reveal toggle. The
toggle SHALL NOT write config. The statusbar badge SHALL identify the account's
provider and the window closest to its limit, formatted as
`<provider> NN% · <window>`.

#### Scenario: Hidden accounts are normally omitted

- **WHEN** a hidden label or home path matches a gathered account
- **THEN** that account is omitted from the overlay and badge

#### Scenario: Hidden home paths match after path resolution

- **WHEN** a hidden home path differs from the account's credential home only
  by a leading `~`, trailing separators, `.`/`..` segments, or a symlinked
  parent directory
- **THEN** the account is still omitted, and both the overlay and the badge use
  the same matcher, resolving existing paths before lexical fallback

#### Scenario: Hidden accounts are temporarily revealed

- **WHEN** the user toggles hidden accounts in the Usage overlay
- **THEN** they appear for the session without changing the saved hidden list

#### Scenario: Statusbar badge names the tightest limit

- **WHEN** multiple accounts or windows report usage
- **THEN** the badge shows the provider, percentage, and window with the highest
  usage percentage, and uses the configured severity thresholds for its color

### Requirement: Gathered usage labels are safe and nonempty

Every gathered account label SHALL have control characters removed, be limited
to 64 characters, and remain nonempty. A configured label SHALL take precedence
over a parsed account identity after sanitization. If the configured label and
the credential-home display path both sanitize to empty, the row SHALL use a
safe placeholder.

#### Scenario: Configured labels are sanitized without losing precedence

- **WHEN** a configured account label contains control characters or exceeds
  the label length limit
- **THEN** the gathered row uses its sanitized label instead of the parsed
  identity label

#### Scenario: A path-derived label sanitizes to empty

- **WHEN** no configured label or usable identity exists and the credential
  home path consists only of control characters
- **THEN** the gathered row uses a nonempty safe placeholder

### Requirement: Usage alerts follow effective gauge thresholds

When both alert levels are enabled, a critical threshold below the warn
threshold SHALL be clamped to the warn threshold, matching the usage gauge.
A standalone critical threshold SHALL retain its configured value, and a
disabled critical threshold SHALL remain disabled.

#### Scenario: Critical threshold is below warn

- **WHEN** warn is enabled at 90 percent and critical is enabled at 80 percent
- **THEN** usage at 85 percent does not raise a Critical alert
- **AND** Critical begins at the effective 90 percent threshold

#### Scenario: Critical threshold is configured without warn

- **WHEN** warn is disabled and critical is enabled at 80 percent
- **THEN** Critical begins at 80 percent

### Requirement: Usage refresh preserves the reading position

When new account data rebuilds an open Usage overlay, the overlay SHALL retain
its current scroll offset while that offset remains valid. If the refreshed
content is shorter, the offset SHALL be clamped to the final valid viewport.

#### Scenario: Refreshed Usage content still covers the current viewport

- **WHEN** a usage poll refreshes the open overlay without removing the
  displayed section
- **THEN** the overlay remains at the same scroll offset

#### Scenario: Refreshed Usage content no longer reaches the current viewport

- **WHEN** a usage poll shortens the content below the current scroll offset
- **THEN** the overlay moves only to the final valid scroll offset
