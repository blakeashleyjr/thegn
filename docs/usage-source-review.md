# Usage tracker source review

Review date: 2026-12-09. This is a product and source review, not a legal
opinion. Provider terms and interfaces can change; this finding should be
revisited when those documents change.

## Anthropic / Claude

The tracker reads the locally stored Claude OAuth token and sends it to
`https://api.anthropic.com/api/oauth/usage`. This endpoint is not in Anthropic's
published Claude API documentation, and the tracker has no documented local
source for Claude account windows. Anthropic's current Claude Code compliance
documentation says subscription OAuth is intended for native Anthropic apps,
directs developers building products that interact with Claude to API-key
authentication, and says third-party developers may not collect, store, or
intermediate Claude.ai credentials or session tokens. The current tracker does
not store the token, but does read and transmit it; consent does not establish
that this is a supported integration.

Claude Code exposes usage information for the user in its `/usage` interface,
but no documented machine-readable interface for retrieving account windows
was found. Until Anthropic publishes one, Claude live usage stays disabled by
default. The user must separately enable `[usage] allow_network`, and the
overlay confirmation now names the undocumented endpoint, the token transfer,
and Anthropic's restriction before any credential read. Without consent, the
tracker reports usage as unknown/unavailable and agent routing may choose an
unknown backend in configured order.

Sources: [Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance),
[Anthropic Legal Center](https://www.anthropic.com/legal),
[Claude Code commands](https://code.claude.com/docs/en/commands).

## OpenAI / Codex

The tracker does not read a Codex login token and makes no OpenAI request. It
reads the newest local Codex rollout file and parses its `rate_limits` record,
which thegn's source documents as the same snapshot the Codex `/status` surface
shows. OpenAI's Codex CLI documentation describes `/status` and rate-limit
status-line items, but does not document a machine-readable interface to query
the subscription window. OpenAI documents rate-limit response headers for
requests made to the OpenAI API; those headers describe API request limits and
do not provide a source for ChatGPT-plan Codex subscription windows. OpenAI's
Terms prohibit automated extraction of service data or output. The on-disk
rollout schema is a local implementation detail, not a documented usage API;
this implementation remains offline and does not query OpenAI. The Terms do
not expressly address reading locally written usage metadata, so this review
does not conclude that the current local parser is covered by an explicit
permission.

If no usable rollout snapshot is available, Codex headroom is unknown. Routing
now preserves configured backend order for unknown headroom instead of
refusing to run, while still skipping backends known to be exhausted. No Codex
credential opt-in is needed because no login token is read.

Sources: [OpenAI Terms of Use](https://openai.com/policies/terms-of-use/),
[OpenAI API rate limits and headers](https://developers.openai.com/api/docs/guides/rate-limits),
[OpenAI Codex CLI status and rate-limit controls](https://developers.openai.com/codex/cli/slash-commands).
