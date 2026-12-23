# Model proxy

## MODIFIED Requirements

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
streaming requests the proxy SHALL wait a bounded first-byte window before
falling through to the next lane, cap each buffered SSE line at 1 MiB, and
enforce the total stream deadline while sending to the client. Anthropic
translation SHALL emit tool argument deltas only while the matching content
block is open, and SHALL open at most 128 tool-call content blocks per stream,
ignoring deltas for further upstream tool-call indices. It MUST kill and account a committed stream that goes silent past
the idle timeout. When every lane of a route is exhausted and a `last_resort`
tier is configured, the proxy SHALL borrow other routes' lanes as a final tier;
otherwise it MUST return a classified error to the client rather than hanging.
When every attempted lane rejects the request itself with the same 4xx status,
that error SHALL carry the upstream status and a redacted, truncated upstream
message. In every other case it SHALL be HTTP 503 of type
`all_backends_failed` listing each lane's identity, upstream status and reason,
with a `Retry-After` for the earliest known probe of a cooled lane, and MUST NOT
carry upstream text. Both protocol surfaces SHALL preserve the status and
message, streaming or not. The failure's audit row SHALL record the
passed-through status or the most frequent lane reason, never upstream text. A
request body that is not valid JSON SHALL be rejected with HTTP 400 before
routing.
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

#### Scenario: Slow first byte falls through

- **WHEN** a streaming lane produces no usable output within the first-byte
  window
- **THEN** the request is retried on the next lane and the client stream carries
  the successful lane's output

#### Scenario: A committed stream still accounts after client disconnect

- **WHEN** a client disconnects after a streaming lane has committed
- **THEN** already-buffered SSE events are still parsed for usage and the
  request finalizes once with the observed usage and cost information

#### Scenario: Oversized SSE lines and blocked clients stay bounded

- **WHEN** an upstream sends an SSE line longer than 1 MiB or the client stops
  reading until the relay channel fills
- **THEN** the oversized line is discarded or the stream terminates, and the
  total deadline still ends the relay without retaining unbounded line data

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

#### Scenario: Unanimous request error passes through

- **WHEN** every lane of a route answers HTTP 400 with the message "bad tool"
- **THEN** the client receives HTTP 400 with a message containing "bad tool" on
  either protocol surface, and the audit row's error code is the dominant
  attempt reason `soft_fail`

#### Scenario: Exhausted chain reports lanes and Retry-After

- **WHEN** both lanes of a route answer HTTP 429
- **THEN** the client receives HTTP 503 of type `all_backends_failed` with a
  two-entry `lanes` array and a `Retry-After` header, and the audit row's error
  code is `exhausted`

#### Scenario: Malformed JSON is rejected before routing

- **WHEN** a client posts a body that is not valid JSON to either protocol
  surface
- **THEN** it receives HTTP 400 and no upstream is contacted
