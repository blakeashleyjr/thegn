# Design — macOS OCI runtime evidence

## Runner and evidence contract

`test/macos/on-device.sh` applies the Darwin guard, then delegates to the
WS05-P0-01 case script. The shared `test/macos/lib.sh` loads the spike
libraries, while `scripts/spikes/lib-cases.sh` owns JSONL writing, timeouts,
redaction, raw capture files and missing-tool classification. Reusing that
contract keeps the later Seatbelt spike on the same evidence format.

Every case records its actual command and exit status. `any` cases are
observations rather than assertions; skipped tools are marked
`skipped-not-installed`. The network decision has positive controls for normal
container startup, internet access and a host listener. An internal-network
failure supports an isolation claim only when both internal probes return an
explicit network-denied result after those controls pass. Other outcomes stay
inconclusive.

Evidence output is created in a private, caller-selected directory and cannot
overwrite an earlier run. Raw output is retained beside the JSONL, with
username, host, path, address and selected image redaction. Per-run random
resource names and registered cleanup limit changes to resources created by
the harness. Podman and Docker captures are read-only.

## Runtime decisions

This change gathers evidence; it does not broaden sandbox enforcement. The
later runtime changes must review the on-device rows before deciding whether
Apple network, process-limit, label and version behavior can be used. OCI
metadata captures feed their designated parser and fixture work. A startup
failure, timeout, absent positive control or missing runtime is not evidence
that a boundary works.

## Verification boundaries

The Linux self-test covers runner classification, redaction, collision
protection, a failing command and a missing executable without invoking a
runtime. The live Apple `container`, Podman and Docker facts require the
owner's Apple-silicon Mac. Raw captures stay private; only reviewed fields may
be added under `docs/audits/macos-evidence/`.
