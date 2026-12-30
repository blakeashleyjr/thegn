# Model Proxy

## Purpose

An opt-in, supervised local model proxy that routes agent requests through named tiers with failover, cooldown, usage-aware ordering and per-scope budgets, accounts every request as metadata only, and never stores credentials or message content.

## Requirements

### Requirement: Gateway hooks use a separately negotiated, capability-limited contract

Gateway hooks are not implemented or qualified in the current runtime. Any
future implementation SHALL meet this requirement, and third-party hook
delivery SHALL remain disabled until the qualification gate below passes.
Hooks SHALL use a dedicated, versioned NDJSON subprocess contract and
the existing OS sandbox launch machinery. They SHALL NOT be ordinary plugin
contributions, SHALL NOT allow `trusted_native`, and SHALL receive no provider
credentials, ambient network, inherited shell environment or ungranted content.
Negotiation SHALL require an exact supported major version and explicit
capabilities; unknown versions, keys, fields or capabilities SHALL fail
validation before launch. The v1 request/result schemas, granted content field
paths, typed error codes and compatibility snapshots are checked in under
`crates/thegn-proxy/schemas/` and
`crates/thegn-proxy/tests/fixtures/gateway-v1/`. These artifacts freeze the
wire contract; they do not imply a hook runtime or enable third-party hook
execution. Existing `[[plugins]]` configuration and plugin API 0.6 SHALL
remain unchanged and SHALL NOT be migrated implicitly. There is no prior
gateway-hook configuration; any future conversion MUST add a separate
`gateway_hooks` entry with an explicit executable, API major, per-class failure
policy, capability and granted fields, and MUST show a reviewable grant diff.

The only v1 hook classes are `request.redact`, `route.advise`,
`response.observe` and `completion.sink`. Request redaction grants may use the
`request.messages[].content` wildcard, but each callback frame SHALL identify
a message target by concrete index (for example,
`request.messages[2].content`). A result SHALL refer to that same concrete
request-only path; response and completion fields are invalid in redaction
frames. Request redaction sees only selected fields and content covered by its
policy grant, and may replace/remove only those fields. Route advice sees a model alias, protocol/features and opaque
IDs for currently eligible lanes; it may return only an ordering/subset of
those IDs. Response observation sees status, allowlisted headers, usage and
event kinds; only `content-type`, `retry-after`, `x-request-id`, `request-id`,
`openai-processing-ms`, `anthropic-ratelimit-requests-remaining` and
`anthropic-ratelimit-tokens-remaining` are visible in v1. Body content requires
a separate grant and is redacted before delivery. Observation results contain
no more than 32 annotations, each with a key and value of at most 256 UTF-8
bytes. Completion sinks receive a retention-filtered envelope and
explicitly granted redacted content. No hook may see raw provider credentials,
change mandatory policy, loosen egress, select a prohibited lane, bypass a
hold, mutate a receipt, or own settlement.

After any permitted request mutation or route advice, the trusted gateway
SHALL recheck secret scanning, mandatory policy, route eligibility, cost and
budget/hold validity against the final candidate before dispatch. The host
commits settlement before enqueueing completion delivery. Hook calls SHALL run
off the event loop under bounded frame, deadline and memory limits. Proposed v1
ceilings are 250 ms/32 MiB for redaction, 50 ms/8 MiB for advice and
observation, and 2 s/32 MiB for sinks; these are unqualified targets until
fixtures prove enforcement on each supported sandbox backend. Failures SHALL
be deterministic by class: mandatory
redaction fails closed; optional redaction discards its result and continues
through trusted scanning/policy; advice falls back to trusted route order;
observation is skipped; sink delivery retries independently in a bounded
best-effort queue and then dead-letters with a content-free diagnostic. Queued
sink deliveries may be lost on host restart; retries and dead-lettering do not
promise durable delivery. No sink failure may delay a response or alter
durable settlement.

Third-party delivery SHALL remain disabled until a hook runtime exists and
executable fixtures cover a minimal route advisor and redacted sink, including
success, timeout, crash, incompatible major version, capability denial,
content/credential isolation,
prohibited-lane rejection, trusted final revalidation, slow sink and durable
settlement. Qualification is per supported sandbox backend. A WASM component
ABI is not supported by the current host: it lacks a component runtime,
capability mapping and fuel/deadline compatibility evidence. A separate
prototype and published compatibility evidence are prerequisites to revisiting
that decision.

#### Scenario: Advice cannot introduce an unapproved lane or bypass a hold

- **WHEN** a hook returns a lane ID outside the supplied eligible set, or
  advice arrives for a request whose durable budget hold was refused
- **THEN** the advice is rejected, trusted route order is used where dispatch
  remains eligible, and a refused hold never dispatches

#### Scenario: Final validation covers a permitted mutation

- **WHEN** a redaction hook changes a granted request field so the final
  request violates secret, route, cost or mandatory policy
- **THEN** the trusted final check rejects dispatch before provider I/O and
  no hook can override that result

#### Scenario: Hook failure follows its class policy

- **WHEN** redaction, route advice, observation or a completion sink crashes,
  times out, exceeds memory, or negotiates an incompatible API version
- **THEN** mandatory redaction fails closed, optional redaction uses the
  unchanged request under trusted policy, advice falls back to trusted order,
  observation is skipped, and sink delivery is retried/dead-lettered without
  delaying response or settlement

#### Scenario: Existing plugins do not acquire gateway authority

- **WHEN** an existing API 0.6 plugin is present but no explicit gateway hook
  entry has been configured and granted
- **THEN** it receives no gateway callback or gateway content, and its
  existing lifecycle/configuration behavior is unchanged

### Requirement: The model proxy is opt-in and the shell never depends on it

thegn SHALL provide a local model-proxy daemon (`tgproxy`) that is disabled by
default and enabled only by an explicit `[model_proxy] enabled = true`. While
disabled or unconfigured, thegn MUST NOT launch the proxy process, spawn proxy
threads, write proxy DB rows, or render proxy UI, and every other capability
MUST behave exactly as it does without the feature. A stale pre-alpha
`[llm_proxy]` section MUST NOT enable or configure the resurrected proxy — it
keeps its existing tolerated-and-warned behavior.

