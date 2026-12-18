# macOS runtime evidence

This directory is for reviewed, minimal evidence extracted from private runs of
the macOS OCI harness. It is not a destination for raw captures. Keep the
original JSONL and per-case `.out`/`.err` files on the Mac; they can contain
runtime metadata that should not enter the repository.

Run the documented suite with `just macos-ondevice-selftest` followed by
`just macos-ondevice "$HOME/spike-evidence/WS05-P0-01-<unique-run>"`. The
runner requires macOS and a new private output path. It records the exact
command, return code, bounded output heads, output hash, environment and
verdict. Missing tools are recorded as `skipped-not-installed`; failed
positive controls and timeouts are inconclusive.

The Apple cases use a random per-run network and label-test container. The
V-AC-02 host listener binds one selected interface address on an ephemeral
port and serves only a random canary response. Cleanup targets only resources
created by this run. Podman and Docker cases inspect metadata and sockets
without modifying engine state. The scripts run only the commands listed in
their case implementation; review those commands before running on a Mac.

Before attaching evidence, remove raw captures from consideration and copy
only reviewed, whitelisted fields needed for the associated decision or
fixture. Do not include credentials, private hostnames, home paths, addresses,
image references, or unrelated engine/container metadata. Record the macOS
version, architecture, capture date, source commit and the decision each row
supports. Link the resulting record from the implementing issue. See
[`test/macos/README.md`](../../../test/macos/README.md) for the run procedure
and interpretation rules.

The owner's live Apple-container and OCI capture remains an on-device follow-up
when the designated Apple-silicon Mac is available.
