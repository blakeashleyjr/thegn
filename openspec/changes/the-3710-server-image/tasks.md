## Implementation

- [x] Add the versioned server OCI image derivation and flake output.
- [x] Add the generic image publish recipe and container smoke script.
- [x] Document the server image package.
- [ ] Integrate image building and registry publication with the release workflow.

## Verification

- [ ] Run the image smoke script on a Linux host with Nix and podman.
- [ ] Confirm tagged publication against a host recipe's registry.
