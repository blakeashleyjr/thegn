# agent-browser capability audit

This slice pins the native `agent-browser` CLI to `v0.45.0` from
`vercel-labs/agent-browser` commit `f0a9835`. This is a source audit, not a
runtime smoke result; the current thegn worktree does not contain the Moli
CDP endpoint required for the planned local fixture.

Managed downloads currently support Linux and macOS x64/arm64 assets. The
upstream Windows x64 executable is not selected because the shared managed
tool layout does not yet support a platform-specific `.exe` binary path.

## CDP attachment and domain policy

At the pinned source revision, `--allowed-domains` is accepted for CDP
connections. The daemon installs network controls when it creates a page
session; these controls use CDP `Fetch` interception and document scripts that
guard page APIs. The source describes guards for workers, WebSocket,
EventSource, `sendBeacon`, and `RTCPeerConnection`. The rule checks host names,
so a loopback URL such as `http://127.0.0.1:<port>` is allowed only when
`127.0.0.1` is on the list; allowing `localhost` does not also allow the IP
literal.

This is browser-side filtering, not process or sandbox egress control. Keep the
sandbox network policy as the boundary. A negative loopback-origin smoke check
against Moli remains pending until the Moli baseline is present in the worktree.

## Outbound endpoints found in the pinned source

Installing the managed CLI fetches its selected binary from the GitHub release
asset URL for `vercel-labs/agent-browser/v0.45.0`, then validates the SHA-256
recorded in the managed-tool table. It does not run `agent-browser install`.

The separate, explicit `agent-browser install` action fetches Chrome for
Testing version metadata from
`https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json`
and downloads the selected browser archive from the URL returned in that
metadata (Chrome for Testing's storage host). On Linux, `install --with-deps`
also invokes the system package manager for browser libraries. None of these
Chrome or system-package actions are part of managed-tool installation.

The source paths reviewed at commit `f0a9835` were `cli/src/main.rs`,
`cli/src/native/browser.rs`, `cli/src/native/network.rs`,
`cli/src/native/cdp/discovery.rs`, and `cli/src/install.rs`. The runtime browser
can make requests to page-selected destinations; this audit does not treat
that destination set as closed or as evidence of a runtime network trace.
