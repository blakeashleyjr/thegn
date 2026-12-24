# config Specification

## Purpose

Configuration is a layered, tolerant, schema-driven surface: the Rust structs are the schema, the example file documents every key, environment overrides follow one naming rule and are complete by construction, unknown keys are reported by strict validation, and the home-manager module is checked against the same schema — so the three representations of the config can never drift apart.

## Requirements

### Requirement: Configuration layers in a fixed order

Configuration SHALL be resolved from built-in defaults, then
`$XDG_CONFIG_HOME/thegn/config.toml` (or `--config`, which changes the path but
not the TOML parser), then the active named profile's overlay
`profiles/<name>/config.toml` (absent for the default profile), then
`THEGN_<SECTION>_<KEY>` environment value overrides, then `--set key=value`.
A `--set` value SHALL be coerced to the destination field's type: booleans and
numbers retain typed input for typed fields, while string fields (including
unset optional strings) retain unquoted numeric- or boolean-looking text as a
string. A rejected override SHALL leave the preceding configuration intact,
so a later valid override can still apply in tolerant loading.

A Unix `$XDG_CONFIG_HOME` override MUST be non-empty and begin with `/`; an
empty or relative value is ignored in favor of `$HOME/.config`.
A repository's selected `.thegn.*` overlay is a separate repo-scoped layer and
MAY carry `[sandbox]` (resolved through the trust clamp), `[keybinds]`,
`[notifications]`, `[issues]`, the `env` selector, and the metrics
detection/refusal table. A malformed trusted file or profile MUST refuse
admission; a malformed repo overlay remains trust-clamped according to its
own policy.

Repo-overlay keybinds SHALL be treated as untrusted. They MUST NOT bind
sensitive actions (including remote Git operations, merge queue operations,
quit, detach, key lock, pane synchronization, deletion, rollback, port
sharing, unpinning a pane, and every action that closes a pane, tab or
worktree or kills a session), and other repo keybinds MUST have a modified
first stroke or a leader first stroke followed by another stroke. Each ignored
binding SHALL produce a warning.

#### Scenario: Unsafe repo keybinds are ignored

- **WHEN** a repo overlay binds `git-push` to `Enter` or `detach` to `e`
- **THEN** neither binding is applied and the user receives an unsafe-keybind
  warning

#### Scenario: Safe repo keybind uses a modified chord

- **WHEN** a repo overlay binds a non-sensitive action to `Ctrl Alt j`
- **THEN** the binding is applied in that repo

#### Scenario: A repo keybind's first stroke is safe

- **WHEN** a repo overlay binds a non-sensitive action to `Enter Ctrl j`, `Space`, or `Leader`
- **THEN** the binding is ignored and the interactive host displays an unsafe-keybind warning

#### Scenario: Numeric-looking optional string override

- **WHEN** `default_folder` is unset and `--set default_folder=1.5` is supplied
- **THEN** admission accepts the value as the string `"1.5"`

#### Scenario: Rejected override does not poison tolerant loading

- **WHEN** tolerant loading receives `--set strip.ratio=1e100` followed by
  `--set base_branch=release`
- **THEN** it ignores the unrepresentable ratio override and applies
  `base_branch = "release"`

#### Scenario: Env beats file

- **WHEN** `config.toml` sets `base_branch = "main"` and `THEGN_BASE_BRANCH=develop` is set
- **THEN** the effective base branch is `develop`

#### Scenario: Invalid Unix config home falls back

- **WHEN** `XDG_CONFIG_HOME` is empty or relative on a Unix host
- **THEN** config files are resolved beneath `$HOME/.config`

#### Scenario: Profile overlay sits between file and env

- **WHEN** the shared `config.toml` sets `base_branch = "main"`, the active
  profile's overlay sets `base_branch = "trunk"`, and `THEGN_BASE_BRANCH` is
  unset
- **THEN** the effective base branch is `trunk`

### Requirement: The Rust structs are the schema

The `Config` struct tree SHALL derive `schemars::JsonSchema`; `thegn config schema`, strict validation, the MCP config resource and the test gates MUST consume that schema rather than a hand-maintained key list. Enumerated values MUST be declared with `config_enum!`, whose reserved marker and aliases are carried in the schema.

#### Scenario: A new enum is strict-checked by construction

- **WHEN** a `config_enum!` field is added to any config struct
- **THEN** `thegn config validate --strict` rejects an unknown value for it with no registration step

### Requirement: Trusted configuration admission fails closed

The process SHALL admit a trusted file or profile only when its TOML syntax,
schema, size limits and security-relevant semantics are valid. Refusals SHALL
identify the source and line when the input provides a location. A malformed
`[sandbox]` SHALL never be ignored or replaced by a looser default. A failed
reload SHALL retain the last admitted configuration for display and mark it
degraded so it cannot authorize new launches; a later valid reload may recover.
Byte and structure budgets SHALL be checked before TOML parsing. Final config
file symlinks SHALL be refused by startup, reload and health validation.
Diagnostics SHALL preserve source locations without echoing config values.
Admission SHALL apply every `--set` override before checking cross-field
semantics, so diagnostics name the override that leaves the final candidate
invalid rather than an earlier override that only creates a temporary invalid
state. Rejection details SHALL compose the base and selected profile layers
when attributing overrides and SHALL report environment budget refusals without
echoing values. A `--set` override with an empty key SHALL be refused as an
invalid CLI override rather than an oversized one, with a value-free
diagnostic. A transient profile read failure SHALL remain retryable and
MUST NOT be classified as an invalid profile.

The physical-line budget SHALL be inclusive: exactly 65,536 lines are
accepted, including when the final line is unterminated. A string with no
closing quote SHALL pass the pre-parse budget scan when all applicable
admission budgets are satisfied, so that it is refused as a located TOML
syntax error, not as a size limit. Whitespace-only
`autopilot.trigger_label` values SHALL be rejected in both global and profile
configuration. Calendar account capability grants SHALL be validated using the
calendar plugin capability parser; malformed grants SHALL be rejected with an
indexed, value-free diagnostic.
The tolerant display loader SHALL report an existing unreadable profile
overlay with its path and reason rather than silently treating the profile as
absent.

