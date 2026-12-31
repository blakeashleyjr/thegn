# provider-seams Specification

## Purpose

Every substitutable backend in thegn — forge, CI, issue tracker, calendar, media, git, sandbox, editor, remote provider — is a _provider seam_: an object-safe trait with implementations selected by a config `kind`, a caps struct that declares optional operations, a seam error that classifies for degradation ladders, and a probe that `thegn doctor` prints. This spec is the shape every seam converges on so a new provider is an implementation, never a rewrite, and a kind that has no implementation is visibly `reserved` rather than silently accepted.

## Requirements

### Requirement: Sprites API generation is selected per environment

An environment using the Sprites provider SHALL accept `api_version = 1` or
`api_version = 2`. An omitted value SHALL select version 1. Version 2 requests
SHALL carry `Sprites-Api-Version: 2026-12-01`; version 1 requests SHALL retain
their existing headers and behavior.

#### Scenario: Existing Sprites configuration defaults to version 1

- **WHEN** an environment omits `api_version`
- **THEN** its provider uses the Sprites 1 API

#### Scenario: Sprites 2 requests select the versioned API

- **WHEN** an environment sets `api_version = 2`
- **THEN** its provider sends `Sprites-Api-Version: 2026-12-01`

#### Scenario: Sprites 2 lifecycle uses the documented core contract

- **WHEN** an environment creates, lists, or destroys a Sprites 2 sprite
- **THEN** create explicitly starts the sprite, confirms `backend = "sprites_2"`, list parses the paged `sprites` envelope, and delete confirms absence after an accepted response

#### Scenario: Sprites 2 create returns an unconfirmed backend

- **WHEN** a successful Sprites 2 create for the requested name does not confirm `backend = "sprites_2"`
- **THEN** the create fails, a fresh reservation is kept as an `ambiguous` ledger record, an inherited ownership record is unchanged, and the error names the sprite and `thegn env adopt`

#### Scenario: Sprites 2 one-shot exec has a bounded server timeout

- **WHEN** the provider runs a one-shot command on Sprites 2
- **THEN** it sends `argv`, `dir`, `env`, and a `timeout_ms` no greater than 600000, bounds streamed output, and returns the final exit status

#### Scenario: Sprites 2 rate limits preserve the advertised delay

- **WHEN** a Sprites 2 operation receives HTTP 429 with `Retry-After`
- **THEN** it does not retry before that delay and returns a typed rate-limit error carrying the delay when the caller owns retry or the wait exceeds its budget

#### Scenario: Sprites 2 file reads and listings use bounded exec

- **WHEN** a caller reads or lists files through a Sprites 2 provider
- **THEN** the provider runs bounded, deadline-limited exec commands, transports file bytes through base64, and reports missing files, nonzero exits, oversized output, and file-size changes as errors

#### Scenario: Sprites 2 unavailable operations fail before HTTP

- **WHEN** an operation requires `fs/delete`, `/proxy`, or the unsupported memory policy
- **THEN** the provider returns a typed error naming the operation as unavailable on Sprites 2 yet and sends no request to that endpoint

#### Scenario: Doctor reports selected API reachability

- **WHEN** `thegn doctor` reports a Sprites environment
- **THEN** text and JSON include its selected API generation and a bounded read-only reachability result that distinguishes unresolved credentials, rejected credentials or version, and network failure without revealing the token

### Requirement: Provider seams share one vocabulary

