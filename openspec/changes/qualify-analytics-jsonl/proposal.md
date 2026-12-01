# Qualify analytics JSONL rows

Add a versioned, metadata-only JSONL row contract as the first export
qualification slice for model-proxy accounting. This does not enable a sink;
callers must perform authorization and scope selection before constructing a
row. The contract preserves a canonical usage ID and makes incomplete or
unknown receipts explicit.

Parquet/DuckDB readers, OTLP/Langfuse delivery, scoped admin projections,
durable queue retention, deletion, and historical tariff revisions remain
follow-up work.
