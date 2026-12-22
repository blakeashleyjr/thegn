# macOS runtime evidence

This directory is for reviewed, minimal evidence extracted from private runs of
the macOS OCI harness. It is not a destination for raw captures. Keep the
original JSONL and per-case `.out`/`.err` files on the Mac; they can contain
runtime metadata that should not enter the repository.

Run the documented suite with `just macos-ondevice-selftest` followed by
`just macos-ondevice "$HOME/spike-evidence/WS05-P0-01-<unique-run>"`. Python 3
is a runner prerequisite for private-directory checks, redaction and correct
JSON serialization; it is available in the project's dev shell. The runner
requires macOS and a new private output path. Each executed case's `cmd` is a
JSON array of the exact redacted argv elements, preserving argument boundaries.
It records the return code, bounded output heads, environment, the full source
revision and a `source_modified` boolean for the shipped worktree. `stdout_sha`
hashes redacted stdout. The live suite deliberately replaces output heads with
`[private raw capture omitted from JSONL]`; raw output remains in private
per-case files. Missing tools are recorded as `skipped-not-installed`; failed
positive controls and timeouts are inconclusive.

The Apple cases capture `container network ls --format json` before the V-AC-02
reachability probes. Network inventory and other raw captures remain private.
The Apple cases use a random per-run network and label-test container. The
V-AC-02 host listener binds one selected interface address on an ephemeral
port and serves only a random canary response. Cleanup targets only resources
created by this run. Podman and Docker cases inspect metadata and sockets
without modifying engine state. V-OCI-02 is a no-machine fixture only when
`podman machine list --format json` parses to an empty list in that capture.
If the owner's configured Mac already has a machine, the row is pending or
inconclusive. Capture the no-machine state separately on an owner-controlled
Mac after arranging for there to be no Podman machine; do not stop, delete or
reconfigure an owner's machine for this evidence. The scripts run only the
commands listed in their case implementation; review those commands before
running on a Mac.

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
