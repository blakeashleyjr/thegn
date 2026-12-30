## Implementation

- [x] Add the versioned server OCI archive derivation and Linux plus Mac flake outputs.
- [x] Add the supervised entrypoint, host serve-option forwarding, and image smoke coverage.
- [ ] Use a fixed runtime directory, clear stale control sockets, and provide the admin wrapper.
- [x] Refuse unsandboxed local agents and report local-agent readiness in doctor (THE-4800).
- [x] Document the server image package and artifact publication workflow.
- [x] Build and retain an image artifact from the admitted release commit.
- [x] Run the image smoke in the release job before retaining the artifact.
- [x] Add artifact-verified, host-parameterized publication with a tagged dry run.

## Verification

- [ ] Run the image smoke script on Linux and native macOS with Nix builders and Podman.
- [ ] Confirm tagged publication against a host recipe's registry.