#### Scenario: Disabled proxy leaves the shell untouched

- **WHEN** thegn runs with no `[model_proxy]` section
- **THEN** no proxy process exists, no `model_proxy_*` rows are written, and
  agent launches receive no proxy environment

#### Scenario: Stale legacy config does not resurrect the proxy

- **WHEN** a config carries a pre-alpha `[llm_proxy]` section and no
  `[model_proxy]` section
- **THEN** the section is dropped with the existing one-line config warning and
  the proxy stays disabled

### Requirement: The alpha proxy is source-build-only and resolved beside the host or on PATH

This release's selected `tgproxy` distribution is source-only, using
`cargo install --path crates/thegn-proxy`; the alpha release tarball and Nix
flake contain only `thegn`. The host SHALL resolve an executable `tgproxy`
beside the running `thegn` binary before searching `PATH`. Choosing a packaged
release reopens the distribution decision recorded by THE-174. The release
owner owns source-install qualification through THE-2267; that qualification
remains open until a clean-checkout install and executable discovery are
evidenced there.

#### Scenario: Source-installed proxy is found beside the host or on PATH

- **WHEN** `tgproxy` is installed beside `thegn`, or is executable on `PATH`
- **THEN** host launch resolves that executable, preferring the usable sibling
  to a PATH copy

#### Scenario: Source-only alpha has no installed proxy

- **WHEN** neither location contains an executable `tgproxy`
- **THEN** proxy status and doctor report that it is not installed and show the
  source-install command and placement options

### Requirement: Supervised reloads retain the last working proxy on failure

When an enabled `[model_proxy]` configuration changes, the host supervisor
SHALL apply the replacement off the UI event loop. It MUST NOT record the new
configuration as applied until the replacement daemon passes its authenticated
readiness probe. If stopping the prior daemon fails, the supervisor SHALL keep
the prior applied configuration. If the replacement fails after shutdown, it
SHALL attempt to restore the prior configuration and keep retrying the desired
generation. Reload failures SHALL be logged with a useful reason.
The configured `listen` value SHALL parse as a `SocketAddr`; invalid values
MUST be reported by start, opted-in agent routing and doctor, and MUST NOT
silently select the loopback default. A child that remains alive but fails its
authenticated identity probe after spawn SHALL be terminated through its owned
process handle and reaped before the next spawn attempt, including when the
probe reports a foreign or nonresponsive listener.

#### Scenario: A replacement fails after the old daemon stops

- **WHEN** a valid host config reload requests a changed proxy configuration
  and the replacement daemon does not become ready
- **THEN** the supervisor attempts to restart the last working configuration,
  leaves it as the applied configuration, and reports the reload failure in
  logs

#### Scenario: The supervisor cannot stop the old daemon

- **WHEN** the stop operation fails or the recorded process is still listening
- **THEN** the supervisor does not start or mark the replacement configuration
  as applied

#### Scenario: Invalid listen configuration is surfaced

- **WHEN** `[model_proxy] listen` is not a socket address
- **THEN** start and opted-in routing report the configuration error, doctor
  reports it with reachability, and no probe uses the default address

#### Scenario: An unready child does not block future starts

- **WHEN** a spawned child remains alive through the readiness window without
  serving the authenticated identity endpoint
- **THEN** the host terminates and reaps that owned child before a later spawn

### Requirement: Providers form a declarative registry with seam semantics

`[[model_proxy.providers]]` entries SHALL declare each upstream once — name,
`kind`, base URL, credentials, rate/concurrency limits, pricing, and optional
multi-key lanes — and both config validation and runtime client construction
SHALL derive from that single registry. `kind` MUST be either implemented
(`anthropic`, `openai` — the wire-protocol adapters, covering openai-compatible
local runtimes such as Ollama/vLLM) or `reserved`, producing the standard
implemented-or-reserved diagnostic for anything else. Upstream dispatch SHALL
be an object-safe seam trait with capability bits, and vendor-specific request
shaping MUST live only inside the adapter implementation files. Upstream
dispatch MUST NOT follow HTTP redirects, and a provider `base_url` with embedded
credentials, a query string, or a fragment MUST be refused before any request
is sent.

Provider names MUST NOT contain `#`, because `#` delimits keyed-lane
identities and cost attribution reduces an identity at the first `#`; config
validation SHALL reject such a name with a diagnostic naming the provider.

Recognized reserved provider kinds SHALL remain available through config
admission so the proxy can omit their lanes while routing implemented providers.
Unknown provider kinds SHALL still fail admission, and strict config validation
SHALL retain the named reserved-kind diagnostic.

OpenAI-compatible and Anthropic providers with a configured `api_key` or any
configured `api_keys` entry MUST use an HTTPS `base_url` unless its parsed host
is loopback and the URL uses HTTP. This restriction SHALL be checked during
config validation, before runtime construction or upstream dispatch, and its
diagnostic MUST name the provider without including credential material.
Keyless HTTP providers SHALL remain valid for compatible local runtimes.

#### Scenario: A keyed remote provider cannot send credentials over HTTP

- **WHEN** an OpenAI-compatible or Anthropic provider has a configured key
  reference and a remote `http://` base URL
- **THEN** config validation rejects it before upstream network I/O and names
  the provider without exposing the key

#### Scenario: Local and secure provider transports remain compatible

- **WHEN** a keyed provider uses HTTPS, loopback HTTP, or a keyless provider
  uses HTTP
- **THEN** config validation accepts the transport under the compatible runtime
  policy

#### Scenario: A provider name containing `#` is rejected

- **WHEN** an enabled config declares a provider named `gw#1`
- **THEN** validation fails with an error naming that provider

#### Scenario: A reserved kind is diagnosed, not crashed on

- **WHEN** a provider entry declares `kind = "gemini"` and `gemini` is reserved
- **THEN** `thegn config validate` and `thegn doctor` report the kind as
  reserved/not-yet-implemented and the proxy excludes that provider from routing

#### Scenario: A local runtime is just another lane

- **WHEN** a provider entry points `kind = "openai"` at an Ollama base URL and a
  route lists it after a cloud provider
