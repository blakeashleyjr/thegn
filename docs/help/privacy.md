---
id: privacy
title: Privacy and network use
order: 40
---

# Privacy and network use

thegn is a local terminal tool. This page describes what it writes on your
machine and when thegn or a tool it starts can contact the network.

No vendor telemetry was found: the source contains no analytics or crash-upload
client. Stable builds check for new versions once per day by default. A
first-run network trace script exists in the source tree
(`scripts/first-run-net-trace.sh`, run with `just net-trace`). It traces the release binary's first frame with `strace` and
lists every `connect()` target. A trace of main commit `1c5b3de0ab` showed only
local Unix-socket connects (the session bus was disabled and the user systemd
socket is a Unix socket). It showed no TCP connection to loopback or elsewhere.
The trace covers the first frame only; it does not show network use after that,
and it cannot see setuid helpers. So this page does not claim that thegn makes
no network calls at all.

## Outbound client inventory

The built-in release and usage requests include an unauthenticated release
lookup to `api.github.com`, enabled on stable builds and disabled by
`[update] check = false`, and optional AI usage provider requests. Local usage
gathering is enabled by default; provider requests are separately gated by
`[usage] allow_network = true` (off by default). The update request is implemented
in `crates/thegn-host/src/update_notice.rs`; the two
optional provider requests are implemented in `crates/thegn-svc/src/usage.rs`
(`api.anthropic.com` and `cloudcode-pa.googleapis.com`). These are the only
background release and usage requests. There is no analytics SDK or crash-upload
dependency.

Other network clients belong to enabled features or user-requested operations.
The destination is fixed for a provider API where shown; otherwise it comes
from the configured URL, repository remote, provider, host, or local socket.
Helper processes inherit the destination rules of their command or service.

