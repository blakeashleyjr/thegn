# WS02-P3-08 runtime capture decision record

Capture date: 2026-12-12 (Linux host, x86_64).

The support script ran as `test/support/capture-runtime-facts.sh --out <fresh-dir>`.
It found Docker CLI 29.10.1 and Podman CLI 6.2.1. The Docker context points to
`unix:///run/user/1000/podman/podman.sock`, which is absent; the Docker daemon
was therefore unreachable. Podman `info` and `version` fail with
`Error determining cgroups mode`; `podman machine list --format json` returns
`[]`, and machine inspect reports that the default VM does not exist. Podman's
rootless/rootful mode could not be determined, so these are diagnostic captures,
not product captures.

The reviewed diagnostic output is in
`crates/thegn-core/tests/fixtures/runtimes/docker-cli/unreachable-29.10.1/` and
`crates/thegn-core/tests/fixtures/runtimes/podman-cli/6.2.1/`. User home paths
are redacted. The output contains no user name, host name, token, registry
credential, or auth configuration. No runtime was reachable, so no events
container was created. nerdctl is not installed; no create/exec/rm qualification
was performed and it remains `Unverified`.

No Apple-silicon macOS host or Windows VM was available in this worktree
environment. WS06 owns the Windows capture run. All product rows without a
usable product capture remain candidates and must not be auto-selected.

| Product row | Capture path | Product version | `verified_preset` | Decision |
| --- | --- | --- | --- | --- |
| Podman rootless | — | — | no | candidate only (no capture) |
| Podman rootful | — | — | no | candidate only (no capture) |
| podman machine libkrun | — | — | no | candidate only (no capture) |
| podman machine applehv | — | — | no | candidate only (no capture) |
| podman machine wsl | — | — | no | candidate only (no capture) |
| podman machine hyperv | — | — | no | candidate only (no capture) |
| podman machine qemu | — | — | no | candidate only (no capture) |
| Docker Engine rootful | — | — | no | candidate only (no capture) |
| rootless Docker | — | — | no | candidate only (no capture) |
| Docker Desktop macOS | — | — | no | candidate only (no capture) |
| Docker Desktop Linux | — | — | no | candidate only (no capture) |
| Docker Desktop Windows | — | — | no | candidate only (no capture) |
| Colima | — | — | no | candidate only (no capture) |
| OrbStack | — | — | no | candidate only (no capture) |
| Rancher Desktop moby | — | — | no | candidate only (no capture) |
| Rancher Desktop containerd | — | — | no | candidate only (no capture) |
| Lima docker template | — | — | no | candidate only (no capture) |
| Finch | — | — | no | candidate only (no capture) |
| nerdctl | — | — | no | candidate only (no capture); `Verification::Unverified` |

The Linux CLI diagnostics above are retained as host observations, but do not
qualify Docker Engine or Podman presets because no corresponding runtime could
be reached and Podman's privilege mode was unknown.
