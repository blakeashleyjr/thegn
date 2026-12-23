# CI Inspection

## Purpose

thegn surfaces CI/CD pipeline state — run history, job/step drilldown, and logs
with jump-to-failure — across providers through a provider-agnostic model. CI is a
separate axis from the forge: the `CiProvider` trait is a sibling of the forge
trait, providers degrade native-API → CLI → unavailable, and the whole layer is
AI-free.

## Requirements

### Requirement: Provider-agnostic run/job/step/log model

CI SHALL be modeled as a normalized `run → job → step → log` shape behind a `CiProvider` trait, and each provider MUST degrade native-API → CLI → unavailable, with mutating operations capability-gated.

#### Scenario: Provider lacks native API

- **WHEN** a provider has no native API available but a CLI is present
- **THEN** the provider serves runs/jobs/logs via the CLI

#### Scenario: Mutation not supported

- **WHEN** a trigger/rerun/cancel is requested on a provider that does not declare
  the capability
- **THEN** the mutation is refused rather than attempted

#### Scenario: GitLab pipeline creation lacks an explicit ref contract

- **WHEN** a GitLab trigger is requested
- **THEN** the provider refuses it before any request until the API accepts an
  explicit validated ref and correctly structured inputs
- **AND** GitLab does not advertise trigger support to callers

#### Scenario: GitHub workflow trigger support is unknown

- **WHEN** workflow discovery reports only workflow state without trigger evidence
- **THEN** the workflow is not presented as dispatchable
- **AND** callers do not infer `workflow_dispatch` support from an active state

#### Scenario: GitLab retry has no eligible jobs or incomplete job evidence

- **WHEN** a failed-or-canceled retry is requested for a GitLab pipeline
- **AND** the complete job list contains no failed or canceled jobs, or the job
  evidence is incomplete or contains malformed rows
- **THEN** the provider refuses the retry before sending the mutation request
- **AND** a complete successful pipeline is not submitted as a retry

### Requirement: GitLab job listing marks partial evidence incomplete

GitLab run detail SHALL page the pipeline's jobs within page, row, byte and
time budgets and SHALL mark the detail incomplete when any budget stops the
listing after usable job-page evidence has been collected. A first-page byte
or deadline cut, before any job-page evidence is available, SHALL remain an
error. A time-budget cut MUST report the effective page budget, preserving
fractional seconds. The row budget counts every provider row, including a
repeated id, while repeated ids are omitted from displayed jobs and the
malformed-row count. Because GitLab pages by offset, a job id already seen on
an earlier page SHALL be skipped and the detail marked incomplete rather than
failing; a duplicate id within one page is a malformed response.

#### Scenario: The job list shifts while it is paged

- **WHEN** a later job page repeats a job id from an earlier page
- **THEN** the detail shows each job once and is marked incomplete
- **AND** a retry that needs complete job evidence is refused

#### Scenario: A shorter operation deadline cuts the job list

- **WHEN** an operation deadline shorter than the detail deadline stops the
  job pages after the first page
- **THEN** the incomplete reason names the shorter budget with its available
  fractional-second precision

### Requirement: CI mutations from the checks surface

The checks surface and searchable command palette SHALL offer workflow trigger,
run rerun and run cancellation. Every operation MUST remain bound to the
displayed worktree and selected workflow or run, show its target before sending,
use the `ci-control.v1` permission and provider capability checks, validate
workflow inputs through the shared CI validator, and refresh only rows for the
affected run.

#### Scenario: A provider cannot trigger workflows

- **WHEN** the selected provider does not advertise trigger capability
- **THEN** trigger is unavailable with a reason and no mutation is sent

#### Scenario: The displayed target becomes stale

- **WHEN** the sidebar selection or selected run changes while a mutation is
  pending
- **THEN** its result remains bound to the original worktree and run, and a
  refresh cannot replace unrelated rows

### Requirement: CI rollup in the panel and statusbar

CI state SHALL appear as a panel `Ci` section (recent runs + per-run state + summary chip) and a statusbar badge that is red on failure, amber while running, and silent when green.