| Feature / operation                           | Client and destination                                                                                    | Trigger, normal idle bound, and unchanged-result cost                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| --------------------------------------------- | --------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Release check                                 | `crates/thegn-host/src/update_notice.rs`; `api.github.com`                                                | Stable builds check at startup when the local cache is older than 24 hours; both successful and failed attempts are cached for 24 hours under a state-directory lock. A cached ETag is sent as `If-None-Match`; a `304` preserves the cached version and avoids downloading the release body. `[update] check = false` disables checks. No redirect is followed.                                                                                                                                                                                                                         |
| AI usage gauge                                | `crates/thegn-svc/src/usage.rs`; `api.anthropic.com` and `cloudcode-pa.googleapis.com`                    | Local gathering is enabled by default; the default poll is every 300 seconds (up to 12 gather passes per hour), including the startup poll shortly after launch. Claude and Antigravity requests additionally require `[usage] allow_network = true`. Every eligible credential home is fetched on each enabled live poll; identity deduplication happens after fetching, so equivalent credentials can still cost multiple requests. No redirect is followed.                                                                                                                           |
| GitHub PR branch feed                         | `crates/thegn-svc/src/forge/native.rs` (GitHub GraphQL), plus `gh` / `glab` helpers                       | The focused checkout's default safety tick is every 20 seconds, with a 30-second `[pr] ttl_secs` cache (up to 120 passes per hour per checkout). The result is cached per worktree. An unchanged feed still costs the provider operation; one pass can include multiple GraphQL pages. The forge circuit breaker backs off after errors. This feed is separate from My Work's two role searches.                                                                                                                                                                                         |
| CI run history                                | `crates/thegn-svc/src/ci.rs`, plus `gh` / `glab` helpers                                                  | The focused worktree is polled at the default 30-second `[ci] poll_interval_secs`, with a 30-second `[ci] ttl_secs` (up to 120 passes per hour per focused worktree). Results are cached by repository and branch, so sibling worktrees on that branch share freshness. Unchanged results still cost the provider operation, potentially including pagination; failures back off up to five minutes.                                                                                                                                                                                     |
| Issue tracker lists and My Work               | `crates/thegn-svc/src/issue/` and configured tracker clients                                              | The UI's scheduled tracker refresh runs every 300 seconds (up to 12 passes per hour) while active or idle; it currently has no separate unfocused pause. A pass starts both Issues and My Work. My Work separately lists assigned issues and runs two PR role searches. The 60-second `[issues] ttl_secs` controls cache freshness, not the UI polling interval; an unchanged result can still cost a full provider request and multiple pages. UI request sharing is limited to each refresh coalescer/cache key and does not guarantee one call per account across Issues and My Work. |
| Armed daemon tracker                          | `crates/thegn-host/src/daemon/producers/tracker.rs`                                                       | When armed, the daemon retains its own 60-second producer cadence, independently of the UI's five-minute interval. Each tick can process up to 32 local repository roots; results are memoized for one tick by account configuration and filter, so equivalent requests across those roots share one provider listing for that tick. Distinct filters, credentials, origins, and repo/query scopes remain separate.                                                                                                                                                                      |
| Git operations                                | system `git` helper                                                                                       | Fetch/push/clone use the remote URL and transport configured for that repository, including SSH hosts or credential helpers. Background fetch is controlled by `[git] auto_fetch`.                                                                                                                                                                                                                                                                                                                                                                                                       |
| Calendars                                     | `crates/thegn-svc/src/calendar/`; configured CalDAV or ICS URL                                            | Polls only configured accounts; the endpoint and any credentials come from each account.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| Inbox                                         | `crates/thegn-svc/src/inbox/`; configured CalDAV, ICS, or IMAP URL; Todoist defaults to `api.todoist.com` | Fetches only configured inbox accounts. Todoist can override its base URL; IMAP uses configured host and port.                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| Cloud, sandbox, VPS, and deployment providers | `crates/thegn-svc/src/host/`, `provider.rs`, `vercel/`, `sprites/`, `vps/`, `fly/`, and `snapshot/s3.rs`  | Runs when the matching provider is configured and an operation is requested; destination comes from the provider's configured endpoint/account (for example Vercel, Sprites, Fly, S3, or VPS API). Engine and cloud-init helper commands can make their own requests to configured image/metadata URLs.                                                                                                                                                                                                                                                                                  |
| Weather                                       | `crates/thegn-svc/src/weather/wttr_in.rs`; `wttr.in`                                                      | Polls only when weather is enabled; sends configured location or leaves it empty for IP-based inference.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| Media artwork and previews                    | `crates/thegn-host/src/media_art.rs`, `preview_fetch.rs`; supplied artwork or preview URL                 | Fetches only the URL supplied by the active media player or user preview action. Address and redirect checks apply to media artwork.                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| Voice                                         | `crates/thegn-svc/src/voice_http.rs`; configured local HTTP endpoint                                      | Sends audio only when voice is enabled and the configured endpoint passes validation. Model downloads use `crates/thegn-svc/src/voice_models.rs` and `huggingface.co` when the user starts a model pull.                                                                                                                                                                                                                                                                                                                                                                                 |
| Push, plugin, and model proxy                 | `crates/thegn-svc/src/push/`, plugin transports, and `crates/thegn-proxy/src/`                            | Contacts the configured push server, plugin-declared destinations, or model-proxy endpoints when those features are used. Plugins and helper processes are separate programs and may perform their own network calls.                                                                                                                                                                                                                                                                                                                                                                    |
| Local daemon and IPC                          | `crates/thegn-svc/src/control/`, `ipc.rs`, host daemon and bridge modules                                 | Uses Unix sockets or configured loopback/local TCP addresses to communicate with the local daemon, bridge, or forwarded service; these are not public provider destinations.                                                                                                                                                                                                                                                                                                                                                                                                             |
| Remote panes, LSP, SSH, and provider sessions | `crates/thegn-svc/src/provider.rs`, `provider_sessions.rs`, `lsp/`, `revtunnel/`, host SSH/agent modules  | Uses the configured host, SSH target, remote service address, or provider endpoint when the user starts/connects to that remote. SSH, `gh`, `glab`, container engines, plugins, and provider helpers may open their own sockets.                                                                                                                                                                                                                                                                                                                                                         |
| Metrics                                       | `crates/thegn-host/src/metrics.rs`, `crates/thegn-metrics/`                                               | Scrapes each configured Prometheus URL or runs the configured command collector.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |

The host's and service's TCP/WebSocket transports support local daemon, plugin,
sandbox, remote-pane, and provider connections. They are not a shared
background reporting channel. This inventory names the transport call sites
and explains which configured address supplies each destination; a provider's
own helper may make additional requests under that provider's address rules.

The UI refresh ticker does not currently distinguish idle, active, focused, or
unfocused terminals for tracker, My Work, PR, CI, or usage work. Its five-minute
tracker interval therefore applies continuously. With one focused UI checkout,
default settings allow up to 12 tracker passes per hour (Issues and My Work
each run); My Work can issue one assigned-issue list and two PR searches per
pass, in addition to up to 120 PR-feed and 120 CI passes per hour. Enabled
network-backed usage adds up to 12 passes per hour per discovered credential
home. An armed daemon adds up to 60 tracker ticks per hour, each covering up to
32 repository roots, with one list per distinct account/filter key per tick.
This aggregate is configuration- and account-dependent, and is not a hard
request cap when users lower poll intervals or TTLs, explicitly refresh, or use
provider helpers. Linear and Jira list calls fetch full result pages; the other
provider operations can also paginate. The release endpoint uses ETags, while
the tracker, PR, CI, and usage paths do not currently use conditional requests.
The issue cache's 60-second TTL controls cache freshness and does not change the
UI or daemon polling intervals. CI, forge, and release failures back off; tracker
list failures can retry at the next eligible pass.

