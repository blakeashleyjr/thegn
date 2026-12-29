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

| Product row                | Capture path | Product version | `verified_preset` | Decision                                                |
| -------------------------- | ------------ | --------------- | ----------------- | ------------------------------------------------------- |
| Podman rootless            | —            | —               | no                | candidate only (no capture)                             |
| Podman rootful             | —            | —               | no                | candidate only (no capture)                             |
| podman machine libkrun     | —            | —               | no                | candidate only (no capture)                             |
| podman machine applehv     | —            | —               | no                | candidate only (no capture)                             |
| podman machine wsl         | —            | —               | no                | candidate only (no capture)                             |
| podman machine hyperv      | —            | —               | no                | candidate only (no capture)                             |
| podman machine qemu        | —            | —               | no                | candidate only (no capture)                             |
| Docker Engine rootful      | —            | —               | no                | candidate only (no capture)                             |
| rootless Docker            | —            | —               | no                | candidate only (no capture)                             |
| Docker Desktop macOS       | —            | —               | no                | candidate only (no capture)                             |
| Docker Desktop Linux       | —            | —               | no                | candidate only (no capture)                             |
| Docker Desktop Windows     | —            | —               | no                | candidate only (no capture)                             |
| Colima                     | —            | —               | no                | candidate only (no capture)                             |
| OrbStack                   | —            | —               | no                | candidate only (no capture)                             |
| Rancher Desktop moby       | —            | —               | no                | candidate only (no capture)                             |
| Rancher Desktop containerd | —            | —               | no                | candidate only (no capture)                             |
| Lima docker template       | —            | —               | no                | candidate only (no capture)                             |
| Finch                      | —            | —               | no                | candidate only (no capture)                             |
| nerdctl                    | —            | —               | no                | candidate only (no capture); `Verification::Unverified` |

The Linux CLI diagnostics above are retained as host observations, but do not
qualify Docker Engine or Podman presets because no corresponding runtime could
be reached and Podman's privilege mode was unknown.

The updated script was reviewed on 2026-12-12. It keeps intermediate evidence
in a mode-0700 staging directory under `--out`, redacts each capture before it
is published, and moves only the completed `runtimes/` tree into place. It
rejects an existing `runtimes/` destination rather than following a symlink or
overwriting earlier evidence. Docker results are kept in a distinct directory
per context and remain unqualified until product identity and product version
are independently established; a context name or daemon version alone is not
product provenance.

Podman machine list and inspect probes are skipped by default because Podman
may create provider-specific host directories even when it finds no machines.
They may be enabled with `SPIKE_PODMAN_MACHINE_DIRS_SAFE=yes` only after the
operator confirms that every supported provider's runtime, config, and
image-cache directories already exist. In that mode the script parses the
machine list, passes each discovered name to
`podman machine inspect` without a format option, associates its listed
`VMType`, and checks for the state, rootful flag, and connection information.

nerdctl installability check (2026-12-12): `nerdctl` is absent from `PATH` on
this Linux host. Whether it can be installed without root was not verified,
and no rootless installation or usable containerd endpoint was established.
The required real create/exec/rm lifecycle therefore could not be performed.
This is an install/runtime blocker for this capture; nerdctl remains
`Unverified` until installation feasibility and that lifecycle are checked on
a host with a real installation.

Before committing any capture, a maintainer must manually review it for
credentials, registry authentication data, private hostnames, and private
endpoints. Automated redaction covers local usernames, home paths, SSH
user-host endpoints, and Podman `RemoteUsername`, but cannot reliably identify
all credentials or private hostnames. The current checked-in diagnostics were
reviewed and contain no apparent credentials, identifying user names, or home
paths.

WS02-P3-01 owns the remaining endpoint design and completes this change. This
stub records the shipped evidence-capture behavior and its current
qualification decisions only.
