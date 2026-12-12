# Design

`thegn_core::proxy::export::AnalyticsRowV1` is a pure serialization model over
the existing metadata-only request receipt. Each row carries schema version 1,
the persisted usage row ID supplied by its caller, attribution, usage counters,
cost source, outcome and timing. It contains no prompt, message, tool, or
response content. The type performs no database reads and creates no network
connection, queue, or sink.

Rows must be loaded from persistence so the serializer can use the canonical
SQLite request ID; unpersisted rows cannot be exported. The caller must still
authorize/scope rows before serialization. Unknown cost serializes as JSON null. Failed requests are
marked partial. The current storage model has no tariff revision or correction
link, so those fields are null in this slice; this must not be presented as a
historically priced or corrected ledger.

JSONL readers can parse each line as one `AnalyticsRowV1`. Future changes must
add a new version or remain backward compatible. Parquet physical types and
OTLP semantic-convention mappings are not qualified here.