#### Scenario: A run is failing

- **WHEN** the latest CI run has failures
- **THEN** the statusbar shows a red CI badge and the panel section reflects the
  failure

#### Scenario: Cancelled and skipped runs are marked in the summary

- **WHEN** the latest run for a workflow is cancelled or skipped
- **THEN** the CI panel summary marks its count with the cancelled glyph

#### Scenario: Find CI actions in the command palette

- **WHEN** the user searches the command palette for a CI run action such as
  trigger, rerun, retry, or cancel
- **THEN** the CI runs panel is offered as the entry point to the selected run
  and its available actions

#### Scenario: Trigger the selected workflow from the CI screen

- **WHEN** the user presses `t` on a visible CI run in the panel or CI run list
- **THEN** the selected run's workflow is triggered for the active worktree
  using provider defaults
- **AND** the workflow target remains visible while the action runs
- **AND** unavailable providers and invalid or unsupported workflows report an
  error without sending a mutation request

### Requirement: CI refresh runs off the event loop

CI cache refresh SHALL run off-loop (`spawn_blocking` + channel + `TerminalWaker`) on switch and on a bounded interval, writing the `ci_runs_cache`, preserving the ~0% idle invariant. Every successful complete provider fetch SHALL advance the cache freshness timestamp, even when its branch and payload match the stored row.

#### Scenario: Background CI poll

- **WHEN** CI data is refreshed
- **THEN** it runs off-loop and wakes the loop only with new data, adding no
  polling timeout

#### Scenario: An unchanged run list is revalidated

- **WHEN** a complete provider fetch returns the same branch and run payload
  after the cached row expires
- **THEN** the cache row receives a fresh `fetched_at` timestamp
- **AND** a read within the configured TTL does not trigger another fetch

### Requirement: "Why did it fail" is AI-free

Failure explanation SHALL be a log scan that marks the first failure line
(error markers / exit codes / panics), with no LLM involvement. The same
deterministic marker SHALL anchor the redacted log excerpt handed to the
agent-task engine and reported in the `ci.logs` capability payload — the
optional agent handoff consumes the scan's output and never replaces it.

#### Scenario: First-failure marker

- **WHEN** the user views a failed run's log
- **THEN** a "first failure at line N" marker is shown from a deterministic
  scan

#### Scenario: The excerpt is anchored on the marker

- **WHEN** a `pr_ci_failure` task prompt or a `ci.logs` payload is built for a
  failed job
- **THEN** its excerpt window and reported failure line come from the same
  deterministic scan

### Requirement: The CI provider is a sync, object-safe seam

`CiProvider` SHALL use plain `&self` methods (every implementation is process-bound), SHALL implement `Probe` and report its `CiSystem`, and provider selection SHALL return `Box<dyn CiProvider>` — no delegation enum and no runtime handle at call sites.

#### Scenario: A CI call from a blocking thread

- **WHEN** the host fetches runs from `spawn_blocking`
- **THEN** it calls the provider directly with no `block_on`

### Requirement: CI subprocesses require shared process-tree supervision

CLI-backed CI operations SHALL use the shared bounded subprocess runner. A
platform without process-tree termination support SHALL refuse the operation
before spawning a provider process; it MUST NOT fall back to direct-child-only
termination.

#### Scenario: Process-tree supervision is unavailable

- **WHEN** a CLI-backed CI operation is requested on a platform where the
  shared runner cannot terminate the complete process tree
- **THEN** the operation returns an explicit unsupported error before spawn
- **AND** no provider process is started

### Requirement: CI run JSON reports degraded provider results

`thegn ci runs --json` SHALL emit a JSON array when the provider returns a
complete run list. On a provider error it SHALL emit a JSON error object; when
the provider returns malformed rows it SHALL emit an error object containing
`discarded_rows`. Both degraded outcomes SHALL retain exit code 0.

#### Scenario: Provider returns malformed rows

- **WHEN** `thegn ci runs --json` receives a partial run list
- **THEN** stdout contains a JSON error object with `discarded_rows` and the
  command exits 0