`thegn-core` SHALL provide a pure `seam` module (no tokio/termwiz dependency) defining the vocabulary every provider seam uses: a `BoxFuture` alias, an `ErrorClass` classification (`Unsupported`, `NotInstalled`, `NotConfigured`, `Auth`, `Transient`, `NotFound`, `RateLimited`, `Other`), a `SeamError` trait exposing `class()` and a constructor `unsupported(op)`, an `Availability` state (`Ready`, `Degraded`, `Unavailable`), a `ProbeReport` record, a `Probe` trait, and a `Kind` trait (`ALL`, `as_str`, `is_reserved`). Every seam trait SHALL be object-safe: a seam is **sync** (plain `&self` methods) when every implementation is process-bound or wraps its own async client and its callers run on blocking threads (git, forge, sandbox, editor); it is **async** (`BoxFuture` methods) only when a native async client is the primary path and callers are async (control API, issues, calendar, media, remote providers). No seam trait or impl SHALL carry `#[allow(async_fn_in_trait)]`, and provider dispatch SHALL go through trait objects (`Box<dyn T>` / `&dyn T` accessors), never a hand-written per-method delegation enum.

#### Scenario: Errors classify for ladders

- **WHEN** a seam error is asked whether a degradation ladder should fall through past it
- **THEN** `Unsupported`, `NotInstalled` and `NotConfigured` answer true and every other class answers false

#### Scenario: A blocking seam is sync

- **WHEN** a seam's implementations are all subprocess- or block_on-based
- **THEN** its trait uses plain `&self` methods and `Ladder::try_each_sync`

#### Scenario: An async seam is dyn-dispatched

- **WHEN** a new provider implementation is added to an async seam (issue tracker, calendar, media, remote provider)
- **THEN** it is registered by constructing a trait object — no per-method match arm is edited, and `test/async-trait-ratchet.txt` stays empty

### Requirement: Degradation ladders and multi-account routers are reusable

`thegn-svc` SHALL provide a `Ladder` that runs an operation across ordered layers (native → CLI → unavailable) and returns the first non-fall-through result, and a `Router` that fans an operation out across configured accounts, merging successes and isolating a single account's failure so it never discards the others' results. Account-shaped routers SHALL accept dynamically-provided backends (`push_backend`), so a provider implemented outside the binary — a plugin over the `provider.call` bridge — composes exactly like a configured account.

#### Scenario: Ladder falls through on an unsupported layer

- **WHEN** the first layer of a ladder returns an error of class `Unsupported` or `NotInstalled` and the second returns `Ok`
- **THEN** the ladder returns the second layer's `Ok`

#### Scenario: Ladder stops on a final error

- **WHEN** the first layer returns an error of class `Auth`
- **THEN** the ladder returns that error without consulting later layers

#### Scenario: One failing account does not poison a fan-out

- **WHEN** a router fans out across three accounts and one returns an error
- **THEN** the merged result contains the two successful accounts' items and the failure is logged

#### Scenario: A plugin backend routes like an account

- **WHEN** a plugin issue provider is registered and the router fans out
- **THEN** its results merge under its account label, and its failure is isolated like any account's

### Requirement: A config kind is implemented or reserved

Every provider `kind` declared with `config_enum!` SHALL mark each value that is accepted but not implemented in this build as `reserved`. The macro MUST emit `Kind::ALL`, `Kind::is_reserved`, and list reserved values in the schema's `x-thegn-enum` extension. `thegn config validate --strict` MUST reject a reserved value with a message that names it as reserved; lenient config load MUST warn and keep the reserved value (so runtime `is_reserved()` guards can diagnose or skip it), and MUST fall back to the default only for an unknown value. A reserved kind MUST NOT carry a dedicated config sub-table.

#### Scenario: Strict validation rejects a reserved kind

- **WHEN** a config sets `[ci] provider = "drone"` and `thegn config validate --strict` runs
- **THEN** validation fails and the message states that `drone` is reserved (accepted but not implemented)

#### Scenario: Lenient load tolerates a reserved kind

- **WHEN** the same config is loaded by the compositor
- **THEN** load succeeds with a warning and the field keeps the reserved value, which the provider factory then declines (no provider is built for it)

#### Scenario: Lenient load defaults an unknown kind

- **WHEN** a config sets `[ci] provider = "no-such-ci"` and is loaded by the compositor
- **THEN** load succeeds with a warning and the field takes its default value