#### Scenario: Malformed sandbox policy

- **WHEN** a trusted config gives `[sandbox]` an unknown key or a value of the wrong type
- **THEN** admission fails with a located diagnostic and does not publish a candidate using sandbox defaults

#### Scenario: Invalid hot reload

- **WHEN** a running process reloads a malformed trusted config
- **THEN** the last good generation remains available for display, new launches are refused, and the process stays alive

#### Scenario: Invalid sandbox deny ref

- **WHEN** a trusted config contains an unsupported `sandbox.git.deny_refs` glob, such as an exact ref ending in `.`
- **THEN** admission fails at the source location instead of accepting a deny rule that can never match

#### Scenario: Dot-ending component before a wildcard

- **WHEN** a trusted config contains either `refs/heads/release./*` or `refs/heads/release./**` in `sandbox.git.deny_refs`
- **THEN** admission accepts the glob because it can match valid refs such as `refs/heads/release./candidate`

#### Scenario: Invalid overlay load limit

- **WHEN** a `[profiles.<name>.sandbox.limits]` or `[env.<name>.sandbox.limits]` overlay sets `max_load` to a negative or non-finite value
- **THEN** validation reports an error naming that layer (for example `env.ci.sandbox.limits.max_load`), as it does for the global `[sandbox.limits]`, instead of letting the applied overlay silently disable the load gate

#### Scenario: Sandbox ref policy on a case-insensitive git dir

- **WHEN** the repository has `core.ignorecase = true` and a sandbox ref differs from the merge target, the default branch or a `sandbox.git.deny_refs` glob only in ASCII case (for example `refs/heads/MAIN` against `main`, or a `TG/x` lane against target `tg/main`)
- **THEN** pull-back, push-lane and the commit-only carve-out treat it as the protected ref, because the loose ref is the same file

#### Scenario: Malformed sandbox lane branch is refused

- **WHEN** a linked-worktree lane branch contains a component git itself refuses, such as `./x`, `refs/heads/tg/./x`, or a component ending in `.lock`
- **THEN** the mount planner refuses it as a malformed lane branch and the launch falls back to a read-only shared `.git` instead of widening the writable ref carve-out to all of `refs/heads/`; the documented `mode = "full"` structural fallback for a main checkout, detached HEAD or top-level branch is unchanged

#### Scenario: Final config symlink

- **WHEN** a config source is a final symlink, even when its target is an ordinary file
- **THEN** startup, reload and health validation report a source refusal without following the link

#### Scenario: Override attribution follows the composed layers

- **WHEN** a map-keyed `--set` targets an entry declared in the base or profile
  layer and another setting ultimately causes admission to refuse
- **THEN** the diagnostic identifies the failing source or override and does
  not call the valid map-keyed override invalid because the entry is absent
  from built-in defaults

#### Scenario: Temporary semantic errors do not stop override replay

- **WHEN** an early `--set` temporarily conflicts with a later override and a
  subsequent override is invalid
- **THEN** the diagnostic names the invalid override after all assignments
  have been applied

#### Scenario: Environment budget refusal is identified

- **WHEN** a captured `THEGN_*` value exceeds an admission size limit
- **THEN** the refusal detail identifies the environment size limit without
  including the variable's value

#### Scenario: Transient profile read failure remains retryable

- **WHEN** reading the selected profile overlay fails transiently
- **THEN** admission reports a retryable I/O failure rather than `ProfileInvalid`

### Requirement: Runtime configuration warnings omit supplied values

An environment or `--set` value that fails to parse SHALL be reported with a
warning built only from the key and the expected value kind, recorded through
the typed supplied-value signal rather than detected from warning prose. A
selected repo overlay that fails to parse SHALL be warned about with its path,
the line and column when the parser provides them, and a fixed error class
(syntax or schema); the parser's message and rendered source snippet MUST NOT
appear in the warning. Repo-overlay validation diagnostics and the public
repo-overlay parse-error result SHALL likewise carry only a fixed error class
and optional line/column, never parser messages or source snippets.

#### Scenario: Malformed repo overlay holds a token

- **WHEN** a repository's `.thegn.toml` contains a malformed line holding an unquoted token
- **THEN** the runtime warning names the file, line and column and does not contain the token

#### Scenario: Validation and parse-error results omit a malformed token

- **WHEN** `validate_repo_overlay` or `repo_overlay_parse_error` inspects a
  malformed `.thegn.toml` holding an unquoted token
- **THEN** the diagnostic carries the line and column and does not contain the
  token

#### Scenario: Invalid environment value

- **WHEN** `THEGN_SKILLS_ENABLED` holds a value that is not a boolean
- **THEN** the warning reads `THEGN_SKILLS_ENABLED: invalid boolean value (ignored)` and does not contain the value

### Requirement: Every key is documented

`config/config.toml.example` SHALL document every section and key the schema defines (wildcard segments for map tables, array-of-tables for `Vec<struct>`), MUST parse as a `Config`, MUST validate clean, and is the source of the runtime-generated config-reference help page.

#### Scenario: Undocumented key fails the build

- **WHEN** a field is added to a config struct without a `# key = …` line in the example
- **THEN** the example-coverage test fails naming the section and key

### Requirement: Environment overrides are complete and exercised

Every config key that the default configuration can address SHALL either be settable as `THEGN__<SECTION>__<KEY>` through the generic environment layer or be covered by its deny list, `GENERIC_DENY` in `thegn-core`'s `env_contract`. The hand-written `THEGN_<SECTION>_<KEY>` lines in `Config::env_overlay` are frozen compatibility names: the set MUST NOT grow, and each one MUST be exercised by the env coverage unit test.

#### Scenario: New key that is neither settable nor denied

- **WHEN** a key that is unset by default is added without listing it as settable or denied
- **THEN** `env_overlay_coverage` fails naming the key

#### Scenario: New hand-written override

- **WHEN** a `THEGN_<SECTION>_<KEY>` line is added to `env_overlay`
- **THEN** the coverage test fails and points to `THEGN__SECTION__KEY`

#### Scenario: Worktree auto-suspend can be configured or disabled

