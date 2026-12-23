# Localization

## ADDED Requirements

### Requirement: Help overlay chrome uses the embedded catalog

The help overlay's own title, search placeholder, empty-result message, table
of contents overflow label, generated backlink label, and keyboard hint labels
SHALL render through the embedded localization catalog; their en-US values MUST
preserve the existing English output.

#### Scenario: Help chrome follows the active locale

- **WHEN** the help overlay is rendered with a shipped locale active
- **THEN** its title, search affordance, empty-result message, table of
  contents overflow label, generated backlink label, and keyboard hints use
  that locale's catalog values

#### Scenario: Help chrome keeps the English baseline

- **WHEN** the help overlay is rendered with `en-US` active
- **THEN** its title, search affordance, empty-result message, table of
  contents overflow label, generated backlink label, and keyboard hints retain
  their existing English text

### Requirement: Translations are compiled in with zero runtime I/O

Shipped translation sources SHALL be compiled into the binary, and the active
locale MUST be resolved once before the first frame without runtime translation
file I/O. Runtime lookup SHALL fall back to the en-US value when a localized
key is unavailable rather than returning an empty value or panicking.

#### Scenario: Locale sources are embedded

- **WHEN** the application starts
- **THEN** its shipped locale sources are available from the binary without
  runtime filesystem reads

#### Scenario: Missing localized key falls back

- **WHEN** runtime lookup cannot find a localized value
- **THEN** the en-US value renders rather than an empty label or panic

#### Scenario: Portable default locale does not emit a warning

- **WHEN** `LC_ALL`, `LC_MESSAGES`, or `LANG` selects `C` or `POSIX`, with or
  without a codeset suffix such as `.UTF-8`
- **THEN** startup selects the built-in default locale, preserves the
  environment variable as the locale source, and emits no invalid-language
  diagnostic

### Requirement: The e2e freeze pins the locale

Under `THEGN_E2E=1` the active locale SHALL resolve to `en-US` regardless of `[ui] language` and the host locale, so muse baselines are locale-deterministic; the pseudolocale hook MUST be inert under the freeze.

#### Scenario: Frozen instance ignores configured language

- **WHEN** thegn starts with `THEGN_E2E=1` and `[ui] language = "ja-JP"`
- **THEN** the active locale is `en-US` and rendered chrome matches the recorded en-US baselines

### Requirement: A pseudolocale proves layout safety without translations

thegn SHALL derive a test-only pseudolocale from the en-US bundle (non-ASCII, cell-width expanded, interpolation placeholders preserved) and unit tests MUST use it to prove translated strings truncate/flex within their panel budgets; it SHALL be reachable for developers only via `THEGN_PSEUDOLOCALE=1` (never a selectable `[ui] language` value, never active under `THEGN_E2E`).

#### Scenario: Expanded strings truncate

- **WHEN** a chrome layout site renders a pseudolocale string wider than its allotted columns
- **THEN** it truncates/flexes to the cell budget rather than overflowing

#### Scenario: Pseudolocale is not a language

- **WHEN** a user sets `[ui] language` to the pseudolocale identifier
- **THEN** it is treated as an unknown locale (per-key fallback to en-US), not served

### Requirement: en-US is the exact translation key schema

Every shipped embedded locale SHALL have exactly the en-US key set, enforced by
a unit test: both orphan and missing keys MUST fail naming the locale and key.
Runtime per-key fallback SHALL remain defensive compatibility behavior, and
`thegn doctor` SHALL print the resolved locale and parity/coverage status.

#### Scenario: Orphan key fails

- **WHEN** a locale file adds a key that en-US does not define
- **THEN** the parity test fails naming the locale and key

#### Scenario: Missing shipped key fails the gate

- **WHEN** ja-JP lacks a key present in en-US
- **THEN** the parity test fails before the incomplete bundle can ship

#### Scenario: Defensive fallback remains compatible

- **WHEN** runtime lookup cannot find a localized value
- **THEN** the en-US value renders rather than an empty label or panic

### Requirement: Relative times and calendar names localize through one core layer

Relative ages, durations, and the month/weekday names thegn draws SHALL render through a shared pure `thegn-core` formatter family backed by Fluent keys with CLDR plural categories, replacing the per-site English literals and duplicated helpers in chrome; the user-configured `[bars]` clock/date strftime strings SHALL keep their structure, with name-producing tokens (`%a`/`%A`/`%b`/`%B`) resolved from the locale name tables rather than chrono's English defaults; with only en-US embedded the layer's output MUST equal the current literals (no visual churn).

#### Scenario: Plural category applies

- **WHEN** a relative age of 1 minute and of 2 minutes render in a locale with distinct plural forms
- **THEN** each uses that locale's correct plural variant via the Fluent key

#### Scenario: en-US is byte-stable

- **WHEN** the scattered "N ago" sites are routed through the layer with only en-US embedded
- **THEN** the rendered strings are identical to the previous literals

#### Scenario: Date widget names localize without changing the format

- **WHEN** the masthead date widget renders its configured `%a %b %-d` under a locale with translated name tables
- **THEN** the weekday/month names come from the locale tables while the user's configured token structure and numerics are unchanged

#### Scenario: Calendar popup names follow the active catalog

- **WHEN** the calendar popup renders a month title, weekday header, or short
  date under `ja-JP`
- **THEN** month and weekday names come from the Japanese catalog while the
  `en-US` output remains byte-compatible with its previous English labels

### Requirement: RTL locales are withheld and RTL user data is neutralized

thegn SHALL NOT embed an RTL locale until it has a terminal-bidi rendering story (an RTL `[ui] language` value resolves with per-key fallback to en-US); bidi control characters (U+202A–U+202E, U+2066–U+2069, LRM/RLM) in user-supplied strings MUST be neutralized at the chrome compose edge so they cannot reorder or spoof thegn-drawn text, while pane content passes through untouched.

#### Scenario: RTL branch name cannot reorder chrome

- **WHEN** a branch named with embedded bidi override characters renders in the sidebar
- **THEN** the composed chrome cells contain no bidi control characters and adjacent labels keep their visual order

#### Scenario: Interpolated data is data

- **WHEN** a user string containing `{` and Fluent-like syntax is interpolated via `t!`
- **THEN** it renders literally with no expansion

### Requirement: Locale changes take effect on restart

The active locale SHALL resolve exactly once at startup; editing `[ui] language` in a running instance MUST NOT relocalize live chrome, and the documented behaviour (config comment, help) SHALL state that a restart applies it.

#### Scenario: Live edit does not switch

- **WHEN** `[ui] language` changes while thegn is running
- **THEN** chrome language is unchanged until the next start

### Requirement: Automatic locale follows POSIX message precedence

With `[ui] language = "auto"` the startup locale SHALL be taken from the first non-empty of `LC_ALL`, `LC_MESSAGES` and `LANG`, in that order, falling back to `en-US`. POSIX spellings (`ja_JP.UTF-8`, `ja_JP@calendar`) MUST be normalized to BCP-47 before parsing. An explicit `[ui] language` value, the e2e freeze and the pseudolocale hook take precedence over the environment.

#### Scenario: LC_MESSAGES overrides LANG

- **WHEN** `[ui] language` is `auto`, `LC_ALL` is unset, `LC_MESSAGES=ja_JP.UTF-8` and `LANG=en_US.UTF-8`
- **THEN** the active locale is `ja-JP`

#### Scenario: LC_ALL overrides LC_MESSAGES

- **WHEN** `[ui] language` is `auto`, `LC_ALL=de_DE.UTF-8` and `LC_MESSAGES=ja_JP.UTF-8`
- **THEN** the active locale is `de-DE`
