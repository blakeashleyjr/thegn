# Update notice Specification

## Purpose

Describe how the appropriate public release channel notifies users of newer
releases without making startup or rendering depend on network availability.

## Requirements

### Requirement: Check and present newer releases

Builds SHALL check the latest applicable public GitHub release at most once per
day in the background, cache the result in the state directory, and fail
silently when the network is unavailable. The request SHALL list up to ten
releases, ignore drafts, and select the newest by semantic version. A prerelease
build SHALL consider prereleases and stable releases; a stable build SHALL
consider stable releases only. The request SHALL have a five-second timeout
that covers request and response-body reads, and SHALL NOT delay startup or the
first rendered frame. Stable builds SHALL enable checks by default. The check
SHALL be disabled by `[update] check = false`; `THEGN_UPDATE_CHECK=false` SHALL
be a final opt-out even over `--set update.check=true`. Otherwise precedence
SHALL be defaults, file/profile, environment, then CLI `--set`; in particular,
`THEGN_UPDATE_CHECK=true` overrides a file opt-out, while `--set` takes
precedence over environment `true`. Dev-channel builds SHALL skip by default
unless config, environment or CLI explicitly enables checking. The TUI SHALL
apply config changes after restart. `thegn doctor` SHALL synchronously refresh
the same cache when checking is enabled. The client SHALL make exactly one
direct GET to `https://api.github.com/repos/blakeashleyjr/thegn/releases?per_page=10`: redirects, retries and system proxies
SHALL be disabled. The request SHALL have no body and SHALL send exactly
`Host`, `Accept: */*`, `User-Agent: thegn/<version>`, and `If-None-Match` when
a cached ETag is available; `304 Not Modified` SHALL reuse the cached selection
and refresh its check time. No account credentials, cookies, proxy authorization
or other application data SHALL be sent. Invalid
response bodies or release tags SHALL be ignored without replacing a previous
valid release. When a release is newer than the running version, the statusbar
SHALL show a dismissible notice and `thegn doctor` SHALL report the version and
an install-appropriate upgrade command. Doctor SHALL also report whether the
last check found no applicable release or failed with a request error.

#### Scenario: Newer release is available

- **WHEN** a build receives a newer applicable release tag
- **THEN** the statusbar shows an update notice and doctor reports its version
  and upgrade command

#### Scenario: Running prerelease build sees prereleases

- **WHEN** a prerelease build checks a release list containing a newer
  prerelease
- **THEN** the prerelease is considered and doctor reports it as available

#### Scenario: Stable build ignores prereleases

- **WHEN** a stable build checks a release list containing only prereleases
- **THEN** it reports no applicable release

#### Scenario: Shared cache preserves GitHub channel classification

- **WHEN** a prerelease build caches a tag GitHub marks as a prerelease, even
  when the tag has no prerelease suffix, and a stable build reads that cache
- **THEN** the stable build does not select the tag as a stable release

#### Scenario: Shared cache preserves each channel's latest check outcome

- **WHEN** stable and prerelease builds read a shared cache after checks with
  different outcomes
- **THEN** doctor reports the latest outcome for the running build's channel,
  even when a previous valid version remains available for an upgrade notice

#### Scenario: Unchanged malformed release list keeps its error outcome

- **WHEN** a stable release-list response contains a malformed eligible stable
  tag and a valid prerelease, then the same ETag receives `304 Not Modified`
- **THEN** the refreshed cache preserves the stable channel's request-error
  outcome and the prerelease selection

#### Scenario: Draft is listed

- **WHEN** a release list contains a draft with a higher version
- **THEN** the draft is ignored

#### Scenario: Doctor reports check outcome

- **WHEN** the latest check found no applicable release or the request failed
- **THEN** doctor reports `no release found` or `request error` respectively

#### Scenario: Network is unavailable

- **WHEN** the release endpoint cannot be reached
- **THEN** startup and rendering continue without an error notice

#### Scenario: User disables checks or runs a dev build

- **WHEN** the resolved `[update] check` value is `false`, or
  `THEGN_UPDATE_CHECK=false`, or the
  channel is dev with no explicit enablement
- **THEN** no release request is made

#### Scenario: Environment opt-out overrides CLI enablement

- **WHEN** `THEGN_UPDATE_CHECK=false` and `--set update.check=true`
- **THEN** no release request is made by startup or doctor, even if config enables it

#### Scenario: Endpoint stalls or returns malformed JSON

- **WHEN** the release endpoint stalls or returns a non-release body
- **THEN** the first frame is not delayed and no error notice is shown