- **THEN** requests fail over onto the local runtime when the cloud lane is
  exhausted, with no local-runtime special case outside the adapter

#### Scenario: Redirects and credential-bearing base URLs are refused

- **WHEN** a provider base URL embeds credentials, a query string, or a
  fragment, or an upstream answers with an HTTP redirect
- **THEN** dispatch fails without sending the request or provider credentials to
  another URL

### Requirement: Configured context limits apply independently to every route lane

A configured non-zero provider context limit SHALL be checked against the
gateway's estimated request size before dispatch on both buffered and streaming
routes. A lane that exceeds its own limit SHALL be skipped without upstream I/O,
while later lanes remain eligible under their own limits. A zero limit means
unknown and SHALL retain the existing unbounded behavior.

#### Scenario: Context limit skips only the smaller lane

- **WHEN** an estimated request exceeds the first lane's configured context
  limit but fits a later lane's limit
- **THEN** buffered and streaming routing skip the first lane without a request
  and dispatch to the later lane

#### Scenario: Context limit permits a fitting first lane

- **WHEN** an estimated request fits the first lane's configured context limit
- **THEN** the first lane is selected and later lanes receive no request

### Requirement: Cost receipts preserve versioned provider accounting

The model proxy's core accounting SHALL represent usage as integer
provider-category counters and distinguish overlapping cache counters from
disjoint input counters. A frozen tariff revision SHALL carry a stable revision
id, effective time and source, with per-category rational micro-USD rates for
cache reads, 5-minute and 1-hour cache writes, output (including bundled
reasoning), context tiers, batch usage and server-tool fees. A receipt SHALL
keep list estimate, provider actual when known, and locally discounted billed
amount separate. Missing counters, missing rates, invalid overlap and overflow
MUST remain unknown or explicit errors, never appear as free usage. A lane
MUST have an explicit input rate before it can be used for hard-budget
accounting.

#### Scenario: Equivalent overlapping and disjoint input receipts

- **WHEN** the invented provider fixtures report 95 total input with 40 cache
  tokens included, or 55 plain input with the same 40 cache tokens disjoint
- **THEN** both receipts price to 210 micro-USD while cache reads, each cache
  write window, bundled reasoning, context, batch and server-tool units remain
  separately attributable

#### Scenario: A tariff update does not rewrite an old receipt

- **WHEN** a provider tariff revision or local discount changes after a receipt
  is created
- **THEN** lookup by the receipt's revision still returns the old immutable
  tariff and its estimate/local billed amount remain unchanged

#### Scenario: Explicit zero usage does not require a tariff rate

- **WHEN** a provider reports a usage category as zero and the tariff has no
  rate for that category
- **THEN** that category adds no cost and does not make the receipt estimate
  unknown; absent required counters and nonzero usage without a rate still make
  the estimate unknown

#### Scenario: Unknown usage is not free

- **WHEN** a rated counter is missing, a required rate is absent, counters
  overflow or cache counters exceed an overlapping input total
- **THEN** the receipt has no numeric estimate or local billed amount and
  records unknown or overflow as its source

#### Scenario: Provider usage normalization preserves overlap and cache windows

- **WHEN** an OpenAI-compatible receipt reports prompt tokens with cached
  tokens nested beneath them, or an Anthropic receipt reports plain input beside
  cache-read and cache-creation counters
- **THEN** normalization marks the former counters as overlapping and the
  latter as disjoint, keeps separate 5-minute and 1-hour writes when supplied,
  and leaves an aggregate cache-write count unknown when its window is absent

### Requirement: Model proxy charges use an idempotent request and attempt ledger

The durable accounting store SHALL separate metadata-only requests, provider
attempts, immutable cost receipts, attempt-level budget holds, append-only
receipt adjustments, scope memberships and rebuilt scope balances. A request
idempotency key SHALL be unique within its principal and operation namespace;
replay with the same canonical body digest and stored tenant SHALL return the
existing request, while reuse with a different digest or tenant SHALL conflict.
Each dispatched provider attempt SHALL have one canonical receipt, including
unsuccessful attempts, and replaying its settlement SHALL not create a second
receipt. Scope memberships SHALL refer to
that receipt rather than copy a caller-supplied charge. Projection balances
SHALL derive actual and local-billed values from receipts and immutable
adjustments, keeping unknown actual and local-billed counts separate. Tenant
identity SHALL be part of membership and balance keys.
Legacy request cost values and known historical scope associations SHALL be
retained with their original source and uncertainty; a legacy zero SHALL not be
treated as known actual spend unless the source establishes that fact. Known
zero local billing and unknown actual cost SHALL remain distinguishable. Jobs
compute correlation SHALL remain separate from this model proxy ledger.

#### Scenario: Duplicate submission and settlement survive restart

- **WHEN** a request is inserted, the process restarts, and the same
  idempotency key, body digest and attempt receipt are replayed
- **THEN** the original request and receipt are retained and no second
  settlement is created

#### Scenario: Idempotency key is reused with a changed body

- **WHEN** an existing request key is submitted with a different body digest
- **THEN** the submission conflicts and does not replace the original request

#### Scenario: Idempotency key collides across tenants with the same body

- **WHEN** an existing request's namespace and key are resubmitted under a
  different tenant with the same canonical body digest
- **THEN** the submission conflicts and does not replay the other tenant's
  request

#### Scenario: Multiple scopes project one canonical charge

- **WHEN** a receipt is allocated to tenant and worktree scopes and balances
  are rebuilt more than once
- **THEN** each scope points to the one receipt and each rebuild returns the
  same totals, retaining known zero separately from unknown cost

#### Scenario: Receipt adjustments are immutable and idempotent

- **WHEN** a signed correction is appended to a receipt and the same correction
  key is delivered again
- **THEN** the correction is applied once, the original receipt is unchanged,
  and every scope projection reflects the corrected total

#### Scenario: Tenant namespaces and balances remain isolated

- **WHEN** two principals submit the same client idempotency key and body and
  allocate work to identically named worktrees
- **THEN** their requests and balances remain independent

#### Scenario: Legacy cost values migrate with uncertainty intact

