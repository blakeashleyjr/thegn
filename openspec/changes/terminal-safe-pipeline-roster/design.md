# Design — terminal-safe pipeline roster

The roster keeps canonical identities unchanged for lookup and authorization.
Admission rejects controls, format characters, non-NFC identities, and
over-limit values. Session import inspects legacy rows before writing; invalid
identity keys are reported and left intact in the source database.

Human renderers apply bounded display cells at their final boundary. Reports
remain multiline only on LF, quote each shown line within a 40-cell physical
row, and use a distinct omission row. Notes render as bounded one-line entries.
JSON preserves machine fields and adds per-field safe text, shown width, and
clipping metadata. The shared log formatter neutralizes dynamic controls after
secret redaction.

This work leaves the SQLite schema and machine identity keys unchanged. The
remaining concern is proving all secondary UI and notification sinks share the
same boundary policy; central build and test verification is still required.