- **WHEN** `[worktree] auto_suspend_secs = 420` is set, or
  `THEGN_WORKTREE_AUTO_SUSPEND_SECS=0` is supplied
- **THEN** the effective value is respectively `420` or `0`

### Requirement: Idle worktrees suspend reversibly

An opened worktree SHALL become eligible for automatic suspension after
`worktree.auto_suspend_secs` seconds without input, pane output, or visibility.
The setting SHALL default to `300`; a value of `0` SHALL disable automatic
suspension. A worktree that is visible, has foreground work or an agent
session, has unread output or attention, or has a pending launch MUST NOT be
suspended. Suspension SHALL preserve the live shell state through the
reversible worktree suspend path, and selecting a suspended worktree SHALL
resume that state.

#### Scenario: Default idle deadline suspends an eligible worktree

- **WHEN** an opened worktree has had no input or pane output for 300 seconds,
  is not visible, and has no exclusion condition
- **THEN** its live shell is suspended reversibly

#### Scenario: Activity resets the idle deadline

- **WHEN** input, pane output, or visibility occurs in an opened worktree
- **THEN** its idle deadline restarts from that activity

#### Scenario: Busy or attended worktrees remain active

- **WHEN** an opened worktree has foreground work, an agent session, unread
  output, attention, a pending launch, or is visible
- **THEN** automatic suspension is deferred

#### Scenario: Selecting a suspended worktree resumes its shell

- **WHEN** the user selects a worktree suspended by the idle policy
- **THEN** the preserved live shell state resumes

### Requirement: Unknown keys are reported by strict validation

`thegn config validate` SHALL strict-check every configuration layer it can
locate — the main file, the active profile overlay, and (when run inside a
repository or given `--repo <path>`) the repo `.thegn.*` overlay in whichever
of its supported formats it is written — reporting every genuine key absent
from that layer's schema as `path: unknown key`, with a nearest-key hint when
one is within two edits. A marker appearing inside an enum or other value
diagnostic MUST NOT change that diagnostic's classification. Type failures
MUST name the dotted key and expected/actual type. Every problem MUST be
prefixed with the file that carries it. Map-valued tables accept any name;
legacy sections the loader already warns about are not double-reported; an
absent layer is skipped without comment. The exit code MUST be non-zero when
any layer has a problem. Syntax diagnostics MUST identify their source
format. Lenient load MUST keep dropping unknown keys with at most a warning,
but a failure to deserialize the remaining configuration MUST still be
reported as an error. The declared `metrics` serde aliases SHALL be accepted
in trusted layers and compose as their canonical fields. Non-finite display
floats in trusted layers SHALL be retained with warnings, while non-finite
duration values and literal null for required numeric fields SHALL be
rejected. Validation findings and per-layer success status lines SHALL be
rendered single-line with terminal controls and line breaks neutralized,
including untrusted repository paths and repo-derived diagnostic fields.

#### Scenario: Typo'd key

- **WHEN** `[sandbox] enabeld = true` is validated in the main file
- **THEN** the report says `sandbox.enabeld: unknown key (did you mean `enabled`?)`

#### Scenario: Typo'd key in a repo overlay

- **WHEN** `thegn config validate` runs inside a repo whose `.thegn.toml`
  contains `[sandbox] enabeld = true`
- **THEN** the report names the `.thegn.toml` path alongside
  `sandbox.enabeld: unknown key` and the command exits non-zero

#### Scenario: Repo overlay diagnostics preserve structured paths

- **WHEN** `validate_repo_overlay` checks a document with the unknown quoted
  key `"odd: key"` or a document-level type error from a root array
- **THEN** the quoted key's diagnostic has `path = "odd: key"`, while the
  document-level diagnostic has an empty `path` and retains its full message

#### Scenario: Profile overlay is covered

- **WHEN** the active profile's `config.toml` overlay contains an unknown key
- **THEN** `thegn config validate` reports it prefixed with the overlay's path

#### Scenario: Type error names key and file

- **WHEN** the main file contains `[sandbox] enabled = "false"`
- **THEN** the report names the main file and `sandbox.enabled`, including the
  expected and actual types, and the command exits non-zero

#### Scenario: Ignorable unknown key does not hide a load rejection

- **WHEN** a leniently admitted config contains an ignorable unknown top-level
  key and `[stats] battery_warn = 256`
- **THEN** validation warns about the unknown key and reports the deserialization
  failure as an error

#### Scenario: Metrics aliases compose in trusted layers

- **WHEN** the base file uses `metrics.interval-secs` and
  `metrics.max-body-bytes` and the selected profile uses `metrics.timeout-ms`
- **THEN** admission applies their values to the canonical metrics fields
  without treating a serialized default and alias as duplicate fields

#### Scenario: Non-finite display floats are retained with warnings

- **WHEN** trusted layers set `media.volume_step` or an entry in
  `stats.refresh_rates` to a non-finite float
- **THEN** admission retains the effective value and reports a warning for
  that display setting
- **AND** a valid `--set` override of an unrelated or sibling key is admitted
  while the retained value stays in place
- **AND** a `--set` override that assigns that display key explicitly replaces
  the retained value
- **AND** a non-finite duration remains an admission error

#### Scenario: Literal null is invalid for required numeric fields

- **WHEN** a JSON or YAML repo overlay sets
  `notifications.sound.volume` to `null`
- **THEN** validation reports a numeric type error for that field

#### Scenario: Repo text cannot forge validation output

- **WHEN** a repo `.thegn.toml` has a malformed mount containing a newline and
  escape sequence, or a config path contains terminal controls
- **THEN** every rendered finding and per-layer status line stays on one line
  with no terminal-sensitive character, and no forged line appears

### Requirement: The home-manager module derives from the schema

`nix/hm-module.nix` SHALL render only keys that exist in the `Config` schema. For every family covered by the Home Manager disposition check, each public schema key SHALL be rendered or have a tested omission rationale. Notification rules and named modes SHALL be exposed with nullable defaults so the binary retains default ownership. Rule sound overrides, `notifications.sound.command`, `notifications.sound.per_priority` and push sinks SHALL remain omitted while they can carry executable commands or credentials into the Nix store. Rule routes SHALL accept only local channels (`inbox`, `desktop`, `toast`, `sound`), including an empty list to disable delivery. Home Manager enum values and numeric ranges SHALL match their Rust destination fields. The exposed notification rule and mode containers and their string values SHALL respect the corresponding TOML admission budgets.

