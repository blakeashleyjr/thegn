# Model gateway multimodal entry criteria

Decision record for THE-2299 · 11 December 2026

## Decision

Keep Realtime, model-gateway speech operations, image operations and provider
tool actions out of the advertised gateway surface. Prototype one narrowly
scoped image-input path only after the image owner and gateway owners accept
the gates below. Do not add an endpoint, advertise compatibility or route
first-party dictation through the model gateway as part of this decision.

The current first-party dictation/data-plane work is [THE-1510](https://linear.app/example/issue/THE-1510/first-party-dictation-with-embedded-whisper-and-http-providers),
with [THE-1511–THE-1515](../../openspec/changes/add-voice-mode/proposal.md). It already
owns capture, HTTP multipart STT, provider credentials, cancellation and
transcript delivery. Its proposal explicitly excludes provider WebSockets.
Keep that path independent while its owners decide whether shared metering or
transport components are useful; gateway ownership does not transfer to that
track.

## Candidate decisions

| Candidate and caller/workflow | Required provider capability | Decision |
| --- | --- | --- |
| **Image input:** a Claude Code or Codex turn submits a screenshot or other image for visual inspection. The repo has no first-party image capture or image authoring caller; this is a harness-originated request candidate. | Native operation support for the exact ingress protocol; image media types and URL/base64 forms; bounded request parsing; model-specific image sizing; image token/fee reporting; retention and region evidence. Cross-protocol mapping must preserve order and image references or reject before dispatch. | **Prototype candidate, gated.** Use explicit image-bearing native requests only. Keep unknown image representations unsupported and do not fetch caller URLs. Demand is not yet evidenced by a repository fixture or production caller. |
| **Image generation:** a user asks an agent to create an image. | Generation operation, output MIME/dimensions/bytes limits, moderation/error contract, output usage and tariff, retention/deletion terms, and safe handling of returned URLs or binary data. | **Defer.** No first-party caller or operation fixture is present. Image generation is a distinct billable operation, not implied by image-input support. |
| **Speech to text:** the user invokes `thegn voice` dictation; command adapters or the configured HTTP multipart provider turn a WAV into text for the existing pane paste path. | For the existing voice path: multipart WAV, model/language fields, bounded JSON text reply, credential resolution, deadline, cancellation, and explicit billing for repeated previews. A gateway route would additionally need a typed audio operation and terminal usage mapping. | **Defer gateway integration; coordinate with THE-1510.** The existing voice path already specifies and implements its own data plane. Keep it the owner of capture, repeated preview billing and transcript delivery. |
| **Realtime speech/session:** a future live voice agent streams microphone audio and receives speech or text while the user interrupts, changes focus or disconnects. No such gateway caller exists in this checkout. | Long-lived bidirectional session transport; negotiated codec/sample rate; VAD/turn boundaries; session ownership and expiry; concurrent stream/session caps; resumability rules; cancellation acknowledgement; session and per-event pricing/usage; terminal or reconciled usage. | **Defer.** Separate session lifetime and unknown-charge exposure from one-shot STT. No WebSocket/WebRTC delivery or compatibility is qualified. |
| **Realtime tool actions:** a live agent invokes search, fetch, or other actions while speaking. | Correlated tool-call/result events; bounded action count and result bytes; explicit authorization and confirmation for side effects; cancellation race semantics; per-action fees and attribution; replay/idempotency rules. | **Defer to tool qualification.** Tool execution and permissions remain with the harness/sandbox. Provider-side tools require the separate authorization and accounting contract in THE-2295; streaming does not grant action authority. |

The gateway's current native protocols are JSON/SSE request paths. The model
gateway RFC explicitly leaves Realtime, STT and image generation for separate
transport, lifetime, content/privacy and metering design. The first-party voice
track is a distinct existing data plane, not evidence that a gateway transport
is qualified.

### Initial compatibility matrix

These rows record the evidence state at this decision, not a capability claim.
“Unqualified” means route admission and documentation must not advertise the
operation.

| Caller or lane | Existing protocol surface | Image input | Realtime audio | Gateway STT | Evidence/owner |
| --- | --- | --- | --- | --- | --- |
| Claude Code → Anthropic lane | Native Messages; streaming qualification is a separate v0 gate | Unqualified; protocol owner must add pinned image fixtures and capability evidence | Unqualified | Unqualified | No image/audio fixtures found; gateway protocol owner |
| Codex → OpenAI lane | Native Responses is a separate v0 gate | Unqualified; preserve native request shape only after fixtures and tariff evidence | Unqualified | Unqualified | No image/audio fixtures found; gateway protocol owner |
| Harness → OpenRouter lane | Protocol and ultimate provider are independently qualified | Unqualified; ultimate provider, region, tariff and retention must be identified | Unqualified | Unqualified | No modality matrix found; gateway provider/protocol owners |
| Harness → configured Ollama lane | Local OpenAI-compatible Chat does not imply Responses or multimodal support | Unqualified per server/model revision | Unqualified | Unqualified | No modality matrix found; gateway provider/protocol owners |
| `thegn voice` → configured HTTP STT service | Existing voice-owned multipart WAV request, outside the model gateway | Not applicable | Provider WebSockets excluded from THE-1510 proposal | Existing voice path only; no gateway route | THE-1510 voice/data-plane maintainers |

No entry in this matrix is upgraded by provider marketing or a registered
route. Qualification requires the fixtures and owner evidence in the gates
below.

## Gated prototype proposal: native image input

Start with a fake upstream and synthetic fixtures. Exercise one image-bearing
native request at a time, with a configurable hard request-byte cap, a hard
decoded pixel cap, an allowlist of image media types and a per-request image
count cap. Reject oversized, malformed, unsupported, or remotely referenced
images before provider dispatch. Do not download URLs, resize, transcode,
redact, OCR, log or persist image content in the prototype. These are proposed
limits to be selected and proved by the implementation owner; existing model
proxy body parsing does not establish an image-safe cap.

Admission must authenticate and apply privacy/region policy before parsing
image content beyond what is necessary to enforce limits. Quote the selected
provider's operation-specific image liability using a tariff or conservative
provider-enforced bound, reserve it durably before dispatch, and refuse hard
budget admission if either bound or tariff is unknown. A dispatch that may have
reached the provider but has no trustworthy terminal usage keeps its maximum
exposure held (or accounts the conservative bound) through restart and
reconciliation. Never infer zero usage from cancellation or client disconnect.

Image content stays in memory for the request and is excluded from default
logs, diagnostics, traces, crash messages and fixtures. Persist only opaque
request/attempt IDs, media type, byte and pixel counts, policy/catalog/tariff
revisions, outcome and usage provenance. No transcript/content retention is
enabled by this prototype. Any future retention requires a separate explicit
grant, TTL, scoped access and deletion contract.

Audio is not in this prototype. If a later gateway audio prototype is proposed,
it must cap duration, encoded bytes, sample rate/channels and concurrent
requests before dispatch; explicitly disclose repeated-preview billing; and
apply the same privacy and durable-unknown-usage rules. For a long-lived
Realtime session, admission additionally reserves a bounded maximum session
duration, event/audio bytes, action count and cost. Every terminal path (normal
close, provider error, timeout, client cancellation, process restart and lost
terminal usage) must either settle a trustworthy receipt or retain/reconcile
the conservative hold. An ended client socket alone is not terminal billing
evidence.

## Ownership, compatibility and promotion gates

| Decision area | Owner | Required evidence before go |
| --- | --- | --- |
| Image request shape and provider feature matrix | Model gateway protocol owner with image caller owner | Version-pinned harness fixtures for image order, MIME, URL/base64, malformed and over-cap inputs; supported/unsupported/unverified rows per provider, model revision, ingress protocol and image form. No URL fetch; unsupported cases make zero upstream calls. |
| Price, reservation, terminal usage and unknown liability | Model gateway accounting owner | Operation-specific tariff source/revision and image-size quote; tests/fixtures for known usage, missing usage, disconnect after dispatch, provider failure, restart and idempotent reconciliation. Unknown liability remains visible and blocks further hard-budget admission when its bound cannot be defended. |
| Content privacy, retention and region | Model gateway data owner | Prove image bytes are absent from default logs/traces/errors and disk; document provider retention and region for each compatibility row. Any content storage stays disabled absent an explicit approved policy. |
| STT data-plane coordination | THE-1510 voice/data-plane maintainers and gateway protocol owner | Agree whether any typed operation, usage receipt or transport component is shared. Preserve THE-1510 ownership of microphone capture, voice settings, cancellation and transcript paste unless a separate accepted change transfers it. |
| Tool actions and live session compatibility | Tool owner (THE-2295) and model gateway protocol owner | Version-pinned client/provider matrix for session lifecycle and every advertised event/action; cancellation and side-effect race fixtures; per-action authorization and bounded liability. No action executes solely because its event arrived over Realtime. |

**Go** only when a concrete caller is named, its representative payload and
failure fixtures exist, each compatibility row is classified, all privacy and
budget gates pass, and a separate delivery issue accepts the scope and owners.
The compatibility matrix must identify harness/version, ingress operation,
provider/model revision, content form, terminal usage behavior and tested
failure cases. **Stop** on unbounded content/session input, unavailable
retention or price evidence for a required policy, missing terminal usage with
no defensible upper bound, cancellation that leaves untracked spend, or a
fixture that silently drops or changes image/audio/tool semantics. Until then,
no endpoint or provider capability is advertised.

## Evidence and unsupported cases

Evidence was reviewed at commit `19e000f5a7704aeb293e710cd42bc429c37f3c15`.
Source anchors: `docs/rfcs/model-gateway.md` §§5–10;
`openspec/changes/add-voice-mode/{proposal.md,design.md,tasks.md}`;
`openspec/changes/add-voice-mode/specs/voice/spec.md`;
`docs/help/voice.md`; `crates/thegn-voice/src/{capture.rs,lib.rs}`; and
`crates/thegn-proxy/src/{server.rs,router.rs}`. A read-only search used:
`rg -n -i 'realtime|speech|STT|data-plane|image|usage' docs/rfcs/model-gateway.md openspec/changes/add-voice-mode docs/help/voice.md crates/thegn-voice crates/thegn-proxy`.

The voice contract provides concrete representative dimensions: 16 kHz mono
audio, up to 300 seconds, overlapping eight-second preview windows with a
one-second step, multipart WAV for HTTP, and a JSON text response capped at
1 MiB. At 16-bit PCM, 300 seconds is 9.6 MB before WAV/container overhead;
the HTTP path's actual encoded request cap is not specified in the cited help
contract. This is evidence for voice-path limits, not proof of a model-gateway
audio request contract. The gateway's current `server.rs` HTTP test helper
reads a declared content length but does not establish a production image
body/dimension limit.

The cited repository sources contain no model-gateway image caller fixture,
image-size/dimension policy, image price/usage matrix, Realtime provider
fixture, or compatibility matrix for image/audio operations. Physical voice
capture and platform release acceptance also remain open in
`openspec/changes/add-voice-mode/tasks.md`. Those are unsupported cases; this
record does not claim runtime qualification or tracker-owner approval.
