### Requirement: Azure OpenAI Chat Completions lanes use native endpoint and auth

The model proxy SHALL support an explicit `azure-openai` provider kind for the
deployment-scoped Chat Completions operation. The provider SHALL require an
HTTPS endpoint, a non-empty API version, and an API key SecretRef. Requests
SHALL target `/openai/deployments/{deployment}/chat/completions` with the
configured `api-version` query parameter and send the key in the `api-key`
header. The proxy SHALL NOT log or expose the key. Streaming SHALL use the
existing OpenAI-compatible SSE relay. This operation SHALL NOT imply support
for other Azure operations or verified account, region, or retention claims.

- **WHEN** a configured Azure Chat Completions lane dispatches a request
- **THEN** the proxy uses the deployment-scoped path, configured API version,
  and `api-key` authentication, and relays the normalized response or stream
- **WHEN** the Azure API version, HTTPS endpoint, or API key SecretRef is absent
- **THEN** configuration validation rejects the lane before transmission
