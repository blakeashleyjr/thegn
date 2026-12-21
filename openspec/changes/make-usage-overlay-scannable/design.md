# Design — scannable usage dashboard

## Dashboard model

The overlay has Overview, Providers, and History tabs. Overview uses one
selectable row per account, globally sorted by peak percentage; loading and
unavailable accounts follow reporting accounts. Providers retains configured
provider grouping. History shows quota windows separately from usage, token,
and cost series, labels available history and limit graphs, and compares only
compatible units. Each tab keeps the active account, time range, source, and
freshness visible.

The shared `usage_view::build` model supplies names, tones, forecasts, and
worst-first account ordering. Account expansion reveals all windows, trends,
and identity facts, including the full credential home. The collapsed row uses
an abbreviated home. Stable account identity carries selection and expansion
through refreshes. Token rollup remains host-wide, collapsed by default, and
can reveal its model breakdown without mixing token totals with quota or cost.

History remains useful when no forecast can be computed. A window graph can
show available samples and its limit independently of an exhaustion forecast.

## Snapshot surface

`usage.snapshot` is a read-scoped catalog verb projected through supported
control surfaces with remote parity decided under THE-98. `thegn usage --json`
projects the latest cached accounts, windows, tokens, state, and freshness.
Neither read invokes gather or a provider fetch. The payload excludes
credentials and transcript/session contents while documenting account emails,
organization names, plans, and credential-home paths as private metadata.

## Codex source

An admitted local Codex home may provide quota windows and cumulative token
counters from its latest `token_count` rollout event without network consent.
Windows without an explicit usage percentage are unknown. Prompts and
responses are never projected. The app-server remains an optional live source
behind `[usage] allow_network`; Codex credential files are never read.

## Verification gates

Tests cover global ordering, expansion and refresh preservation, tab and mouse
navigation, token expansion, narrow rendering, cache-only snapshot scope,
multiple Codex homes, duplicate sessions, stale or partial data, and collection
errors. MacOS modal navigation/width verification and affected e2e snapshots
remain delivery gates until explicitly recorded as complete.
