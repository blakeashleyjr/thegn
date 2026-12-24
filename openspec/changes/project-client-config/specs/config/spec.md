## ADDED Requirements

### Requirement: The config topic carries a versioned client projection

The `config` view topic SHALL carry, beside the key bindings, a `theme`, a `ui`
and a `layout` section and a `generation`. Each section SHALL carry a `version`
that is 0 when the section is not served. `theme` SHALL hold the resolved
palette, with user themes and overrides applied, as `R;G;B` tokens. The
generation SHALL rise with each reload of the daemon's own configuration that
changes the projection. A client SHALL treat an absent section, and a section
version it does not know, as not served, and SHALL ignore unknown fields.

#### Scenario: A theme edit is published

- **WHEN** a subscribed client is connected and the user saves a new
  `[theme] preset` or `[theme.colors]` value
- **THEN** the client receives a body with the new tokens and a higher generation

#### Scenario: An older daemon

- **WHEN** a body carries key bindings only
- **THEN** it still parses, and the client keeps its own default theme

### Requirement: The graphical client follows the daemon's theme

The graphical client SHALL draw with the daemon's theme and SHALL apply a change
to it without a restart or a change to its own settings file. A theme chosen in
the client's own settings or on its command line SHALL take precedence. The
client MUST NOT enable clipboard writes by terminal programs because the
daemon's configuration allows them.

#### Scenario: The seat chose no theme

- **WHEN** the daemon's `[theme]` changes and the client has no theme of its own
- **THEN** the running client is restyled

#### Scenario: The seat chose a theme

- **WHEN** the daemon's `[theme]` changes and the client's settings name a theme
- **THEN** the client keeps its own theme