#### Scenario: Factory and reserved marker agree

- **WHEN** the kind-coverage test constructs a provider for every value in `Kind::ALL`
- **THEN** the factory returns `Some` exactly for the values that are not reserved

### Requirement: Every configured provider reports a probe

Every provider implementation SHALL implement `Probe`, returning a `ProbeReport` with the seam name, provider id, availability, serialized caps and notes. A registry SHALL construct every provider the loaded config selects — covering ci, forge, issues, calendar, git, editor, sandbox and media — and collect their reports, and `thegn doctor` MUST print them as a "Providers" section in both text and `--json` (key `providers`) output.

#### Scenario: Doctor lists a reserved selection as unavailable

- **WHEN** config selects a reserved kind and `thegn doctor --json` runs
- **THEN** the `providers` array contains an entry for that seam whose availability is `Unavailable` with a reason naming the reserved kind

#### Scenario: Doctor lists a missing binary as unavailable

- **WHEN** the resolved provider needs a CLI binary that is not on `PATH`
- **THEN** its probe reports `Unavailable` naming the binary, and doctor's exit status is unaffected by that entry

#### Scenario: Editor probe names the winning layer

- **WHEN** the editor resolves through the environment layer
- **THEN** its report has seam `editor`, an id naming the layer (`template`/`tool`/`visual`/`env`/`vi`), and a note carrying `[editor] open_in` and line-jump capability

### Requirement: The managed-provider vocabulary is one enum

The managed-sandbox provider kinds (`[env.<name>.provider] provider`) SHALL be declared once as `config_enum! EnvProviderKind`, and every "is this kind a VPS / native-exec / ssh-reached / scale-to-zero / self-suspending" question SHALL be a method on it; the host provider factory MUST match the enum exhaustively so a new kind without a factory arm fails to compile.

#### Scenario: New provider kind

- **WHEN** a variant is added to `EnvProviderKind`
- **THEN** `provider_for_named` fails to compile until it has an arm

### Requirement: Remote-provider lifecycle auth expiry has one typed error

The remote-provider lifecycle boundary SHALL map provider control-plane
authentication expiry responses (HTTP 401) to one shared typed error carrying
the provider, operation, and status. It MUST NOT classify not-found responses
or ambiguous transport failures as authentication expiry. Error messages MUST
remain sanitized and identify the provider operation without exposing tokens
or arbitrary response bodies.

#### Scenario: provider auth refusal is surfaced uniformly

- **WHEN** Sprites, Fly, VPS, Vercel, or machine0 refuses a lifecycle request
  with HTTP 401
- **THEN** callers can downcast the error to the shared auth-expiry type and
  inspect the provider, operation, and status

#### Scenario: missing resource or ambiguous transport remains distinct

- **WHEN** a lifecycle request receives HTTP 404 or fails before an HTTP
  response is received
- **THEN** the result does not downcast to the shared auth-expiry type

### Requirement: Probe reports conform to one shape

The probe registry's output SHALL satisfy machine-checked shape invariants (`thegn_svc::conformance`): every report names a seam from the known set and a non-empty provider id; every `Unavailable` availability carries a non-empty reason; reserved selections report a reason containing "reserved"; per-account factories (issues, calendar) return a backend exactly for implemented, non-`none` kinds; and two registry runs over the same config agree (probes are cheap, deterministic snapshots — never a network round-trip).

#### Scenario: A malformed probe fails conformance

- **WHEN** a seam's probe reports an unknown seam name, an empty id, or an `Unavailable` with no reason
- **THEN** `conformance::assert_report_invariants` panics naming the offending report

#### Scenario: A missing binary is named

- **WHEN** a CLI-backed provider's binary is absent from `PATH`
- **THEN** its availability is `Unavailable` with a reason containing the binary name

### Requirement: Initial provider create and seed are replayable