#### Scenario: Stale option

- **WHEN** the module renders a key the schema no longer has
- **THEN** `hm_module_drift` fails naming the key

#### Scenario: Notification rules and modes retain their configured shape

- **WHEN** a Home Manager configuration declares ordered notification rules and named modes
- **THEN** generated TOML preserves the complete configured rule and mode structures, including order, empty values and modes without labels
- **AND** `thegn config validate` accepts the generated file

#### Scenario: Unsafe notification values are refused

- **WHEN** a Home Manager rule declares a sound override or a push route
- **THEN** Home Manager evaluation rejects the declaration

#### Scenario: Notification admission limits

- **WHEN** a Home Manager notification rule list, mode map or exposed string exceeds the Rust admission budget
- **THEN** Home Manager evaluation rejects the declaration before writing the TOML file

### Requirement: Config command diagnostics carry source context

`thegn config get` and `thegn config set` SHALL include the effective config
path when reporting an unknown key, parse failure, or validation failure.
`config get --json` MUST continue to return the effective value with its real
type, and `config set` MUST retain its atomic rollback behavior. `config set`
refusals MUST NOT echo the proposed value or TOML parser source snippets: they
name the key and config path, so composite values and existing malformed
credentials are never disclosed, and the file is left unchanged.

#### Scenario: Set failure identifies file

- **WHEN** `thegn config set sandbox.enabled not-a-bool` would make the config
  invalid
- **THEN** the error names `sandbox.enabled` and the config file path, and the
  invalid value is not written

#### Scenario: Refusal hides a credential inside a composite value

- **WHEN** `thegn config set calendar.accounts` is refused a composite table
  containing a signed URL and a wrong-typed field
- **THEN** the error names `calendar.accounts` and the config path without the
  signed URL or proposed value, and the file is unchanged

#### Scenario: Refusal hides an existing malformed credential

- **WHEN** the config already holds a wrong-typed credential field and an
  unrelated key is set
- **THEN** the refusal names the edited key and config path without quoting
  the existing parsing snippet or credential, and the file is unchanged

#### Scenario: Digit-only value for a string key stays a string

- **WHEN** `thegn config set weather.location 02134` targets a string-typed key
- **THEN** the file holds `location = "02134"` (leading zero kept, not the
  integer `2134`); the writer chooses the value's TOML type from the target
  field's schema, so a leading-zero value for an integer-typed key such as
  `window_margin` remains an integer. An inferred bool/integer/float that the
  schema rejects where the literal string fits is written as a string, even if
  another field in the existing document has a deserialization error.

### Requirement: In-app config edits preserve inline table content

The in-app config writer SHALL edit inline tables in place when applying
dotted updates, preserving untouched sibling settings and comments. Removing a
dotted key SHALL leave valid TOML, including when it removes the final dotted
entry from an inline table with a trailing comma. This removal is provided by
the in-app writer; `thegn config` has no `unset` action.

#### Scenario: Dotted update preserves inline siblings and comments

- **WHEN** the writer updates `env.dev.placement` in
  `env = { dev = { placement = "provider", provider = "fly" }, selected = "other" } # keep local for offline work`
- **THEN** the new placement is written while `provider`, `selected`, and the
  trailing comment remain

#### Scenario: Removing the final dotted inline key leaves valid TOML

- **WHEN** the in-app writer removes `sandbox.vpn.provider` from
  `sandbox = { vpn.provider = "tailscale", }`
- **THEN** the setting is removed and the resulting file parses as valid TOML

#### Scenario: Map keys containing separators keep their location

- **WHEN** strict validation reports a key under a map table whose name contains
  `.`, `[`, `]`, `:`, a quote or a backslash (for example `[env."a.b"]`)
- **THEN** the diagnostic renders that name as a quoted TOML key
  (`env."a.b".hots`) and still carries its `(line N, column M)` location

### Requirement: One configuration format per trust tier

The trusted layers (main file, profile overlay) SHALL be TOML only. The
repo-root overlay SHALL be read from `.thegn.toml`, `.thegn.yaml`,
`.thegn.yml`, or `.thegn.json`. Exactly one readable regular candidate may be
loaded; symlinks, special files, and other unreadable candidates are reported
as unreadable. When more than one `.thegn.*` candidate exists in a repo root,
the load MUST refuse all of them and report the candidate paths without
echoing file contents, and queue agent admission MUST refuse to proceed. A
candidate over the source size limit is unreadable, and existing unreadable
candidates MUST remain visible to config validation and health reporting.

#### Scenario: Multiple repo overlay formats are refused

- **WHEN** a repo root contains both `.thegn.toml` and `.thegn.yaml`
- **THEN** neither file is applied and the diagnostic names both paths

#### Scenario: An ambiguous or malformed repo overlay halts with the overlay repair

- **WHEN** a repo root contains both `.thegn.toml` and `.thegn.yaml`, or its
  only overlay fails to parse while selecting a non-local env, and pane
  admission halts
- **THEN** the halt modal names the repo overlay repair instead of an env
  token, provider account, missing env, or container runtime remedy
- **AND** the ambiguous-overlay conflict is unconditional and its modal omits
  failover advice and the run-on-host choice, while the malformed-overlay halt
  offers the run-on-host choice only under `failover = "ask"` and otherwise
  advises setting `failover = "ask"`
- **AND** user-controlled overlay path words do not change the halt
  classification or remedy

#### Scenario: An oversized overlay is skipped and reported

- **WHEN** a repo root contains only an oversized `.thegn.toml`
- **THEN** no repo overlay is applied
- **AND** config health reports the oversized `.thegn.toml` path as unreadable

#### Scenario: YAML is not read at the trusted layers

- **WHEN** `$XDG_CONFIG_HOME/thegn/` contains a `config.yaml` and no
  `config.toml`
- **THEN** the load proceeds on defaults exactly as if no config file existed

### Requirement: Doctor reports configuration health

