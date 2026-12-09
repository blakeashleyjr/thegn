# Usage tracker source review

Review date: 2026-12-09. This is a product and source review, not a legal
opinion. Provider terms and interfaces can change; revisit this finding when
those documents change.

## Anthropic / Claude

Claude Code documents a status-line JSON input on stdin. After the first API
response, `rate_limits.five_hour` and `rate_limits.seven_day` can each include
`used_percentage` and `resets_at`; either window can be absent and expired
windows are removed. The tracker reads this documented snapshot from
`<CLAUDE_CONFIG_DIR>/.thegn/claude-statusline.json` (or the default Claude home)
and does not inspect `.credentials.json` when that snapshot is usable. Users
can configure their existing status-line command to save the same JSON input
at that path. Missing, unsupported, malformed, and fully expired snapshots
produce unknown headroom.

The previous OAuth fallback remains available only when the user explicitly
confirms the overlay warning and turns on `[usage] allow_network`. It sends the
saved token to `https://api.anthropic.com/api/oauth/usage` once per usage poll
(at least 60 seconds apart). Anthropic says subscription OAuth is intended for
native Anthropic apps, directs developers building products that interact with
Claude to API-key authentication, and does not permit third parties to offer
Claude.ai login or route subscription credentials on users' behalf. This
fallback is unsupported; consent does not make it a documented integration.

Sources: [Claude Code status-line input and rate-limit fields](https://code.claude.com/docs/en/statusline#available-data),
[Claude Code authentication and credential use](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use).

## Google / Antigravity

Google publishes quota information for Gemini Code Assist and explains that
Antigravity CLI is the replacement for consumer Gemini CLI tiers, but this
review found no documented Antigravity account-quota RPC for third-party tools.
The tracker still uses Antigravity's local OAuth token with Google's
`v1internal:retrieveUserQuotaSummary` endpoint. That internal interface is
undocumented and version-sensitive, so it remains behind `[usage]
allow_network` consent. A missing token, failed request, or unrecognized
response produces unknown headroom; the tracker does not treat a missing
snapshot as zero usage.

Sources: [Google Cloud Gemini Code Assist quotas](https://docs.cloud.google.com/gemini/docs/quotas),
[Google's Gemini CLI to Antigravity CLI transition](https://developers.googleblog.com/an-important-update-transitioning-gemini-cli-to-antigravity-cli/).

## OpenAI / Codex

When `[usage] allow_network` is on, the tracker invokes the user's local
`codex app-server` with the selected `CODEX_HOME` and calls the documented
`account/rateLimits/read` RPC. It maps
`rateLimitsByLimitId.codex` primary and secondary windows from `usedPercent`,
`windowDurationMins`, and `resetsAt`. It does not read Codex credential files
or call OpenAI endpoints itself. A missing installation, signed-out local
session, or unusable response produces unknown headroom. The existing rollout
JSONL parser is no longer a quota source.

OpenAI documents app-server authentication for local and open-source
applications, but says it has never been permitted for commercial or hosted
services. This integration is limited to the local app-server subprocess and
must not be used as hosted-service authentication. OpenAI API rate-limit
headers describe API usage and are not a substitute for ChatGPT-plan Codex
quota. Initial agent selection may use an eligible unknown backend after all
known headroom candidates; a waited quota retry still requires known headroom.

Sources: [Codex App Server rate limits](https://learn.chatgpt.com/docs/app-server#6-rate-limits-chatgpt),
[App Server authentication scope](https://learn.chatgpt.com/docs/app-server#auth-endpoints),
[OpenAI API rate limits and headers](https://developers.openai.com/api/docs/guides/rate-limits).