Before creating a provider sandbox for initial provisioning, the host SHALL persist a versioned intent keyed by the resolved sandbox identity and tied to the provider kind and value-free custody account. A pre-existing listed sandbox SHALL remain ordinary reuse and SHALL NOT be claimed by a new attempt. After create is confirmed, the host SHALL persist the exact provider object identity before seeding. Replay SHALL reject an attempt whose worktree, environment, provider kind, account, or stored key differs from the request. An ambiguous create MAY be adopted only when the provider's custody evidence proves that the listed object belongs to the interrupted create; otherwise replay SHALL fail closed without seeding or destroying it. A created checkpoint SHALL be matched against the provider listing before seed replay. This initial attempt record SHALL remain separate from the deferred setup journal. The host SHALL clear the attempt after a rollback, worktree teardown or `env down` destroys the sandbox and a complete provider inventory no longer lists it, and after a worktree teardown recycles the sandbox into the warm pool, and SHALL keep the attempt when the destroy is not confirmed. A replay refused because the listing does not match the attempt SHALL name the command that clears it.

#### Scenario: Create completed before the host checkpoint

- **WHEN** the provider created the named sandbox and the host stopped before recording the create result
- **THEN** replay adopts it only when provider custody proves the interrupted create, then checkpoints the exact listed object before seeding
- **AND** an unrelated same-name object is neither seeded nor destroyed

#### Scenario: Repository seed stopped partway through

- **WHEN** an initial attempt has recorded its created sandbox and the repository seed stopped partway through
- **THEN** replay verifies that the same provider object is still listed and reruns the idempotent seed against it
- **AND** an interrupted checkout is completed instead of being accepted by a repository-exists guard
- **AND** repeated replay does not create another sandbox

#### Scenario: Failed first provision is rolled back

- **WHEN** a provisioning step fails after create and the rollback destroy is confirmed
- **THEN** the initial attempt is cleared and the next run creates a new sandbox
- **AND** an unconfirmed destroy keeps the attempt

#### Scenario: Claimed spare is recycled on teardown

- **WHEN** a worktree teardown restores its claimed spare and returns it to the warm pool
- **THEN** the initial attempt recorded for that sandbox is cleared

### Requirement: Authenticated tracker operations share bounded HTTP resources

Linear, Jira, and Kaneo adapters SHALL share one process-wide capacity budget of
eight logical operations. Each logical operation SHALL use one absolute
20-second deadline across capacity admission, request serialization, every
nested request, response streaming, and bounded synchronous decoding. Dropping
the provider future MUST release its capacity and owned response body. A later
request in the same operation MUST NOT restart the deadline or acquire a
second capacity permit.

#### Scenario: a mutation requires several requests

- **WHEN** a provider resolves a status, submits a mutation, and refreshes an issue
- **THEN** all requests use the original operation permit and deadline
- **AND** expiry prevents a subsequent mutation or refresh from being dispatched

#### Scenario: cancellation occurs while waiting or reading

- **WHEN** an operation future is dropped while waiting for capacity or streaming a response
- **THEN** its resources are released so another operation can proceed

### Requirement: Jira mutations and ADF text preserve verified outcomes

The Jira issue adapter SHALL verify title and status mutations against the
final fetched issue. When no transition matches, it SHALL skip the transition
POST; a valid refresh showing another status category SHALL report status as
unapplied, while an already-matching category SHALL count as successful. A
definitive transition rejection (HTTP 400, 404, 409, 422, or an authentication
or permission denial such as HTTP 403) SHALL skip the final refresh and return
that rejection immediately; if a preceding title PUT was applied, the patch
SHALL report title as applied and status as unapplied with the rejection as
the source. A failed refresh SHALL preserve its typed error, and a successful
title PUT followed by an inconclusive refresh SHALL report title as applied
and status as unverified. A valid refresh SHALL report each requested field
independently, including an unapplied status and an unverified title when both
disagree.