### Requirement: Provider response diagnostics are value-free

CI provider error diagnostics SHALL NOT interpolate raw provider response
values. When a provider detail response has a missing, non-numeric, or otherwise
invalid identifier or required field, the provider SHALL return a value-free
malformed-response diagnostic so configured token material cannot appear in
error text or logs.

#### Scenario: Malformed provider detail identifier

- **WHEN** a GitHub or GitLab detail response carries a non-numeric identifier
  value
- **THEN** the provider returns a malformed-response error without the raw
  identifier value

### Requirement: Daemon CI run reads keep the shared run cache whole

The daemon `ci.runs` route SHALL ask the provider for at least `[ci] max_runs`
runs whenever its reply may replace the shared repo/branch run cache row, and
SHALL apply a smaller requested `limit` to the reply only. A detached HEAD SHALL
be treated as an unknown branch: the provider list is not filtered by a branch
named `HEAD`.

#### Scenario: A small limit does not shrink the cached run list

- **WHEN** `ci.runs` is called with `limit=1` and the provider is consulted
- **THEN** the reply carries one run and the shared cache row keeps up to
  `[ci] max_runs` runs

#### Scenario: A detached HEAD lists runs without a branch filter

- **WHEN** `ci.runs` is called for a worktree whose HEAD is detached
- **THEN** the provider is asked for the repository's runs with no branch filter

### Requirement: Failing job logs are a cached first-class resource

When a CI run reaches a terminal failed state, thegn SHALL fetch and cache the
failing jobs' log tails off the event loop (bounded by `[ci] log_tail_lines`
and a `[ci] log_cache_runs` retention count, `0` disabling the cache), and
every log consumer — the drill overlay, `thegn ci logs` (with `ci log` as a
compatibility alias), and the control/MCP surfaces — SHALL serve a terminal
run's log from the cache without fetching log text again when a trusted attempt
identity is already available. When the caller has no trusted attempt identity,
it MUST resolve run detail before the cache lookup; failed or incomplete
identity resolution is a cache miss, and the detail and log fetch MUST use the
same provider and context snapshot. A cache miss for an in-flight or uncached
job MAY fall through to a live provider fetch on the TUI/CLI paths; retention
MUST evict oldest-run logs per worktree so the table stays bounded. Completed
ingestion state SHALL be scoped to the worktree's provider context and
invalidated when a context switch purges its cached logs, so one provider
context never suppresses ingestion for another or for an unknown context.

#### Scenario: A run fails and its log is cached once

- **WHEN** the off-loop CI refresh observes a run transition to a terminal
  failed state
- **THEN** the failing jobs' log tails are fetched via the `CiProvider` seam,
  written under the observed attempt key, and subsequent reads with that
  trusted attempt identity are served from cache without fetching log text

#### Scenario: A run with many failing jobs is ingested across refreshes

- **WHEN** a failed run has more failing jobs than one refresh fetches logs for
- **THEN** the run is not recorded as fully ingested, and a later refresh
  fetches the remaining failing jobs' logs without refetching cached ones

#### Scenario: Retention bounds the cache

- **WHEN** logs for more than `log_cache_runs` failed runs of one worktree
  have been cached
- **THEN** the oldest runs' log rows are evicted on write

#### Scenario: A provider-context switch reopens completed ingestion

- **WHEN** a failed run's logs were fully ingested under one provider context
  and a later run-cache write for a different context purges those logs
- **THEN** a subsequent refresh fetches and caches the failing job logs under
  the new context, including when the context later switches back

### Requirement: CI detail log drills report bounded results honestly

The interactive failed-job log drill SHALL serve cached logs even after its
provider-fetch deadline, inspect no more than 16 failed jobs, and summarize how
many logs were served out of the full failed-job count whenever the result is
incomplete because of the deadline, job limit, or failed fetch.

#### Scenario: Cached jobs remain served after the fetch deadline

- **WHEN** the provider-fetch deadline has passed but some failed-job logs are
  cached
- **THEN** those cached logs are served and the summary counts them as served