`thegn doctor` SHALL report the loaded config file's path and its
strict-validation problem count, plus the active profile and repo overlay
paths and counts when present, in both the text report and the JSON document,
pointing at `thegn config validate` for the detail. Doctor MUST NOT duplicate
the validation logic — it consumes the same collector and core validators the
`config validate` verb uses.

#### Scenario: A broken key surfaces in doctor

- **WHEN** the config file carries two strict-validation problems and
  `thegn doctor` runs
- **THEN** the report includes the config path with a problem count of 2 and
  names `thegn config validate` as the follow-up

#### Scenario: Doctor includes an active profile

- **WHEN** an active profile has a readable `profiles/<name>/config.toml`
- **THEN** doctor reports that profile path and its strict-validation problem
  count alongside the main configuration health

### Requirement: The pipeline stage chart is declarative, validated configuration

Configuration SHALL carry an optional multi-stage agent pipeline as an ordered
list of stages, each declaring a name, the agent that runs it, a prompt
template, a concurrency budget, an advisory timeout, an optional next stage, and
what to do when a stage worker blocks. The table SHALL default to empty, and an
absent table MUST behave exactly as an empty one.

The chart is **structure, not judgment**: thegn SHALL validate it and MAY
display it, and **no thegn code path may advance the next stage, enforce the
concurrency budget, or fire the timeout** — those fields are read by a
supervising agent, which resolves the whole table as one machine-readable
document. Removing the table MUST NOT change any behaviour other than what is
validated and displayed.

#### Scenario: An absent chart is inert

- **WHEN** a config file declares no pipeline stages
- **THEN** it validates clean, emits no warning, and every surface behaves as
  before

#### Scenario: The chart resolves as one document

- **WHEN** `thegn config get pipeline --json` runs against a configured chart
- **THEN** it emits the stage list as structured JSON — each stage's name,
  agent, prompt, concurrency, timeout, next and blocked-handling — including the
  defaults for keys the file omitted

### Requirement: A stage chart is strictly validated

Strict validation SHALL reject a chart that cannot be executed, reporting each
problem against the offending stage's index and name so the message points at a
line in the file. A stage MUST have a non-empty, unique name; MUST name an agent
that resolves either to a configured agent/tool entry or to a known coding-agent
harness id, on the same terms the agent-launch path accepts; MUST declare a
concurrency of at least one; and MUST NOT declare a next stage that names no
configured stage or that closes a cycle. Each cycle SHALL be reported once
rather than once per member.

A stage that no other stage's next edge reaches, and that is not the first
stage, SHALL raise a soft warning on the config-warning channel rather than an
error — it is reachable by explicit dispatch.

#### Scenario: An agent that names nothing launchable

- **WHEN** a stage's agent is a shell command line rather than a configured
  agent/tool name or a known harness id
- **THEN** validation fails naming that stage's index, name and the offending
  value

#### Scenario: A concurrency budget of zero

- **WHEN** a stage declares a concurrency of `0`
- **THEN** validation fails, because a stage that can never run is a typo rather
  than a way to disable one

#### Scenario: A cycle in the next edges

- **WHEN** three stages form a loop through their next edges
- **THEN** validation reports exactly one cycle error, naming the path, from the
  earliest-declared member

#### Scenario: An unreachable stage

- **WHEN** a stage is neither the first stage nor named by any other stage's next
  edge
- **THEN** the config load warns about it and nothing is blocked

### Requirement: Stage prompt templates are checked against a fixed variable set

Every stage's prompt template SHALL be checked at validation time against the
variables a stage worker's prompt may reference: everything an issue worker's
prompt may reference, plus the stage's own name, the artifact it writes, and the
artifact its parent stage wrote. An unknown placeholder MUST be a validation
error rather than an empty expansion at dispatch time.

thegn SHALL NOT render a stage prompt itself — the variable set exists to
validate the template, and substitution is the supervising agent's job.

#### Scenario: A typo in a stage prompt

- **WHEN** a stage's prompt references a placeholder that is not in the stage
  variable set
- **THEN** validation fails naming that stage's prompt key and the unknown
  placeholder

#### Scenario: Issue vocabulary stays valid for a stage

- **WHEN** a stage's prompt references the variables an issue worker's prompt
  uses
- **THEN** validation accepts them, because the stage variable set is a superset

### Requirement: Project spellings are canonical with bounded compatibility

Configuration SHALL document and emit `projects_dir`, `[project.<slug>]`,
`confirm_delete_project`, and `sidebar_project_sort` as canonical spellings.
Their workspace-named predecessors SHALL remain accepted with deprecation
warnings for three stable releases under a named removal policy. When both
forms are present, the canonical value MUST win and validation MUST identify
both locations. `THEGN_PROJECTS_DIR` and its legacy environment alias SHALL
follow the same rule. Home Manager SHALL expose a canonical project option and
retain a deprecated compatibility option during the window.

#### Scenario: Legacy config remains loadable

- **WHEN** a user loads a workspace-spelled key during the compatibility window
- **THEN** it retains its old behavior and a diagnostic names the canonical
  replacement and removal policy

#### Scenario: Canonical form wins a duplicate

- **WHEN** both `projects_dir` and `workspaces_dir` are set
- **THEN** `projects_dir` takes effect and validation reports both spellings

#### Scenario: Per-project diagnostics name the canonical table

- **WHEN** validation reports a semantic error inside a per-project table, such
  as `[project.<slug>.autopilot]` or a `[project.<slug>.merge_queue]` template
- **THEN** the diagnostic names `project.<slug>.…`, whether the user wrote the
  canonical or the legacy `[workspace.<slug>]` spelling

### Requirement: Provider and machine config terms remain distinct

Tracker-owned `workspace_id`, `workspace_slug`, and `project_id` fields and
internal/storage schema terms MUST NOT be rewritten by project-vocabulary
normalization.

#### Scenario: Tracker workspace id is configured

- **WHEN** a tracker account sets `workspace_id`
- **THEN** it parses unchanged and receives no thegn project-alias diagnostic

### Requirement: Numeric duration policy has unit-aware supported bounds