- **WHEN** a database with legacy request cost rows is upgraded
- **THEN** each value and source is preserved, while missing provider actual
  and local billed values remain unknown rather than being inferred as zero

### Requirement: Provider credentials are SecretRefs and are never persisted

Provider `api_key` and `api_keys` values MUST be SecretRefs with non-empty
operands (`env:VAR` or `file:PATH`). A raw literal key or empty-operand SecretRef
MUST fail `thegn config validate` and MUST prevent proxy start with a diagnostic
naming the offending provider. A `keyring:` reference MUST fail the same way:
the proxy process resolves only `env:` and `file:` references, so it would
otherwise run the provider with no key. An Azure OpenAI provider MUST have at
least one configured `env:` or `file:` key reference with a non-empty operand. Resolved key material SHALL exist
only in the proxy process's memory: it MUST NOT be written to the state DB,
logs, status output, or debug formatting, and the host MUST pass providers to
the daemon by reference, resolving SecretRefs inside the proxy process.
The host-owned attribution secret SHALL be read only after validating its owner,
private permissions (no group or world access), link count and bounded size
with the strict shared secret-file policy. Up to 128 bytes MAY be read before
trimming so a 64-digit key may include surrounding whitespace; the trimmed key
MUST still contain exactly 64 hexadecimal digits.
An existing file that fails that policy SHALL be refused; the host MUST NOT use
or silently replace it.

#### Scenario: A raw key is refused

- **WHEN** a provider entry sets `api_key = "sk-live-abc123"`
- **THEN** validation fails, the proxy does not start, and the diagnostic names
  the provider and the accepted SecretRef forms

#### Scenario: An empty SecretRef operand is refused

- **WHEN** a provider sets `api_key = "env:"` or `api_keys = ["file:"]`
- **THEN** validation fails, the proxy does not start, and the diagnostic names
  the provider; an Azure OpenAI provider with only empty-operand key references
  also fails its required-key check

#### Scenario: A keyring reference is refused

- **WHEN** a provider sets `api_key = "keyring:work-key"`
- **THEN** validation fails, the proxy does not start, and the diagnostic names
  the provider and the accepted `env:VAR` / `file:PATH` forms

#### Scenario: Status output never leaks a key

- **WHEN** `thegn proxy status` or `thegn doctor` describes a provider
- **THEN** output states whether the key reference resolves, never any part of
  its value

### Requirement: Requests route through named tiers with aliasing and a deterministic auto tier

`[[model_proxy.routes]]` SHALL define uniquely named tiers, each a priority list of
(provider, model) backends; the client's requested model id selects a route
directly (`model-proxy/<route>`) or through the `[model_proxy.aliases]` map. A
reserved `auto` target SHALL select a tier via a pure, deterministic classifier
over request features only (estimated prompt tokens, tool presence, streaming
flag, optional client mode header) — it MUST NOT issue model calls, and an
explicit route or alias match MUST take precedence over `auto`. The routing
strategy SHALL be configurable: `sequential` (declared order), `load_balanced`
(rotating first choice), or `cost_aware` (cheapest lane first by the price
table). Duplicate route names SHALL fail validation because route lookup would
otherwise depend on declaration order.

#### Scenario: Alias beats auto

- **WHEN** a request names a model id present in the alias map
- **THEN** the aliased route is used and the auto classifier is not consulted

#### Scenario: Auto pick is deterministic

- **WHEN** two identical requests target `auto`
- **THEN** the same tier is selected both times, and the selection is
  reproducible from the request features alone

#### Scenario: Cost-aware ordering prefers the cheaper lane

- **WHEN** `routing = "cost_aware"` and a route holds lanes at different prices
- **THEN** the cheapest eligible lane is attempted first and costlier lanes are
  reached only by fall-through

### Requirement: Failover classifies responses and cools down unavailable lanes