#### Scenario: The failed-job list exceeds the drill cap

- **WHEN** a run has more than 16 failed jobs
- **THEN** at most 16 are inspected and the summary reports the served count
  against the full failed-job count and identifies the job limit

#### Scenario: The drill reports a partial log batch

- **WHEN** the drill's log-fetch budget is exhausted before all failed-job
  excerpts are loaded
- **THEN** the drill identifies the batch as partial and reports how many of
  the failed jobs were loaded, including when one or more excerpts were loaded
- **AND** the loaded excerpts and their job log lines remain visible

#### Scenario: Logs from separate run attempts stay distinct

- **WHEN** logs for two provider attempts of the same run and job are cached
- **THEN** each attempt is stored under its own cache identity
- **AND** a lookup for either attempt returns only that attempt's log

#### Scenario: Identity lookup fails closed

- **WHEN** run detail fails or does not include the requested job
- **THEN** the log request does not read or write the unknown-attempt cache key
- **AND** it may show a live log with the identity warning

#### Scenario: Provider omits attempt metadata

- **WHEN** run detail succeeds and identifies the requested job but the provider omits an attempt
- **THEN** the request may read or write the unknown-attempt key

### Requirement: CI cache reads require known matching provider context

Run and log cache reads SHALL be treated as current only when the cached
provider context and the current provider context are both known and equal.
The provider context SHALL include the authenticated account principal for the
provider host and project. It MUST use a stable user identity, never a token or
other credential, so changing accounts invalidates cached run and log data.
When current context cannot be resolved, cached CI data MAY be exposed only as
explicitly stale data with provenance; it SHALL NOT suppress refreshes, satisfy
cache-first API reads, or count as current failure evidence.

#### Scenario: Current provider context is unavailable

- **WHEN** a run or log cache read cannot resolve the current provider context
- **THEN** the cached row is not accepted as current and any stale presentation
  identifies its provenance

#### Scenario: Authenticated account changes for the same project

- **WHEN** a user switches to another authenticated account for the same
  provider host and project
- **THEN** cached run and log data from the previous account are not current

### Requirement: Asynchronous CI detail fills match the selected run identity

An asynchronous run-detail response SHALL fill a drill only when its worktree,
run id, branch, head SHA, and provider run attempt match the identity captured
when that drill was opened or repolled. A response for another head or rerun
attempt SHALL leave the current drill pending rather than replacing its data.

#### Scenario: The run head changes while detail is in flight

- **WHEN** a detail response has the selected run id and worktree but a
  different branch or head SHA
- **THEN** the response is discarded and the selected drill remains pending

#### Scenario: A rerun finishes while detail is in flight

- **WHEN** a detail response has the selected run id, worktree, branch, and
  head SHA but a different provider attempt
- **THEN** the response is discarded and the selected drill remains pending

### Requirement: CI drill popup sizing follows its recorded screen

The CI run drill SHALL size its content rows to the latest recorded screen,
including when detail arrives before the first paint. When the screen shrinks,
the drill SHALL clamp its scroll offset to the resulting viewport so the final
log rows remain reachable.

#### Scenario: Detail fills before first paint on a short screen

- **WHEN** a CI detail fill arrives before the event loop records the first
  screen for the drill
- **AND** that screen has less interior height than the drill's preferred
  content height
- **THEN** the drill's rows fit the available interior height
- **AND** scrolling can reach the final log row

#### Scenario: A completed drill is resized shorter

- **WHEN** a completed CI drill is scrolled to its final log row
- **AND** the terminal is resized to a screen with less interior height
- **THEN** the drill refits to the new interior height
- **AND** its scroll offset is clamped so the final log row remains reachable

### Requirement: Log content is redacted before it is stored or leaves the process

CI log text SHALL pass through a single pure redaction chokepoint
(`thegn_core::ci_log::redact`) **before being written to the log cache**, masking
secret-shaped content (provider token prefixes, AWS key ids, JWTs, PEM blocks,
`Authorization:` header values, URL userinfo credentials, and
credential-named `key = value` assignments), so that no surface — TUI, CLI,
control API, MCP, or an agent prompt — ever receives unscrubbed cached log
text and secrets never rest in the state DB. The response MUST carry an
indication that lines were redacted and/or the tail truncated.