Configuration schema and strict validation SHALL share supported maxima for
numeric durations: 31 days for periodic cadences and ten 365-day years for other
durations, expressed in each field's documented unit. Existing feature-specific
floors and zero/None disable or inheritance semantics SHALL remain intact.
Epoch timestamps MUST NOT be interpreted as durations.

#### Scenario: An explicit duration override exceeds its supported range

- **WHEN** a CLI, environment, profile, or authored config change introduces an out-of-range duration
- **THEN** its explicit layer or write is rejected before publication
- **AND** an existing config file retains its prior bytes on write rejection

#### Scenario: A permissive base file contains an invalid duration and security policy

- **WHEN** the base file successfully parses but one duration is outside its supported range
- **THEN** the runtime retains the parsed security settings and diagnoses the duration
- **AND** safe consumer conversion or destructive-policy quarantine handles that value without whole-file default fallback

### Requirement: Zero SSH ControlPersist does not disable expiry

A `remote.control_persist_secs` value of `0` SHALL resolve to an SSH
`ControlPersist` lifetime of one second rather than indefinite persistence.
Nonzero values SHALL pass through unchanged. The user-facing field description
and `config/config.toml.example` SHALL document the clamp.

#### Scenario: Zero idle ControlMaster lifetime is clamped

- **WHEN** `remote.control_persist_secs` is `0`
- **THEN** the resolved SSH tuning uses a one-second `ControlPersist` lifetime

### Requirement: Shared refresh cadence conversion cannot corrupt unrelated schedules

Every enabled periodic cadence SHALL resolve through a checked, nonzero slot
conversion without intermediate overflow. Nonintegral slot boundaries SHALL
round up. Disabled schedules SHALL remain explicit and MUST NOT use zero as a
modulo divisor. A shared ticker panic SHALL emit a worker-failure error and an
existing terminal wake without introducing idle polling.

#### Scenario: Adversarial cadence bypasses strict validation

- **WHEN** programmatic input supplies a cadence of 2^61 seconds or u64::MAX
- **THEN** runtime conversion produces a bounded nonzero schedule with identical debug and release semantics
- **AND** unrelated periodic schedules retain their own due decisions

#### Scenario: The shared refresh worker unwinds

- **WHEN** the worker panics
- **THEN** it publishes one explicit failure diagnostic and pulses the existing waker
- **AND** ordinary worker shutdown emits neither a failure diagnostic nor an extra wake

#### Scenario: The running worker receives hostile enabled cadences

- **WHEN** the production thread is started with each cadence family set to 2^61 or u64::MAX through normal config projections
- **THEN** later Model, Pr, HostHeal, and MainRefMoved requests still arrive through its output channel
- **AND** disabled optional schedules emit no requests
- **AND** the integration fixture retains, closes, and joins its worker using bounded clock permits and completion receipts

### Requirement: Background release and usage requests stay on their documented origins

The background release lookup SHALL use only the documented GitHub release
origin, and the AI usage gauge SHALL use only the documented Anthropic and
Google quota origins. These clients MUST NOT follow redirects to another
origin. The release request MUST remain disabled by `[update] check = false`;
usage requests MUST remain disabled by `[usage] allow_network = false` or
`[usage] enabled = false`.

#### Scenario: A provider redirects outside the inventory

- **WHEN** the release or usage origin responds with a redirect to an unlisted
  origin
- **THEN** the client returns the redirect response as unavailable and makes
  no request to the redirect target

#### Scenario: Usage network consent is off

- **WHEN** `[usage] allow_network = false` or `[usage] enabled = false`
- **THEN** no usage-provider request is made

### Requirement: Static CLI output bypasses configured startup

The host SHALL classify parsed commands by borrowed exhaustive intent before startup migration and profile reroot. Config path/schema, API list/coverage/schema, and shell completion registration SHALL print through their existing static sources without loading or installing effective configuration, opening a controller, or creating startup state. All other commands SHALL retain their existing configured route in this change.

#### Scenario: Unread configuration does not block static output

- **WHEN** an existing static command is invoked with a missing, malformed or unread FIFO config path and invalid config override text
- **THEN** it exits successfully and prints its existing output without evaluating that configuration

#### Scenario: Migration and profile canaries survive static output

- **WHEN** private legacy config/state roots exist and a named profile is selected by flag or environment
- **THEN** static output leaves those roots and bytes unchanged and creates no profile, database, log or migration marker

#### Scenario: Output compatibility survives early dispatch

- **WHEN** config path uses an explicit relative path, completions use the tg executable alias, or stdout closes early
- **THEN** paths retain their spelling, registrations target the invoked alias, and closed stdout remains a successful best-effort output

#### Scenario: Configured siblings do not gain static authority

- **WHEN** config get, API call, automation test, Open with no-launch, Integrate with dry-run, Setup or no command is classified
- **THEN** it does not take the static return and existing configured behavior is preserved

### Requirement: Configuration reload preserves observed connectivity

Installing network configuration SHALL preserve connectivity evidence and
recovery history. Changed thresholds SHALL apply without manufacturing network
success or failure. The state visible to hot readers SHALL match the observed
state machine after a policy installation.

#### Scenario: Reload while offline

- **WHEN** the application is offline and identical configuration is reloaded
- **THEN** normal network refreshes remain paused and the scheduled recovery
  probe remains available at its configured cadence

#### Scenario: Reload during a failure streak

- **WHEN** configuration is reloaded after failures below the offline threshold
- **THEN** the accumulated failures remain evidence for the next network result

### Requirement: Runtime diagnostics remain useful across reloads

The application SHALL bound memory used to suppress identical runtime config
warnings. Suppression SHALL distinguish actual diagnostic content and source
identity/content, allowing changed actionable diagnostics to appear. Strict
validation SHALL continue reporting the complete diagnostic set. Config log
reconciliation SHALL preserve default third-party warning suppression and SHALL
NOT override explicit user logging directives.

A CLI invocation SHALL NOT print static post-load config warnings (preset and
pipeline-edge warnings, retired top-level sections such as `[observe]`); they
SHALL be logged at debug level only, and no state is written to emit or
suppress them. `thegn config validate` (also spelled `thegn config doctor`)
SHALL list each of them with the file that supplies it, every time, until it is
fixed, and SHALL list every refused trusted `[project.*]` overlay for the
current repository and for each checkout the queues recorded as refused.

