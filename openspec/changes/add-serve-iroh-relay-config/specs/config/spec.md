# Config

## ADDED Requirements

### Requirement: Serve Iroh relay policy is validated config

The `[serve.iroh]` table SHALL accept `relay = "off" | "custom" | "n0"`,
defaulting to `off`, and `relay_urls`, a list of URLs defaulting to empty.
With `relay = "custom"`, `relay_urls` MUST hold at least one entry, and every
entry MUST be an `https` URL with a host, no whitespace or control characters,
no path beyond `/`, no query, no fragment and no credentials; `config validate`
SHALL report each bad entry by its index. With `relay = "n0"`, a non-empty
`relay_urls` MUST be an error. With `relay = "off"`, a non-empty `relay_urls`
SHALL be ignored with a warning. Repository overlays MUST NOT be able to set `[serve.iroh]`.

#### Scenario: Default is no relay

- **WHEN** the config does not mention `[serve.iroh]`
- **THEN** the relay mode is `off` and validation reports nothing for it

#### Scenario: Custom relay requires an https URL

- **WHEN** `relay = "custom"` and `relay_urls` is empty or holds an `http://` URL
- **THEN** `config validate` reports an error

#### Scenario: Bad entries are reported by index

- **WHEN** `relay = "custom"` and the second entry has a path
- **THEN** the error names `serve.iroh.relay_urls[1]`

#### Scenario: Whitespace and control characters are rejected

- **WHEN** `relay = "custom"` and a `relay_urls` entry contains whitespace or a
  control character, such as a tab inside the host
- **THEN** `config validate` reports that entry as not a valid URL

#### Scenario: n0 with explicit URLs is rejected

- **WHEN** `relay = "n0"` and `relay_urls` is not empty
- **THEN** `config validate` reports an error

#### Scenario: Off with URLs warns

- **WHEN** `relay = "off"` and `relay_urls` is not empty
- **THEN** `config validate` reports a warning and no error

#### Scenario: Repo overlay cannot set it

- **WHEN** a repository overlay contains `[serve.iroh]`
- **THEN** overlay validation rejects the `serve` key
