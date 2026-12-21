# agent-browser capability audit

This slice pins the native `agent-browser` CLI to `v0.45.0` from
`vercel-labs/agent-browser` commit `f0a9835`. The THE-2733 Moli baseline is
available at commit `e80306db99`; its Moli v1.1.27 CDP endpoint reports
`Chrome/156.0.8078.74`. The lane smoke command is
`THEGN_BROWSER_CDP=<Moli-CDP-endpoint> test/agent-browser-cdp-smoke.sh`.
The smoke fixture was not run in this lane, so positive snapshot and negative
policy results against that endpoint remain unrecorded.

`thegn browser setup` explicitly installs the pinned native CLI through the
shared managed-tool installer. It never invokes `agent-browser install`.
Managed downloads select Linux GNU and macOS x64/arm64 assets; Linux musl and
Windows are unsupported by this pin. The upstream Windows x64 executable is
not selected because the managed-tool layout does not support platform-specific
`.exe` paths.

## CDP attachment and domain policy

At the pinned source revision, `--allowed-domains` is refused with `--cdp`
before navigation. The diagnostic explains that WebRTC containment cannot be
installed before existing page scripts run. The smoke fixture checks for that
specific refusal and verifies that its unique denied loopback path never
reaches the fixture server. A positive check attaches without
`--allowed-domains`, opens a unique loopback page and requires its marker in the
accessibility snapshot.

The smoke fixture disables the CDP-time Chrome release-feed request with
`AGENT_BROWSER_NO_VERSION_CHECK=1`. This check normally runs when a CDP
connection reports a Chrome product string matching the pinned client's
version check for `chromereleases.googleblog.com`; the Moli v1.1.27 product
string meets that condition. This browser-level policy refusal does not
replace process or sandbox egress controls. Keep sandbox egress as the boundary.

## Outbound endpoints found in the pinned source

- Managed CLI setup downloads the selected `v0.45.0` binary from a GitHub
  release asset and checks its shipped SHA-256. It makes no browser download.
- `agent-browser install` is a separate explicit action. It fetches Chrome for
  Testing metadata from
  `https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json`,
  then downloads the selected archive from the returned Chrome for Testing
  storage URL. On Linux, `install --with-deps` also invokes the system package
  manager for browser libraries.
- `agent-browser upgrade` is an explicit action that contacts the upstream
  GitHub release service to discover and download a CLI update.
- Browserbase, Kernel, Browserless, Browser Use and AgentCore requests occur
  only when a user explicitly selects/configures one of those cloud providers.
- The AI Gateway endpoint is contacted only when its provider is explicitly
  configured for an AI-backed action.
- With CDP attachment, the CLI checks
  `https://chromereleases.googleblog.com/` for a matching Chrome product unless
  `AGENT_BROWSER_NO_VERSION_CHECK=1` is set. The smoke fixture sets this
  variable to keep its traffic local.
- A page can request arbitrary destinations through the attached browser. This
  audit does not treat page-selected destinations as a closed endpoint list or
  as evidence of a runtime network trace.

The source paths reviewed at commit `f0a9835` include `cli/src/main.rs`,
`cli/src/native/actions.rs`, `cli/src/native/browser.rs`,
`cli/src/native/network.rs`, `cli/src/native/cdp/discovery.rs`,
`cli/src/browser_security.rs`, `cli/src/install.rs` and `cli/src/upgrade.rs`.
