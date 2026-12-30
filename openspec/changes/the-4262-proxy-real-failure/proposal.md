# Return the real upstream failure from the model proxy

Linear: THE-4262

## Why

An exhausted route always answered `503 all backends failed`, whatever the
lanes said. A request every provider rejected with a 400 looked like a
retryable outage, a rate-limited route gave no hint when to retry, and
malformed JSON was dispatched to the first route.

## What changes

- Pass the upstream status and a redacted, truncated message through when every
  lane rejects the request with the same 4xx.
- Otherwise answer 503 `all_backends_failed` with a `lanes` array and a
  `Retry-After` for the earliest known probe of a cooled lane.
- Keep the status and message on the Anthropic surface, streaming included.
- Reject a body that is not valid JSON with 400 before routing.
- Record the passed-through status or the dominant lane reason in the audit
  row's `error_code` instead of a fixed `503`.