The first-run trace used to show one TCP connect to the default MPD address
(`127.0.0.1:6600`). That probe is gone: `[media] backend = "auto"` no longer
dials it (see [[media]]).

## What stays on your machine

- **Crash reports:** By default, a panic writes a report under
  `$XDG_STATE_HOME/thegn/crash`. The crash directory is restricted to your
  account (0700) and reports to your account (0600). `crash_retention` defaults
  to 10 reports. A panic that repeats at the same place in one run is counted in
  its first report rather than written again, and a run's first report is never
  pruned by that run. With distinct reports, the protected first report can
  make the directory contain one more file than `crash_retention` (two when set
  to 1). `[diagnostics] crash_sink` is reserved: external forwarding
  is not implemented, and a non-empty value is rejected when config loads.
- **Logs:** Tracing files are written when `THEGN_LOG` requests them or
  `[log] file = true`; the default is `file = false`. While the compositor owns
  the screen, raw stderr is captured separately in `thegn-stderr.log`.
  `thegn logs tail` prints local log files. See [[debugging]].
- **State database:** `$XDG_STATE_HOME/thegn/thegn.db` stores workspace,
  worktree, pane state and caches. Its directory is restricted to your account
  and the file is restricted to your account (0600). The database also holds
  some live bearer credentials (iroh pair secrets), so treat copies and backups
  as sensitive.
- **Copied text:** Text you copy from a pane is kept in memory only (yank
  registers) and is not written to the state database. `[clipboard]
persist_registers = true` opts in to keeping it across restarts; turning it
  off again deletes the stored registers at the next startup. The `"+`
  system-clipboard register is never stored. See [[copy-and-select]].
- **Doctor report:** `thegn doctor` redacts identifying tailnet detail —
  the tailnet name and the control URL print as `***redacted***` — because
  its output is regularly pasted into issues. `thegn doctor --full` (alias
  `--unredacted`) prints them verbatim; `thegn doctor bundle` always
  archives the redacted view. See [[debugging]].
- **Client preferences:** `$XDG_STATE_HOME/thegn/client-prefs.json` stores
  presentation state that belongs to your seat rather than to a workspace:
  sidebar and panel layout, the keymap preset, monitor toggles, which palette
  commands you use most, and your yank registers. Yanked text can be anything
  you copied, so treat the file accordingly. It holds no credentials; its
  directory and the file are restricted to your account. A named profile has
  its own copy.
- **Doctor bundles:** `thegn doctor bundle --out FILE` creates a local gzip
  archive with a doctor report, redacted config, retained crash reports and
  bounded log tails (up to 500 lines per log). It does not upload the archive.
  Review its manifest and the extracted contents before sharing it. See
  [[debugging]].
- **Secrets:** `thegn config show` masks secret-named values. `thegn secret set`
  stores tokens in the operating system keyring; config can also refer to
  secrets through `keyring:`, `env:` and `file:` references. See
  [[configuration]]. With `[secrets] key_source = "aws-kms:..."` or
  `"aws-secretsmanager:..."`, thegn calls AWS KMS or Secrets Manager (and the
  AWS credential metadata endpoints) once at startup to read the seal key;
  nothing is sent to AWS unless you set one of those.
- **Sandboxed panes:** The default profile is `standard`: sandboxed panes have a
  read-only root and `$HOME`, can read credentials there, and have network
  access. `sealed` is opt-in through `profile = "sealed"` in user config or an
  `[env.<name>.sandbox]` table, or `THEGN_SANDBOX_PROFILE=sealed`; it hides
  `$HOME`, disables networking, and drops all capabilities. Native plugins run
  as you without sandboxing and may do what your account can do; thegn cannot
  tell you what they send. See [[sandboxing]] and [[plugins]].

## What can leave the machine, and when

### On by default, when the matching local setup exists

- **Release availability — stable builds by default (`[update] check = true`):** a background,
  bodyless `GET https://api.github.com/repos/blakeashleyjr/thegn/releases?per_page=10`
  reads the public release list and selects the newest applicable tag. The application headers are
  `Accept: */*` and `User-Agent: thegn/<running version>`; HTTP also includes
  the destination `Host` header and `If-None-Match` when a cached ETag is available.
  Redirects, retries and system proxies are
  disabled, so the request stays a single direct connection to this endpoint.
  No request body, account credentials, cookies, proxy credentials, or other
  application data are sent. One five-second deadline covers the request and
  response body. The result is cached under `$XDG_STATE_HOME/thegn` for one
  day. Set `[update] check = false` to disable it; `THEGN_UPDATE_CHECK=false`
  disables it even over `--set update.check=true`. `THEGN_UPDATE_CHECK=true`
  overrides a file setting, while an explicit `--set` takes precedence over
  `true`. Stable builds enable checks by default; dev-channel builds disable
  them unless config or the environment explicitly enables checking. A TUI
  config change takes effect after restart. `thegn doctor` refreshes the cache
  synchronously when checking is enabled.