ADF plain-text extraction SHALL concatenate inline text runs without adding
spaces, render hard breaks as newlines, and preserve this behavior when inline
media nodes appear in a paragraph. It SHALL render mention and status text,
emoji short names, and date timestamps from their ADF attributes; numeric date
timestamps are Unix milliseconds and SHALL render as calendar dates. Jira issue
creation SHALL use the configured issue type (default `Task`), omit priority
when the requested priority is unset so the project default applies, and omit
an empty description rather than sending an invalid empty ADF text node.

Jira SHALL support REST API v3 for Jira Cloud and REST API v2 for Jira
Server/Data Center, selected by `api_version` (default `"3"`); only `"2"` and
`"3"` SHALL validate. Version 2 descriptions SHALL be plain strings. Jira
Cloud SHALL use Basic auth with email and API token. Server/Data Center SHALL
use Basic auth with username and password when `email` is set, and Bearer auth
with a personal access token when `email` is empty. Jira Cloud listing and search SHALL use
`/search/jql` and follow `nextPageToken`/`isLast` without depending on `total`;
an empty page with a valid nonterminal token SHALL continue to the next page.
The existing page cap, deduplication and partial-list behavior SHALL remain.
JQL text literals SHALL escape Lucene reserved characters as well as JQL
quotes, backslashes and line breaks. Jira issue and comment timestamps SHALL
accept both RFC 3339 and Jira's compact `+HHMM` offset form.

#### Scenario: Jira status already matches without a transition

- **WHEN** a status patch has no matching transition and the refreshed issue is already in the target category
- **THEN** the patch succeeds without posting a transition

#### Scenario: Jira refresh cannot verify a missing transition

- **WHEN** no transition matches and the final issue refresh fails
- **THEN** the refresh error retains its error class and a preceding successful title PUT is reported as applied

#### Scenario: Jira definitive transition rejection skips the refresh

- **WHEN** a transition POST is rejected with HTTP 403
- **THEN** no final issue fetch is made, the patch returns `PermissionDenied`, and any preceding applied title is reported as applied with status as unapplied

#### Scenario: Jira mutation refresh reports independent field outcomes

- **WHEN** a valid refreshed issue has both the old title and a status category different from the requested target after no transition matched
- **THEN** status is reported as unapplied and title as unverified

#### Scenario: ADF inline runs include media and a hard break

- **WHEN** a paragraph contains adjacent marked text runs, a hard break, and inline media
- **THEN** the extracted text concatenates adjacent runs and renders the break as a newline

#### Scenario: Jira creation leaves unset priority to the project

- **WHEN** an issue is created with no requested priority
- **THEN** the request omits the priority field and an empty description

#### Scenario: Jira Cloud search follows token pagination

- **WHEN** a Cloud listing or search returns a `nextPageToken` without a `total`
- **THEN** the next request uses `/rest/api/3/search/jql` with that token and
  collection stops when `isLast` is true

#### Scenario: Jira Server/Data Center uses REST v2

- **WHEN** a Jira account configures `api_version = "2"`
- **THEN** its requests use `/rest/api/2` and created descriptions are plain strings

#### Scenario: Jira Server/Data Center uses a PAT

- **WHEN** a v2 Jira account has an empty `email` and a configured PAT
- **THEN** its requests send that PAT as a Bearer credential under the configured base path

#### Scenario: Jira Cloud continues after an empty page

- **WHEN** a Cloud search page has no issues, `isLast` is false, and a next-page token is present
- **THEN** the next request uses that token and rows from later pages are returned

#### Scenario: Jira creation uses a configured issue type

- **WHEN** a Jira account configures `issue_type = "Story"`
- **THEN** the create request sends that issue type name

#### Scenario: Jira text search escapes Lucene operators

- **WHEN** a text query contains Lucene reserved characters
- **THEN** each reserved character is escaped inside the JQL string literal

#### Scenario: ADF inline attributes appear in plain text

- **WHEN** an ADF paragraph contains mention, emoji, date and status nodes
- **THEN** extraction includes their `attrs.text`, `attrs.shortName` and
  formatted `attrs.timestamp` values in sequence