The interactive host SHALL identify a refused trusted `[project.*]` overlay
once, by the checkout and the refusal text, however many queues report it: the
PR queue and the merge queue SHALL produce identical text, SHALL toast it at
most once per session even after the toast expires, and SHALL keep one unread
inbox row carrying the full text and the fix until the overlay resolves cleanly.
A configuration reload that leaves the diagnostic in place SHALL NOT re-arm it;
a fixed overlay SHALL resolve its inbox row, and a reintroduced one SHALL file
a fresh row.

#### Scenario: Unchanged legacy configuration is loaded repeatedly

- **WHEN** background hydration reloads an unchanged source with legacy keys
- **THEN** repeated warnings from that source are suppressed while retained in
  the bounded recent-diagnostic cache

#### Scenario: Configuration introduces a different warning

- **WHEN** the source content or actionable diagnostic changes
- **THEN** the new warning is emitted rather than hidden by an earlier warning

#### Scenario: A static CLI warning does not repeat

- **WHEN** a config file carries an unreachable pipeline stage or an `[observe]`
  section and ten CLI commands run
- **THEN** none of them prints the warning, and `thegn config doctor` lists it
  with the file that supplies it on every run

#### Scenario: A refused overlay is reported once across both queues

- **WHEN** a trusted `[project.<key>]` block without `repo_path` is refused and
  the PR queue and merge queue recompute the refusal across ten passes
- **THEN** both queues report identical text, there is at most one toast and one
  unread inbox row, and `thegn config doctor` lists the refusal with its fix
  from any directory

#### Scenario: Log level reconciles without an explicit environment filter

- **WHEN** the configured file sink changes its level during startup
- **THEN** application records follow that level and the default suppression of
  third-party warnings remains active

### Requirement: Host augmentation preserves effective definition precedence

When augmenting configuration with captured persisted host definitions, the
system SHALL retain a same-name declarative host and SHALL synthesize a missing
selectable environment from that effective winning host. Both placement and SSH
settings SHALL come from the same winner. An explicitly configured environment
SHALL remain unchanged by augmentation.

#### Scenario: Declarative local host shadows persisted SSH

- **WHEN** a declared local host and a persisted SSH host have the same name
- **THEN** the synthesized environment SHALL resolve locally and SHALL NOT inherit the persisted SSH destination

#### Scenario: Declarative SSH host shadows another persisted reach

- **WHEN** a declared SSH host shadows a same-name persisted host
- **THEN** its synthesized environment SHALL resolve with the declared destination, port, transport, forwarding and connection settings

#### Scenario: Winning reach has no pane transport

- **WHEN** the effective host reach is Iroh or cloud
- **THEN** augmentation SHALL NOT synthesize an SSH or local pane environment from a losing persisted definition
- **AND** selecting that absent environment SHALL retain the resolver's existing unresolved-selection diagnostic

#### Scenario: Explicit environment takes precedence

- **WHEN** an environment already exists for the augmented host name
- **THEN** augmentation SHALL preserve that environment and its existing resolution semantics

#### Scenario: Unshadowed persisted host

- **WHEN** no declarative host or explicit environment shadows a captured persisted host
- **THEN** supported SSH/local pane environments SHALL use that persisted definition's placement and connection settings
- **AND** Iroh/cloud definitions SHALL retain their existing absence of synthesized pane environments

### Requirement: Strict persisted host-definition capture

The core HostStore SHALL offer a distinct bounded host-definition capture
operation on an already-authorized connection. It MUST validate supported schema
version, ordinary main table shape and raw rows in one read transaction and MUST
refuse malformed or excessive source rather than return partial successful data.
Its result MUST NOT represent launch permission, runtime containment or freshness
after the capture. Existing display readers SHALL preserve their compatibility.

#### Scenario: Malformed persisted definition

- **WHEN** a config-bearing row has invalid JSON, duplicate keys, unknown fields,
  invalid enum values, wrong SQL types, invalid UTF-8 or invalid/duplicate names
- **THEN** strict capture returns a bounded typed error without source contents
- **AND** the row is not silently omitted or coerced into a valid default host

#### Scenario: Malformed definition shadowed by declarative configuration

- **WHEN** a malformed persisted definition has the same name as a valid declarative Local host
- **THEN** actual checked-store capture still returns the typed source error for invalid JSON, enum spelling or unknown fields
- **AND** it does not yield a successful snapshot or modify the declarative configuration or persisted row
- **AND** this source refusal does not represent a completed final-composition or launch-admission boundary

#### Scenario: Concurrent writer

- **WHEN** another connection updates schema version or host definitions after
  the capture transaction's first schema read
- **THEN** the capture retains one coherent version/schema/data snapshot
- **AND** a later capture independently rechecks version and source

#### Scenario: Resource bounds and nullable inventory

- **WHEN** host inventory or raw definitions exceed fixed count/byte/schema/JSON bounds
- **THEN** capture refuses explicitly without truncating the source
- **AND** NULL definitions count as inventory but do not become user host definitions

#### Scenario: Caller transaction and connection policy

- **WHEN** the connection already has an active transaction
- **THEN** strict capture refuses without committing or rolling back caller state
- **AND** capture never opens/migrates a DB or changes connection-wide policy

### Requirement: Checked host composition before returning configuration data

The core SHALL offer an additive checked operation over caller-owned layered
Config and a strict HostDefinitionsSnapshot, plus a HostStore capture wrapper.
The wrapper MUST capture all source rows before composition. Composition MUST
use the existing effective winning-host merger and validate the admitted final
configuration with the existing project schema and semantic rules before
returning immutable configuration data. Legacy loaders SHALL remain unchanged.

#### Scenario: Effective winner and explicit environment

- **WHEN** valid persisted SSH shares a name with declarative Local or SSH
- **THEN** the final host and synthesized environment use the declarative winner
- **AND** an explicitly configured environment is preserved in full
- **AND** actual environment resolution retains the existing effective placement

#### Scenario: Invalid source or final configuration

