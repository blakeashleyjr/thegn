# Add the Azure OpenAI Chat Completions wire adapter

This change adds one explicit provider lane for Azure OpenAI's deployment-scoped
Chat Completions operation. It uses a configured REST API version and sends the
configured SecretRef value in the `api-key` header. It reuses OpenAI Chat
Completions request, response, and SSE shapes.

This is an operation-level adapter slice. It does not qualify account or region
identity, data retention, workload identity or token renewal, signed requests,
rate or price evidence, usage receipts, or Azure operations beyond Chat
Completions. Such lanes must not be treated as satisfying those capabilities.