The proxy SHALL attempt a route's lanes in strategy order, classifying each
response: a usable success is served; a request-specific failure falls through
with no penalty; an availability failure (rate limit, auth/credit exhaustion,
upstream 5xx) falls through AND cools the lane down, honoring `Retry-After`
and reset-window hints, with recovery probing after cooldown. Absolute reset
hints in provider response bodies or HTTP-date `Retry-After` headers in the past
SHALL be ignored and future hints SHALL be capped to the maximum supported
duration from the current time. Relative hints (`Retry-After` seconds,
`resets_in_seconds`) SHALL be measured from when the failing response arrives,
not from when the attempt started. For
streaming requests relayed live the proxy SHALL wait a bounded first-byte window
before falling through to the next lane. Buffered attempts, including a streaming
request served by an Anthropic-kind lane, SHALL NOT be held to that window: their
response headers SHALL be bounded only by the total buffered deadline. The proxy
SHALL cap each buffered SSE line at 1 MiB, and
enforce the total stream deadline while sending to the client. Anthropic
translation SHALL emit tool argument deltas only while the matching content
block is open, and SHALL open at most 128 tool-call content blocks per stream,
ignoring deltas for further upstream tool-call indices. It MUST kill and account a committed stream that goes silent past
the idle timeout. When every lane of a route is exhausted and a `last_resort`
tier is configured, the proxy SHALL borrow other routes' lanes as a final tier;
otherwise it MUST return a classified error to the client rather than hanging.
Health status surfaces (`/healthz`, `/stats`, and the Prometheus exhaustion
gauges) SHALL report one unique identity per cooled `(backend, model)` lane,
escaping `\` and `:` in the backend component so colon-ambiguous pairs stay
distinct.

#### Scenario: Provider outage fails over

- **WHEN** the first lane returns HTTP 529 and the second lane is healthy
- **THEN** the client receives the second lane's response, and the first lane is
  skipped for subsequent requests until its cooldown lapses

#### Scenario: A slow rate-limit response keeps its full cooldown

- **WHEN** a lane answers HTTP 429 with a relative `Retry-After` only after the
  attempt has already run longer than that delay
- **THEN** the lane stays cooled down for the full `Retry-After` delay counted
  from the response, rather than being usable again at once

#### Scenario: A request-specific error does not poison the lane

- **WHEN** a lane rejects one malformed-for-it request with a 400
- **THEN** the request falls through, and the lane remains first choice for the
  next request

#### Scenario: Slow live-stream first byte falls through

- **WHEN** a live streaming lane produces no usable output within the
  first-byte window
- **THEN** the request is retried on the next lane and the client stream carries
  the successful lane's output

#### Scenario: Slow non-streaming completion is served

- **WHEN** a buffered lane sends its response headers after the first-byte window
  but within the total buffered deadline
- **THEN** the proxy serves that response and does not fall through

#### Scenario: A committed stream still accounts after client disconnect

- **WHEN** a client disconnects after a streaming lane has committed
- **THEN** already-buffered SSE events are still parsed for usage and the
  request finalizes once with the observed usage and cost information

#### Scenario: Oversized SSE lines and blocked clients stay bounded

- **WHEN** an upstream sends an SSE line longer than 1 MiB or the client stops
  reading until the relay channel fills
- **THEN** the oversized line is discarded or the stream terminates, and the
  total deadline still ends the relay without retaining unbounded line data

#### Scenario: A committed stream cut short tells the client and is not audited as success

- **WHEN** the upstream errors, goes idle, hits the total deadline or sends an
  oversized line after commit
- **THEN** the client receives one error frame (Anthropic `event: error`,
  OpenAI error chunk), the audit outcome is `stream_truncated` with the cause
  as error code, and upstream errors and idle timeouts briefly cool the lane

#### Scenario: Ever-new tool-call indices stay bounded

- **WHEN** an upstream streams tool-call deltas with more than 128 distinct
  indices through Anthropic translation
- **THEN** only the first 128 open content blocks, later indices are dropped
  without retaining per-index state, and the stream still ends well formed

#### Scenario: Colon-ambiguous lanes keep distinct health identities

- **WHEN** a cooled lane with backend `p:a` and model `b` coexists with a cooled
  lane with backend `p` and model `a:b`
- **THEN** `/healthz`, `/stats`, and the exhaustion gauges report both lanes
  under distinct identities, and recovering one leaves the other cooled

### Requirement: Usage-aware ordering respects account headroom without refusing service

When `usage_aware = true`, lane ordering SHALL incorporate the `[usage]`
tracker's per-account window state supplied by the shell: lanes whose account
has crossed the warn threshold are deprioritized, and lanes past the critical
threshold are skipped — except that at least one lane per request MUST always
remain eligible, degrading to plain strategy order when every lane is
throttled. The proxy MUST NOT fetch quota state itself; it consumes snapshots
the shell already gathers. Pushed usage snapshots MUST reject non-finite or
out-of-range percentages (outside 0–100) without replacing the previous
snapshot.

#### Scenario: A nearly-exhausted subscription account yields to a fresh one

- **WHEN** the first lane's account is past warn and a peer lane's account is
  fresh
- **THEN** the fresh lane is attempted first

#### Scenario: All-throttled still serves

- **WHEN** every lane's account is past the critical threshold
- **THEN** the request is still routed using plain strategy order

#### Scenario: Non-finite or out-of-range usage push is refused

- **WHEN** a signed usage push reports a non-finite or out-of-range provider
  percentage (below 0 or above 100)
- **THEN** the proxy rejects the push and lane ordering keeps the previous
  snapshot

### Requirement: Protocol translation preserves caller instructions and disabled tools

The OpenAI and Anthropic request bridge SHALL promote OpenAI `system` and
`developer` messages to Anthropic system instructions and SHALL preserve an
explicit disabled-tool choice in either direction, including when the request
has no tool definitions. On MiniMax Anthropic-compatible lanes, a disabled-tool
request SHALL be encoded without tool definitions when the history has no tool
calls; if tool-call history makes that encoding incompatible, the request SHALL
be rejected before upstream dispatch rather than sent with tools enabled.

#### Scenario: Developer instructions retain system priority

- **WHEN** an OpenAI request includes a `developer` message
- **THEN** its content is placed in the Anthropic `system` field and is omitted
  from the Anthropic user-message list

#### Scenario: Disabled tools survive translation without definitions

- **WHEN** an Anthropic request specifies `tool_choice` type `none` without a
  nonempty `tools` array
- **THEN** the OpenAI-shaped request preserves `tool_choice: "none"` so backend
  defaults cannot enable tools

#### Scenario: MiniMax receives no tools for an eligible opt-out

- **WHEN** an OpenAI request selects `tool_choice: "none"` for MiniMax and its
  history contains no tool calls
- **THEN** the outbound Anthropic request omits both `tools` and `tool_choice`

#### Scenario: MiniMax rejects incompatible tool history

- **WHEN** an OpenAI request selects `tool_choice: "none"` for MiniMax and its
  history contains tool calls or tool results
- **THEN** dispatch is rejected before any upstream request is sent

### Requirement: Bridged user turns never send an empty text block

The OpenAI-to-Anthropic bridge SHALL NOT emit a text block with an empty string.
When a user turn's content is empty, null, or yields no text (for example an
image-only turn), the bridge SHALL emit a single-space `" "` text block in its
place so backends that reject empty text blocks still accept the request.

#### Scenario: Empty, null and image-only user turns get a placeholder

- **WHEN** an OpenAI request contains user turns whose content is empty, null,
  or an array with only image parts
- **THEN** each translated Anthropic user message contains a single text block
  whose text is `" "`, never an empty string

### Requirement: Reused rate-limit identities adopt the current policy

When a rate-limit identity is reused with a changed policy, the limiter SHALL
retune its existing bucket to the supplied policy before deciding whether the
request can acquire capacity. A prior bucket policy MUST NOT remain effective
after configuration changes.

#### Scenario: A changed rate policy retunes an existing identity

- **WHEN** an identity first acquires under one rate and burst policy, then is
  acquired under a different policy
- **THEN** the second acquisition uses the new rate and burst values

### Requirement: Every request is accounted as metadata; content is never recorded

The proxy SHALL record one audit row per request — route, backend, model,
protocol, caller scope (workspace/worktree/agent via the attribution key),
input/output/cache-read/cache-creation tokens, cost in USD with its source
(measured, estimated, or subscription at $0), duration, time-to-first-byte,
and outcome classification. Prompt, message, tool-call, and response content
MUST NOT be logged or persisted at any log level in release builds. Stats
rollups (spend, token throughput, latency percentiles, per-route/backend/scope
breakdowns) SHALL be computed by one shared pure implementation consumed by
the `/stats` endpoint, the CLI, and the usage panel alike. Spend totals SHALL
include only finite, non-negative `cost_usd` values so invalid persisted costs
cannot poison aggregate spend.

#### Scenario: Subscription lanes account at zero marginal cost

- **WHEN** a request is served by a provider marked `subscription = true`
- **THEN** its audit row records the token counts and a $0 cost with source
  `subscription`

#### Scenario: An unpriced pay-per-token lane is not free

- **WHEN** a provider has neither rates nor `subscription = true`
- **THEN** its audit row records `unknown` cost, or `header` cost when the
  upstream cost header is present
- **AND** `cost_aware` orders the lane last
- **AND** validation rejects a refuse/downgrade cost cap over that routed lane

#### Scenario: The audit row carries no content

- **WHEN** any request is proxied, successfully or not
- **THEN** its stored row and all log lines contain identifiers, counts, and
  timings only — no prompt or completion text

#### Scenario: Stats reports accounting storage failures

- **WHEN** an accounting query fails while `/stats` reads its rollup
- **THEN** `/stats` responds with HTTP 500 and reports that stats are unavailable

### Requirement: Derived reuse and compression require scoped fidelity policy

Exact response reuse and context compression SHALL remain disabled unless an
explicit policy enables them for the verified caller scope. Reuse identity
SHALL include the tenant/worktree trust domain, effective authorization and
configuration generation, immutable provider/model revision, wire operation,
ordered effective request representation, generation settings, tools, policy,
and transform version. Unknown, mutable, external, or stateful tools and
requests without qualified deterministic behavior SHALL bypass reuse. A hit
SHALL avoid provider dispatch, record zero upstream charge, and identify the
source response in its receipt.

Derived response content SHALL be stored only under that explicit policy and
bound to its source transcript and live authorization scope. Transcript purge
or scope revocation SHALL invalidate derived entries. Lookup and publication
SHALL be fenced against invalidation, including completions already in flight.
Reversal SHALL be offered only when the original remains retained and currently
authorized; otherwise the UI SHALL give the reason that reversal is
unavailable. The metadata-only audit contract above remains in force when the
policy is disabled.

Compression SHALL run at the scoped provider dispatch boundary and publish a
disclosure with before/after model-aware token counts (or a defensible bound on
the complete request context), affected segments, and the context-ceiling
decision. A context that remains over the selected provider's ceiling SHALL be
rejected or routed through the existing explicit fallback policy; it SHALL NOT
be silently sent over the ceiling. Tool-call/result identifiers and ordering
and opaque or signed blocks SHALL be preserved byte-for-byte. Read collapse
SHALL require matching provenance and unchanged content, and SHALL only occur
when it reduces the dispatched representation.

#### Scenario: Invalidated work cannot republish a derived response

- **WHEN** a transcript is purged or its authorization scope is revoked while
  an eligible provider request is in flight
- **THEN** the completion cannot publish a reusable entry under the invalidated
  scope, and later lookup misses

#### Scenario: Compression cannot hide a context-ceiling failure

- **WHEN** a transformed complete request still exceeds the selected
  provider's context ceiling
- **THEN** the disclosure reports the measured bound and the gateway follows
  its explicit rejection or fallback policy without dispatching that request

### Requirement: Per-scope budgets alert through the usage path and optionally enforce

`[model_proxy.budget]` SHALL define spend ceilings per scope over rolling
windows, with `on_breach` one of `warn` (default — raise a notification via
the existing usage-alert path and keep serving), `refuse` (reject further
requests in that scope with a budget-classified error), or `downgrade` (route
the scope's requests to the cheapest eligible lane). Budget state SHALL
persist across restarts and window rollovers MUST advance anchors rather than
leak spend between windows.

#### Scenario: Warn is the default and never blocks

- **WHEN** a scope crosses its ceiling with `on_breach` unset
- **THEN** a usage alert is raised and requests continue to be served

#### Scenario: Budget alerts neutralize terminal-sensitive scope text

- **WHEN** a breached scope contains a terminal-sensitive character
- **THEN** the alert text and source reference escape that character, and a
  worktree scope containing one does not route to a worktree

#### Scenario: Refuse rejects with a classified error

- **WHEN** a scope crosses its ceiling under `on_breach = "refuse"`
- **THEN** subsequent requests in that scope receive a budget-exceeded error and
  other scopes are unaffected

#### Scenario: Unreadable budget state fails closed

- **WHEN** the pre-routing check cannot read a scope's budget state (the
  database lock is poisoned or the read fails)
- **THEN** the request is refused with a service-unavailable error under every
  `on_breach` policy and with enforcement off, because the kill-switch cannot
  be ruled out, and the failure is logged

### Requirement: The proxy lifecycle is supervised, single-instance, and off the UI loop

When enabled, the host SHALL launch and supervise the proxy off the UI event
loop (never before the first frame), restarting crashes with backoff. The
listen endpoint SHALL be the single-instance lock: a process that loses the
bind fails closed rather than claiming the listener, and the supervisor SHALL
verify an incumbent's authenticated identity before reusing it. `thegn proxy
stop` SHALL terminate gracefully, and disabling the feature SHALL stop the
daemon. Supervision events surface through the existing status/notification
paths with waker delivery, adding zero idle wakes.

#### Scenario: Second instance fails closed

- **WHEN** a proxy is already bound and another launch attempt occurs for the
  same listen address
- **THEN** the newcomer exits unsuccessfully without disturbing the incumbent,
  and the supervisor reuses the incumbent only when its authenticated identity
  probe succeeds

#### Scenario: Crash restarts with backoff

- **WHEN** the proxy process dies unexpectedly
- **THEN** the host restarts it on a backoff schedule and surfaces a status
  warning, and the UI loop's idle behavior is unchanged

### Requirement: Proxy control projects through the capability catalog

`model_proxy.status`, `model_proxy.stats`, `model_proxy.start`, and
`model_proxy.stop` SHALL be rows in the one capability catalog, exposed on the
operator surfaces (control HTTP and CLI) and not on MCP or plugin
surfaces. Their scopes MUST come from `required_scope(verb)` — `read` for
status/stats, `admin` for start/stop — with no second policy table, and the
per-surface coverage tests SHALL hold for all four rows. The CLI verbs are
`thegn proxy status|stats|start|stop` (plus the hidden `serve` entry the
daemon itself runs), with `--json` output for status and stats.

#### Scenario: Scope gating follows the catalog

- **WHEN** a control token holding only `read` calls `model_proxy.stop`
- **THEN** the call is rejected by the same scope check every surface uses

#### Scenario: Not reachable from MCP or plugins

- **WHEN** the MCP tool list or plugin verb table is enumerated
- **THEN** no model-proxy capability appears

### Requirement: `thegn doctor` probes the proxy and its providers

`thegn doctor` SHALL report the model proxy: enabled state, listen address
(a non-loopback address is a validation error unless `allow_non_loopback` is
set, and a warning when it is), daemon reachability, and — per provider — kind
(implemented or reserved), SecretRef resolvability (never values), and route
membership. A disabled proxy SHALL print as a single quiet line, not an error.

#### Scenario: Doctor flags an unresolvable key

- **WHEN** a provider's `env:VAR` names an unset variable
- **THEN** doctor lists that provider as not-configured with the variable name,
  and no key material appears in output

### Requirement: Agents opt in to proxy routing per entry, safely

An `[[agents]]` or `[[tools]]` entry MAY set `route_via_proxy = true`; at
spawn thegn SHALL then inject the provider base-URL environment
(`ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL`) pointing at `listen` plus a minted
per-worktree attribution key carrying the caller scope. Injection MUST be
preceded by a liveness probe of the endpoint: if the proxy is not reachable,
thegn MUST skip injection, launch the agent unmodified, and surface a status
warning — a down proxy MUST NOT strand an agent on a dead loopback endpoint.
The default is off, and entries without the flag are never touched. For a run
with an applicable hard cost budget, the direct-provider fallback MUST be
admitted only when the harness path supplies equivalent authenticated run
attribution, usage bounds, and enforcement control; otherwise thegn MUST
refuse launch and surface the reason. A warn-only run may launch directly, and
available attributable harness usage is included in its accounting while
unavailable usage is shown as unknown.

#### Scenario: Opt-in injection routes the agent

- **WHEN** an agent entry with `route_via_proxy = true` launches while the proxy
  is up
- **THEN** the agent's environment points at the proxy with an attribution key,
  and its requests appear in the audit rows attributed to its worktree

#### Scenario: Down proxy never breaks the launch

- **WHEN** the same entry launches while the proxy is unreachable
- **THEN** the agent starts with its normal direct-provider environment and a
  warning notes the skipped routing

#### Scenario: Down proxy cannot bypass an unenforceable hard budget

- **WHEN** an opted-in agent has an applicable hard cost budget, the proxy is
  unreachable, and direct harness accounting cannot enforce that budget
- **THEN** launch is refused with a status warning explaining that the hard
  budget cannot be enforced

### Requirement: Signed attribution protects inference dispatch

OpenAI Chat Completions and Anthropic Messages SHALL accept the attribution key
from `Authorization: Bearer` or `x-api-key`, verify its host HMAC signature and
expiry, and reject missing, invalid, or expired keys before budget evaluation
or upstream dispatch. The host SHALL mint keys for opted-in launches only after
a challenge response proves the listener's HMAC identity and matching identity
protocol version (currently 2; a daemon reporting an earlier version is never
reused). These keys establish the current caller attribution boundary;
issuer, audience, session revocation, and provenance changes remain separately
owned work and are not implied here. Health, model-listing, and
token-estimate endpoints do not consume this request attribution key in the
current implementation. The metrics, resolved-route, and stats endpoints
(`GET /metrics`, `GET /resolved`, `GET /stats`) SHALL accept only the host
usage-push token, rejecting a missing or invalid token with HTTP 401 and a valid
inference attribution key with HTTP 403, because they describe the routing and
spend of every caller. The usage-snapshot push endpoint
(`POST /usage`) SHALL accept only the host usage-push token, which is derived
from the host secret under its own HMAC domain and is never injected into an
agent environment. It MUST reject a missing or invalid token with HTTP 401 and
a valid inference attribution key with HTTP 403, in both cases without changing
the snapshot, because a push replaces the process-wide snapshot that orders
lanes for every caller. The usage-push token MUST NOT be accepted as an
inference attribution key. The sandbox owner
accepts each enforced backend against THE-2255 evidence; no backend is accepted
as enforced by this contract alone. The listener defaults to loopback; a
non-loopback address SHALL be a validation error unless `allow_non_loopback` is
set, and SHALL draw a doctor/config warning when it is. A release
MUST NOT advertise remote exposure as protected without a separate access
control boundary and backend-specific evidence.

#### Scenario: Invalid attribution never reaches an upstream

- **WHEN** an inference request omits its attribution key or presents a
  malformed, incorrectly signed, or expired key
- **THEN** the proxy rejects it and does not dispatch to a provider

#### Scenario: An agent key cannot replace the usage snapshot

- **WHEN** a caller presents a valid, unexpired inference attribution key to
  `POST /usage`
- **THEN** the proxy answers HTTP 403 and the usage snapshot is unchanged

#### Scenario: An agent key cannot read proxy metrics

- **WHEN** a caller presents a valid, unexpired inference attribution key to
  `GET /metrics`, `GET /resolved`, or `GET /stats`
- **THEN** the proxy answers HTTP 403 without returning routing or spend data

#### Scenario: Non-loopback listen requires an opt-in

- **WHEN** an enabled `[model_proxy]` sets a non-loopback `listen` without
  `allow_non_loopback = true`
- **THEN** config validation fails, naming `allow_non_loopback`, and the proxy
  does not start

#### Scenario: Withdrawing the opt-in takes the exposed proxy down

- **WHEN** a reload removes `allow_non_loopback` while the supervised proxy
  listens on a non-loopback address and the new `listen` is also non-loopback
- **THEN** the supervisor stops the proxy and does not restore it

#### Scenario: Host refuses an untrusted or incompatible listener

- **WHEN** an opted-in agent launch probes a listener that cannot prove the
  host secret or reports a different identity protocol version
- **THEN** the host skips proxy environment injection and launches the agent
  with its normal direct-provider environment

### Requirement: Proxy spend is visible in the usage surfaces

When `[model_proxy] enabled = true` and `[usage] enabled = true`, the System ▸
Usage panel section and the usage dashboard SHALL include a proxy-spend block
for the trailing seven days, hydrated off the event loop from the audit rows on
the existing usage refresh cadence with waker delivery. The block SHALL show
aggregate cost, request, input-token, and output-token totals. The overlay may
show cost for up to three routes; the panel SHALL show aggregate totals at
every width and route costs at full width. The block MUST be absent when either
setting is disabled. The `docs/help/ai-usage.md` page SHALL describe the
prerequisite and behavior under the existing `panel:usage` help context. Under
the e2e
determinism freeze the proxy and its UI are disabled.

#### Scenario: Spend appears beside quota

- **WHEN** both settings are enabled, the proxy has served requests, and the
  user opens System ▸ Usage
- **THEN** the trailing-seven-day aggregate spend and token totals render
  alongside the per-account quota windows without blocking the UI loop
- **AND** the overlay may show, and the full-width panel shows, cost for up to
  three routes

#### Scenario: Either feature disabled means invisible

- **WHEN** either `[model_proxy] enabled` or `[usage] enabled` is false
- **THEN** the usage surfaces render exactly as they do today, with no proxy
  block

### Requirement: Transcript token rollups stay out of startup

When `[usage] token_rollups` is enabled, the background transcript rollup SHALL
wait at least 60 seconds after the first usage gather before scanning and SHALL
remain separate from the per-account usage windows. Its existing opt-in default
and hourly refresh interval SHALL remain unchanged.

#### Scenario: Usage is gathered during startup

- **WHEN** a usage gather requests a transcript token rollup during the first
  minute after the initial gather
- **THEN** no transcript scan is scheduled
- **AND** per-account usage windows continue to refresh normally

#### Scenario: Startup delay has elapsed

- **WHEN** at least 60 seconds have passed after the first usage gather
- **THEN** the transcript rollup may run if the hourly refresh interval is due

#### Scenario: A failed transcript scan can retry

- **WHEN** a due transcript scan returns no rollup
- **THEN** the hourly interval is not consumed and a later usage gather may
  retry the scan

### Requirement: Budget rolls up through the worktree's zone

When a request's identity resolves to a worktree scope, the proxy SHALL resolve
that worktree's zone from the shared per-profile database and roll budget up
through `scope → zone → global`: the pre-routing check refuses (or downgrades)
when any of those scopes is over its cap or kill-switched, and spend is attributed
to all present scopes. The zone mapping is resolved per request (no push or
periodic sync), so a reassignment takes effect on the next request.

#### Scenario: A member is refused by its zone cap

- **WHEN** a worktree request is under its own cap but its zone `zone:clientA` is
  over the zone cap
- **THEN** the request is refused for the zone scope

#### Scenario: Spend is attributed to scope, zone, and global

- **WHEN** a worktree request in zone `clientA` records spend
- **THEN** the spend is added to the worktree scope, `zone:clientA`, and global

### Requirement: Zone budget caps are synced from config

The system SHALL push each `[zone.<name>.budget]` cap into the proxy's
`zone:<name>` budget scope without disturbing recorded spend, so the per-request
rollup enforces the config-declared caps.

#### Scenario: Syncing sets limits without clobbering spend

- **WHEN** a zone budget cap is synced over a scope that already has spend
- **THEN** the limits are updated and the recorded spend is preserved

### Requirement: Completed tool proposals produce bounded review signals

For streamed OpenAI-compatible completions, the proxy SHALL inspect tool-call
names and JSON string values only after a `tool_calls` completion. A known
shell/command-like tool name SHALL produce a `risky_tool_name` signal, and
heuristic injection-like phrases in parsed string values SHALL produce an
`injection_like_content` signal. Missing, malformed, or size-truncated
arguments, missing names, or size-truncated names SHALL produce
`unknown_arguments`; unfinished streams SHALL not be classified as completed
proposals. The proxy SHALL emit at most one structured
signal event per completion and at most 20 events per process-wide minute,
reporting the number suppressed in the next window. Signal data SHALL contain
only the worktree, route, and signal categories; argument values and tool-call
names MUST NOT be logged. Signals are review context only: they MUST NOT
dispatch a tool, change sandbox permissions, or authorize a proposal. The
process-local cap applies to stderr events and operator notifications and
resets on proxy restart. On the normal supervised launch path, each permitted
signal is also written to the notification inbox with only the worktree, route,
signal categories, and suppressed count. Operators can inspect these entries in
the notification panel or with `thegn notify list`; delivery failure is
advisory and MUST NOT fail or alter the model request.

#### Scenario: Completed injection-like proposal is flagged without disclosure

- **WHEN** a completed streamed tool call has a recognized risky name or
  injection-like text in a JSON string value
- **THEN** the proxy emits the corresponding category signal without arguments
  or tool-call name and leaves execution and authorization unchanged

#### Scenario: Unknown and incomplete arguments stay bounded

- **WHEN** completed arguments are malformed or exceed the inspection bound
- **THEN** the proxy emits `unknown_arguments`; an interrupted stream emits no
  completion signal

#### Scenario: A signal storm is capped

- **WHEN** more than 20 completions produce signals in one process-local minute
- **THEN** only 20 events are logged in that window and the next emitted event
  reports the suppressed count in stderr and the notification inbox

#### Scenario: Review signals reach the operator without proposal content

- **WHEN** a permitted review signal is produced by the supervised proxy
- **THEN** the notification inbox contains the worktree, route, category, and
  suppression metadata, with no tool name or argument values
- **AND** an inbox write error does not alter the request outcome
