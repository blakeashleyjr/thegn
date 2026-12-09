## MODIFIED Requirements

### Requirement: Forge text is safe at terminal and JSON boundaries

Untrusted PR titles, branch names, issue titles, issue URLs, issue authors,
issue bodies, notification text, and other forge supplied fields SHALL pass
through the shared terminal text policy at human output boundaries. Single-line
fields SHALL not add rows; issue bodies MAY retain ordinary line layout while
controls and bidi/invisible formatting are neutralized. `--json` output SHALL
retain original parsed values and encode terminal-sensitive characters as JSON
escapes. Provider models SHALL preserve exact refs, OIDs, and URLs for identity
and cache checks. Desktop notifications SHALL pass text as data to a fixed
platform script.

#### Scenario: Provider text reaches human and JSON outputs

- **WHEN** provider text contains line controls, bidi controls, or invisible
  formatting characters
- **THEN** human output stays within its intended rows and display widths
- **AND** JSON output parses to the original provider values without raw
  terminal-sensitive characters in its bytes

#### Scenario: Provider values participate in identity checks

- **WHEN** a PR ref contains an invisible format character and matches the
  checked-out branch exactly
- **THEN** the provider model retains the ref and cache admission compares the
  original values

#### Scenario: Notification text contains a quote delimiter

- **WHEN** notification data contains quote characters
- **THEN** platform script syntax remains fixed and the text is passed as data