#### Scenario: A token in a log is masked everywhere

- **WHEN** a fetched job log contains a `ghp_…` token on a line
- **THEN** the cached text carries `***redacted***` in its place, and the
  drill view, `thegn ci logs` (with `ci log` as a compatibility alias), the
  `ci.logs` capability payload, and any agent
  prompt excerpt all show the masked form

#### Scenario: Only the chokepoint writes the cache

- **WHEN** any code path stores CI log text in the log cache
- **THEN** it does so via the redaction chokepoint (pinned by a test that no
  other writer exists)

#### Scenario: An escaped quote does not end a quoted credential

- **WHEN** a fetched log contains a quoted credential assignment whose value
  includes a backslash-escaped quote delimiter
- **THEN** batch and streaming redaction mask the value through the unescaped
  closing quote, leaving no suffix in cached or served text

#### Scenario: Quoted credential state spans successive assignments on one line

- **WHEN** a streamed line closes one quoted credential assignment and opens
  another that continues on the next line
- **THEN** the continuation is redacted before tail eviction, so evicting the
  opening line cannot expose the continuation in the retained log or cache

### Requirement: Terminal-facing provider text uses the shared sanitizer

CI run names, branch names, titles, errors, job names, and detail metadata SHALL
use the shared terminal text sanitizer before terminal output. Metadata shown
in tabular output SHALL be sanitized as a single line and clipped/padded by
display cells. Log line breaks and tabs remain intact; existing caret and
Unicode escape spellings for terminal controls remain stable, and
bidi/invisible format controls are removed.

#### Scenario: A CI title attempts to add a line or reverse its display

- **WHEN** provider text contains a line control or bidi formatting control
- **THEN** terminal output keeps its intended row layout and shows no bidi
  formatting control

### Requirement: Malformed provider identifier diagnostics are value-free

A provider run-detail response whose run or pipeline identifier field is
missing or malformed SHALL produce a fixed diagnostic naming the invalid or
missing identifier and MUST NOT interpolate the raw provider field value, even
when the provider command exits successfully.

#### Scenario: A token-shaped malformed identifier arrives from a provider

- **WHEN** a successful GitHub or GitLab run-detail response carries a
  token-shaped value in its run or pipeline identifier field
- **THEN** the returned error uses the fixed invalid-or-missing-identifier
  diagnostic and does not contain the provider value

### Requirement: Malformed and oversized CI log input follows one conservative policy

The provider log collector SHALL apply redaction to each line before the
tail's line and byte eviction, carrying PEM framing state across reader chunks
and across discarded lines. A line that is not valid UTF-8 SHALL be dropped
from the retained tail and the result SHALL be flagged truncated. A line
longer than the per-line ceiling SHALL be discarded, the result flagged
truncated, and the last PEM begin/end marker seen on it SHALL still update the
framing state. The discarded-line framing policy SHALL apply equally to
invalid-UTF-8 lines at a newline and at end of input, so an unmatched END on a
dropped line still redacts the retained prefix. CRLF line endings SHALL be
preserved and only the line body
redacted. An unterminated final line SHALL be redacted like any other line.
When a retained tail begins after its PEM BEGIN was evicted, text before the
first END marker SHALL be treated as key material.

#### Scenario: A non-UTF-8 line is dropped

- **WHEN** a provider log contains a line that is not valid UTF-8 between two
  ordinary lines
- **THEN** the retained tail holds only the two ordinary lines and is flagged
  truncated

#### Scenario: A malformed line carries an unmatched END delimiter

- **WHEN** a provider log retains a key body and the next line is not valid
  UTF-8 but contains `-----END PRIVATE KEY-----`
- **THEN** the retained key body is replaced by the redaction marker, the
  malformed line is dropped, the following ordinary line is kept, and the
  result is flagged truncated

