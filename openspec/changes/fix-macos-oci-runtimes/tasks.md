## Harness

- [x] Add the private Mac evidence runner and shared case helpers.
- [x] Capture Apple `container` and read-only Podman/Docker metadata.
- [x] Add hermetic tests for result classification, redaction, and overwrite refusal.
- [x] Document the owner-run invocation and safety constraints.
- [x] Run `test/macos/selftest.sh` on a non-Mac host.
- [ ] Run `just macos-ondevice <new-private-outdir>` on the owner's Apple-silicon Mac.
- [ ] Review all evidence rows and record the runtime decisions before changing enforcement.

## Downstream roadmap

- [ ] WS05-P0-02: decide and implement Apple internal-network isolation from V-AC-01 and V-AC-02 evidence.
- [ ] WS05-P0-03: update this change with the resulting Apple runtime behavior decision.
- [ ] WS05-P0-04: decide Apple process-limit and label support from V-AC-03 and V-AC-04 evidence.
- [ ] WS05-P0-05: add the Apple CLI version gate from V-AC-05 evidence.
- [ ] WS05-P6-02: qualify Podman runtime behavior using the captured OCI fixtures.
- [ ] WS05-P6-03: capture and qualify OrbStack and Rancher Desktop shared-folder behavior.
- [ ] WS05-P6-04: qualify Docker Desktop runtime behavior using the captured OCI fixtures.
- [ ] WS05-P6-05: capture and qualify Lima runtime behavior.
- [ ] WS05-P6-06: publish the macOS runtime adapter qualification and policy decision.

## podman-rootful (THE-2131)

- [x] Gate `podman-rootful` to Linux in `backend_runs_on` and add the macOS remedy text.
- [x] Add the `platform-macos` spec delta and update the backends help page.