- **Git fetches — `[git] auto_fetch = true`:** thegn runs background
  `git fetch --prune` against remotes already configured in a repository, using
  your Git credentials; it never merges, skips fetches while offline, and can
  be stopped with `auto_fetch = false`.
- **Forge CLIs — `[ci] provider = "auto"` and `[pr]`:** GitHub PR/CI and
  GitLab CI refreshes use `gh` or `glab` when available, with their existing
  authentication, to read PR/CI data; a missing `gh` disables the GitHub CLI
  integration.
- **AI-account usage — `[usage] enabled` (on by default):** Codex usage is read
  from local files. Claude and Antigravity usage use an authenticated request
  with the OAuth token already stored by that tool only if you set
  `allow_network = true`; it is off by default. Polling defaults to 300 seconds
  and is floored at 60. With `allow_network` off those rows show as unavailable;
  turning off `enabled` stops all usage polls, transcript scans, and credential
  reads. thegn does not ask for or store an API key for this feature.
- **Cover art — `[media] show_art = true`:** when the Now-Playing panel receives
  an HTTP(S) artwork URL from a media player, thegn fetches the image off the UI
  loop with bounded size and address and redirect checks. A `file://` URL or an
  absolute path is read from disk instead, only when it resolves to a regular
  file under the system temporary directory, `$XDG_RUNTIME_DIR`,
  `$XDG_CACHE_HOME` (or `~/.cache`) or `~/Music`; symlinks that lead elsewhere
  are refused. Local artwork is read only on Linux; other platforms refuse it.
  `[media] enabled = false` turns media off.

### Only if you enable or run it

- **Weather — `[weather] enabled = false`:** when enabled, the wttr.in provider
  receives the configured `location`, or no location value if it is empty and
  the provider infers a city from your request IP.
- **Media — `[media] backend = "auto"`:** `auto` talks only to local sources
  (the session D-Bus for MPRIS, a live mpv socket). It does not dial the
  default MPD address (`127.0.0.1:6600`), so a first run opens no TCP
  connection. MPD is contacted only when you set `backend = "mpd"`, set
  `[media.mpd] socket`, or export `MPD_HOST`.
- **Issue trackers — `[issues] providers = []` and `provider = "none"`:**
  Linear, Jira, Kaneo and GitHub contact their APIs when you configure a
  provider; calendar network access requires a configured `calendar.accounts`
  CalDAV or ICS account.
- **Metrics — `metrics.targets` entries:** thegn scrapes the Prometheus URLs you
  configure, or runs a configured command collector.
- **Downloads you start:** `thegn debug setup` can download a pinned,
  SHA-256-verified BugStalker release from GitHub; `thegn mcp install <name>`
  acquires a configured server only when its matching grant permits it;
  `./install.sh --batteries` downloads a SHA-256-pinned Nerd Font archive and
  may build Alacritty.
- **Sandbox images — `[sandbox] image` and your container engine:** when a
  sandboxed pane needs an OCI image, your container engine pulls the configured
  or built-in base image; a devcontainer build runs the Dockerfile you provide.
  The fetch is performed by your container engine.
- **Plugins — plugin configuration:** plugins are ordinary programs running
  as your account. On Linux a plugin has no network unless it declares
  `network:any` or is `trusted_native`; such a plugin may make its own network
  requests, and thegn cannot tell you what it sends. See [[plugins]].
- **Model proxy — `[model_proxy]`:** `tgproxy` is an opt-in component you
  configure with provider endpoints and secret references; it is not part of
  the stable shell.
- **Sharing and serving — `thegn serve`, `[share]`, and dev-channel settings:**
  running `thegn serve` listens on loopback by default; `[share] provider` is
  `"none"` by default, and a configured tunnel connects to other machines.
  Remote, provider and placement features require their respective settings
  and are experimental and off in the stable channel. Voice is available on
  stable but off until you enable it; voice model downloads require your size
  confirmation. See [[daemon-and-sessions]],
  [[mobile-access]] and [[release-channels]].

## How to check for yourself

Run `thegn doctor` to inspect the channel, log sinks and crash reports. Run
`thegn config show` to inspect effective settings with secret-named values
masked. Generic operating-system tools such as `ss -tpn` and
`strace -f -e trace=connect` can also help you inspect network connections.
