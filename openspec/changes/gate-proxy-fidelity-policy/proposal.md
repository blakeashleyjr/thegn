# Gate proxy reuse and compression by scoped fidelity policy

## Why

The proxy has pure cache-identity and context-transform helpers, but its
handlers still dispatch every request upstream. The helpers also need to
preserve provider-significant order, distinguish terminal output from ordinary
content, and disclose when transformed originals are unavailable.

## What changes

- Keep exact reuse disabled unless the verified caller scope explicitly opts
  in and all request, tool, provider, model, policy, and transform identity is
  qualified.
- Bind derived responses to source transcripts and live authorization scopes;
  fence lookup and publication against purge and revocation.
- Apply compression at dispatch, disclose complete-context token bounds and
  ceiling outcomes, and preserve tool pairing plus opaque signed bytes.
- Record cache-hit origin and zero upstream charge, and explain when original
  content is unavailable for reversal.

## Delivery state

This change remains active. The current implementation contains pure identity
and transformation helpers only; runtime policy, derived-entry lifecycle,
dispatch integration, receipts, and gateway fixtures remain outstanding.
