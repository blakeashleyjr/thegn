## ADDED Requirements

### Requirement: Client policy config is local and reloadable

The `[client]` config SHALL contain an empty-by-default `host_label` and a
`report_presence` setting that defaults to `true`. Setting
`report_presence = false` SHALL stop idle and locked presence reports when the
presence consumer lands; the config-only implementation does not enforce this
setting. Client scope changes SHALL be available from the newly published
config after reload without rebuilding plugin or automation workers.

The eight scope defaults SHALL match the parent issue THE-2819. Verification
against its authoritative table remains a prerequisite for delivery.