#### Scenario: A CRLF-framed key block is redacted

- **WHEN** a provider log frames a PEM block with CRLF line endings
- **THEN** the block body is replaced by the redaction marker and the following
  ordinary CRLF line is kept intact

#### Scenario: An unterminated final line inside a key block

- **WHEN** a provider log ends inside a PEM block without a trailing newline
- **THEN** the unterminated final line is redacted

### Requirement: A failed run can be handed to the headless agent engine under an explicit policy

thegn SHALL support handing a failed CI run to the shared agent-task engine as
a `pr_ci_failure` task (prompt variables: branch, worktree, workflow, run id and
URL, job name, and a redacted log excerpt centered on the first failure line),
governed by `[ci.autofix] mode = "off" | "suggest" | "auto"` (default `off`).
CI autofix SHALL be a handoff to the PR queue, not a separate owner: a
failure MUST dispatch only through exactly one live PR-queue row for the
failing worktree (merged and closed rows for the same checkout are history;
two or more live rows hold the handoff with a notification naming them). With
no PR-queue row for the worktree a failure MUST only raise a `ci_run_failed`
notification listing the run's failed jobs. In `suggest` mode a failure MUST
only raise an actionable notification plus a fix action requiring a human
keypress. Before any dispatch, automatic or human-authorized, the run's head
SHA MUST equal the PR's current head and the worktree's HEAD, the PR MUST be
open, the PR queue MUST be enabled with an agent configured, the row MUST not
be settled, merging or already running an agent, and the row's
`agent_max_attempts` budget MUST not be exhausted; every refusal raises or
updates a single notification for the candidate and spends nothing, except
that a duplicate claim exits silently and a cached-context mismatch leaves an
existing candidate notification unchanged. Candidate identity includes the
worktree, run, job, head SHA, provider attempt when known, and known provider
context. A worktree whose recorded location cannot be read or whose non-local
descriptor is unrecognised MUST hold the handoff, automatic or human-authorized,
before any provider resolution, claim or agent dispatch, and MUST NOT be
treated as local. The fix action MUST be offered only
by a `pr_queue_needs_human` notification whose message ends with the
evidence-ready wording, so a hold that embeds a provider-chosen job name never
offers it. Each admitted run spends exactly one attempt of the row's budget
(shared with the PR queue's own agent runs) under the row's PR-agent lease, and
a candidate with the same identity is never dispatched twice. The prompt
excerpt MUST come from the redacted cache, never a fresh fetch, and the shell
MUST remain fully functional with no agent configured.

#### Scenario: Suggest mode waits for the human on an eligible handoff

- **WHEN** `mode = "suggest"` and a run fails for a worktree's current branch
- **AND** exactly one eligible PR-queue row and usable cached log evidence exist
- **THEN** a notification and a fix action appear, and no agent runs until
  the user invokes the action

#### Scenario: Authorizing a suggestion whose cached log is gone

- **WHEN** the user invokes a suggested fix after its cached log was dropped
  or replaced (retention, a re-run attempt, or a provider-context purge)
- **THEN** no candidate is claimed, no attempt is spent, no agent runs, and a
  `needs_human` notification reports that the evidence is no longer current,
  the stale evidence-ready action is retired, and the status line reports the
  hold; in mode `off` nothing is recorded

#### Scenario: Authorizing a suggestion when the state database fails

- **WHEN** reading the cached log fails and the hold notification cannot be
  written
- **THEN** no candidate is claimed, no attempt is spent, and no agent runs;
  the action reports the cache-read and notification-write failures in the
  status line without relying on SQLite

#### Scenario: A failure without a PR-queue row only notifies

- **WHEN** `mode = "auto"` and a run fails for a worktree that has no PR-queue
  row
- **THEN** no agent is dispatched and a `ci_run_failed` notification lists the
  run's failed jobs

#### Scenario: Auto mode refuses a stale head

- **WHEN** `mode = "auto"` and a run fails whose head SHA is not the PR's
  current head or the worktree's HEAD
- **THEN** no agent is dispatched, no attempt is spent, and the candidate's
  notification says autofix is held

#### Scenario: The PR-queue attempt budget bounds retries

- **WHEN** the worktree's PR-queue row has already consumed its
  `agent_max_attempts`
- **THEN** further failures only notify that the PR-queue agent budget is
  exhausted, and no agent is dispatched

### Requirement: Local workflow execution is a configured tool, not an embedded engine

thegn SHALL NOT embed a local workflow executor or expose a local-execution CI
provider; running workflows locally (act, wrkflw) SHALL be supported as
documented `[[tools]]` entries that launch in a pane in the worktree under the
ordinary pane sandboxing, with a recipe in the example config and help.

#### Scenario: Running act locally

- **WHEN** a user configures act or wrkflw as a `[[tools]]` entry and invokes
  it from the picker
- **THEN** it runs as a plain pane command in the active worktree, and no
  thegn code path interprets or executes workflow definitions itself

### Requirement: GitLab CI is bound to the selected credential generation

Each GitLab client SHALL resolve its credential mode once at construction and
use that snapshot for all provider calls and cache identity. CLI-managed local
commands MUST clear every inherited token variable glab reads (`GITLAB_TOKEN`,
`GITLAB_ACCESS_TOKEN`, `OAUTH_TOKEN`) and disable CI auto-login by clearing
`GLAB_ENABLE_CI_AUTOLOGIN`, `GITLAB_CI`, `CI_SERVER_FQDN` and `CI_JOB_TOKEN`;
an explicitly configured token
that fails resolution MUST refuse every provider request. A resolved token
supplied to a local command MUST be bound to the explicitly configured
`[ci.gitlab]` host, or to `gitlab.com` when `host` is empty; a local origin
whose host does not match that authority MUST be refused before any `glab`
subprocess starts. CLI-managed local auth MUST remain able to use a self-hosted
host through `glab auth login`. Configured token
material MUST NOT appear in cache identity, argv, diagnostics, or logs. Doctor
output SHALL identify CLI-managed account identity and remote auth placement as
unverified where the provider cannot attest them.

#### Scenario: A configured token rotates

- **WHEN** a new client is constructed with a different resolved GitLab token
- **THEN** its cache identity changes without containing either token value

#### Scenario: A resolved token meets a hostile auto-selected origin

- **WHEN** automatic provider selection falls back to GitLab from a worktree
  CI file while the local origin host is not `gitlab.com` or the configured
  `[ci.gitlab] host` and the token is resolved
- **THEN** every GitLab call is refused before any `glab` subprocess starts

#### Scenario: A resolved token matches the configured host

- **WHEN** the local origin host matches the configured `[ci.gitlab] host` (or
  `gitlab.com` when `host` is empty) and the token is resolved
- **THEN** local `glab` calls receive the token in the child environment

#### Scenario: CLI-managed local auth has an ambient token

- **WHEN** GitLab CI runs in CLI-managed mode while the parent environment has
  `GITLAB_TOKEN`, `GITLAB_ACCESS_TOKEN` or `OAUTH_TOKEN` set
- **THEN** the local `glab` process receives none of those values

#### Scenario: CLI-managed local auth inherits GitLab CI metadata

- **WHEN** GitLab CI runs locally with `GLAB_ENABLE_CI_AUTOLOGIN`, `GITLAB_CI`,
  `CI_SERVER_FQDN` and `CI_JOB_TOKEN` set by the parent environment
- **THEN** the local `glab` process receives none of those values and uses the
  selected `GITLAB_HOST` with its logged-in account

#### Scenario: CLI-managed remote placement is selected

- **WHEN** GitLab CI runs through SSH or a managed provider transport
- **THEN** the report marks remote authentication as unverified and the
  configured token is never forwarded through a command string

#### Scenario: Doctor reports both credential placements for automatic provider selection

- **WHEN** `ci.provider = "auto"` and Doctor reports credential placement
- **THEN** both GitHub and GitLab value-free placement rows appear in text and
  JSON output
- **AND** each row's rendered evidence reflects that row's current probe state