### Requirement: Tracker HTTP requests retain their admitted account origin

Authenticated requests SHALL retain the configured scheme, host, effective
port, and base path. Explicit self-hosted HTTP and HTTPS base paths SHALL remain
supported. Redirects, origin/base-path escapes, and response decompression MUST
be disabled. Nonidentity content encodings MUST be refused. Request bodies
SHALL be limited to 512 KiB during serialization and response bodies SHALL be
streamed through a 1 MiB limit before JSON decoding. JSON responses SHALL use a
JSON media type. Diagnostics MUST NOT include credentials, query values, or
arbitrary response bodies.

#### Scenario: a response redirects to another route

- **WHEN** a tracker responds with a redirect
- **THEN** the operation refuses it without sending credentials to the target

#### Scenario: a response streams beyond the body limit

- **WHEN** the response exceeds 1 MiB, including without Content-Length
- **THEN** reading stops with a bounded error and the operation releases its resources

#### Scenario: a configured service uses a base path

- **WHEN** Jira or Kaneo is configured under an HTTP or HTTPS base path
- **THEN** all API requests preserve that admitted base path

### Requirement: Tracker identity syntax is admitted before dispatch

Issue provider adapters SHALL validate configured, caller-supplied, cached, and
provider-returned identities before using them as URL path segments, query
values, CLI options, or plugin control values. Built-in identities SHALL use
bounded provider syntax; plugin native keys SHALL use a separate bounded opaque
UTF-8 budget within a bounded complete control envelope. A malformed scoped identity MUST fail with a parse error and
MUST NOT silently fall back to a bare identifier.

#### Scenario: malformed scoped GitHub identity is refused

- **WHEN** a GitHub id contains an invalid repository or issue number
- **THEN** the adapter returns a parse error before invoking `gh`

#### Scenario: enterprise GitHub authority is preserved

- **WHEN** a provider response URL uses the configured `GH_HOST`
- **THEN** the adapter retains its validated owner/repo scope in the issue id

#### Scenario: plugin key remains opaque

- **WHEN** a plugin returns a bounded Unicode key containing a delimiter
- **THEN** the bridge accepts it in the plugin namespace and applies no
  built-in path-segment grammar to the business key

### Requirement: Kaneo device authorization honors the server polling policy

The Kaneo device-token poller SHALL honor the server-provided minimum polling
interval and add five seconds to that interval after each `slow_down` response.
The authorization expiry SHALL bound each complete token poll, including
request transmission and response-body reading, and no poll SHALL begin when
its required wait reaches the expiry. Unexpected token responses SHALL report
the HTTP status and a fixed diagnostic without echoing response content.

#### Scenario: A slow token response exceeds authorization expiry

- **WHEN** a token response body stalls after headers until the device
  authorization expires
- **THEN** login times out and does not accept a token received after expiry

#### Scenario: A server requests a long polling interval

- **WHEN** the device-code response sets an interval longer than the local
  polling default
- **THEN** the next poll waits at least that interval, and `slow_down` adds
  five seconds without overflowing the interval arithmetic

#### Scenario: An unexpected response contains credential-like text

- **WHEN** a token endpoint returns an unexpected status or OAuth error with
  credential-like response content
- **THEN** the diagnostic names the HTTP status and does not include that
  content

### Requirement: Control identities use one path encoding

The control client SHALL encode a complete issue identity once as one path
segment, and the control server SHALL decode it once before provider routing.
The implementation MUST NOT split or repeatedly decode the encoded identity.
The server handler SHALL validate the once-decoded value before invoking its
`ControlApi`, and malformed input SHALL produce no provider effect.

#### Scenario: scoped identity remains one control segment

- **WHEN** a caller gets or updates `github:owner/repo#42`
- **THEN** the request path carries one encoded id and the provider receives
  the original identity exactly once
