# Clean up failed provider provisioning and explain blocked Nix egress

Linear: THE-2800

## Why

`env up` can fail after creating a billable sandbox and leave it running. On
Vercel, its default-deny policy can also block the Nix installer and binary
cache, leaving users to wait through repeated network timeouts without a clear
configuration hint.

## What changes

- Destroy a provider sandbox created by the current provisioning attempt when
  that attempt fails, and report whether cleanup succeeded. Preserve pre-existing
  sandboxes.
- Before a Vercel Nix plan runs, identify missing egress to the installer,
  release and cache hosts and GitHub, then name `egress`, `egress_allow`, and the
  required hosts in the error.
- Keep the Vercel egress default and all sandbox security defaults unchanged.

## Verification

- Add regression coverage for rollback of a newly created sandbox and the
  Vercel Nix egress hint.