- **WHEN** source capture fails, including a malformed shadowed row, or final schema/semantic validation fails
- **THEN** the operation returns a fixed typed error and no HostComposedConfig
- **AND** returned errors and successful result Debug expose no config contents
- **AND** no provider, config loader, migration or secret resolution is invoked

#### Scenario: Bounded structural and effective-profile work

- **WHEN** pre/post composition exceeds the checked byte, structural, stage, profile, rule or effective-profile work limits
- **THEN** it returns Bounds before semantic validation or effective profile cloning
- **AND** each nonempty profile charges the original base clone even when replacing its rules
- **AND** inclusive at-limit positive fixtures retain valid existing behavior

#### Scenario: Existing semantic compatibility

- **WHEN** undefined host references, disabled subsystems or non-pane reaches are otherwise accepted by existing validation
- **THEN** checked composition retains those existing semantics without inventing stricter global rules
- **AND** legacy validation keeps all diagnostic messages in their original order
- **AND** checked validation stops after its first failed batch before cloning later profiles

#### Scenario: Scope of successful data

- **WHEN** checked composition succeeds
- **THEN** its result represents existing final configuration validity only
- **AND** first schema initialization may construct environment-derived defaults for metadata without installing them into the supplied Config
- **AND** launch adapter, freshness, opening policy and runtime containment remain separate obligations

### Requirement: Standalone host capture SHALL distinguish source absence from refusal

An internal capture operation SHALL return absence only for a genuinely missing
path component observed and reverified within its supported namespace, with no
orphaned sidecar beside a missing base. Existing unreadable,
unsupported, malformed or incompatible state SHALL produce a typed refusal,
never a successful empty registry. It SHALL NOT initialize or migrate state.

#### Scenario: Missing private state file

- **WHEN** inspection reaches a missing component in an otherwise supported namespace
- **THEN** capture reports absence without creating a file or parent directory.

#### Scenario: Absence changes before publication

- **WHEN** a retained ancestor changes or the first missing component is created before final verification
- **THEN** capture refuses the changed observation without reading SQL or publishing absence.

#### Scenario: Sidecar without a base

- **WHEN** the base is missing but an adjacent WAL, SHM or journal object exists at verification
- **THEN** capture returns a typed refusal without creating a base or deleting the orphan.

#### Scenario: Unreadable source

- **WHEN** a supported existing parent cannot be searched or its database cannot be read
- **THEN** capture returns a typed inspection/open refusal rather than absence, and a fresh capture can succeed after permissions are restored.

#### Scenario: Invalid existing state

- **WHEN** an existing DB contains incompatible version or malformed host definitions
- **THEN** capture returns a typed error without silently selecting a default registry.

### Requirement: Standalone capture SHALL preserve WAL reads and state its limits

The operation SHALL use normal read-only SQLite locking and current WAL state,
allowing SQLite-managed sidecar activity. It SHALL NOT substitute immutable or
procfd-only main-file reads. Platform observations SHALL be separate from launch
authorization and SHALL NOT claim hostile same-UID path replacement resistance.

#### Scenario: Uncheckpointed committed host definition

- **WHEN** a supported private WAL database has a committed uncheckpointed host row
- **THEN** capture reads it through the strict same-transaction snapshot operation.

#### Scenario: Unsupported or changed namespace

- **WHEN** Linux inspection observes a symlink, unsafe type or writable ancestor,
  unsupported filesystem, or identity change
- **THEN** capture refuses without falling back to a tolerant opener.

#### Scenario: Component not yet integrated

- **WHEN** only the standalone capture component is installed
- **THEN** it does not activate startup or launch authority, worker deadlines,
  global policy installation or receiver behavior.

### Requirement: Network icon configuration preserves fixed overrides and supports automatic semantics

The built-in network-icon default SHALL use automatic medium selection. An
existing literal `[stats].net_icon` value SHALL remain a fixed override rather
than being reinterpreted. Automatic mode SHALL expose configurable Wi-Fi,
Ethernet, and generic glyphs with capability-appropriate ASCII-safe fallbacks.
The schema, example configuration, validation, help, environment layering, and
live reload SHALL describe the same auto-versus-fixed contract.

#### Scenario: An existing literal configuration is loaded

- **WHEN** a configuration written before automatic selection contains a literal `net_icon`
- **THEN** that literal remains the fixed displayed icon and validation does not silently opt it into detection

#### Scenario: Automatic glyphs reload

- **WHEN** automatic mode or one of its semantic glyphs changes during config reload
- **THEN** the next statusbar frame uses the newly resolved setting without restarting the compositor

#### Scenario: The terminal lacks semantic glyph capability

- **WHEN** automatic mode selects any medium in an ASCII-only terminal
- **THEN** rendering uses the configured or built-in ASCII-safe fallback without changing the selected semantic state

### Requirement: Compatibility warnings preserve advisory severity

Configuration validation SHALL represent accepted compatibility spellings as
typed warnings, not errors. It SHALL retain the runtime canonical-wins policy
for canonical/legacy collisions during the compatibility window.

#### Scenario: Warning-only configuration

- **WHEN** the selected configuration layers contain only valid settings and
  accepted compatibility spellings
- **THEN** validation reports warnings, counts zero problems, succeeds, and does
  not rewrite those files

#### Scenario: Warning combined with invalid configuration

- **WHEN** an accepted compatibility spelling appears beside a real schema,
  syntax, type or semantic error
- **THEN** validation counts the warning separately and fails on the error

### Requirement: SSH destinations cannot be read as ssh options

Validation SHALL refuse a configuration whose `sandbox.remote.host`,
`env.<name>.ssh.host`, `env.<name>.sandbox.remote.host` or
`profiles.<name>.sandbox.remote.host` starts with `-` after trimming, or
contains inner whitespace or a control character. An empty value means unset.
`host.<name>.ssh.host` keeps its stricter `[user@]host` grammar.

#### Scenario: Option-shaped remote host

- **WHEN** `[sandbox.remote] host = "-oProxyCommand=id"` is validated
- **THEN** validation fails naming `sandbox.remote.host`, and no ssh command
  is built from the value

#### Scenario: IPv6 destination outside a host table

- **WHEN** `[env.build.ssh] host = "user@2001:db8::1"` is validated
- **THEN** the destination rule reports no error
