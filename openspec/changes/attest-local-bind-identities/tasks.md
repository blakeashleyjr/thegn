- [x] Require identities for all local writable non-cache OCI bind sources.
- [x] Refuse local writable OCI bind sources whose final component is a symlink.
- [x] Add a structured refusal when source identity is unavailable.
- [x] Test fail-closed identity admission and post-create replacement detection.
- [ ] Add fd-backed mounts for native backends or engine-side attestation for OCI.
- [ ] Add synchronized backend-open race tests for directories, files, symlinks,
      hard links, renames, mount points, and ancestor replacement.
- [ ] Report race-safe, post-create-only, and unsupported mount attestation in
      capability/status output.
- [ ] Add bounded cleanup verification for failed OCI removal and systemd units.
