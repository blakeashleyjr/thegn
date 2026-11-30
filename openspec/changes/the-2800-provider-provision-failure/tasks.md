## 1. Provider provisioning cleanup

- [x] 1.1 Roll back a sandbox created by a provisioning attempt when provisioning
      returns an error; leave pre-existing sandboxes untouched and report the
      cleanup result.
- [x] 1.2 Add regression coverage for destroy-on-failure and Vercel Nix egress
      hints.

## 2. Egress diagnostics

- [x] 2.1 Fail a Vercel Nix plan before execution when required hosts are
      blocked, naming the config keys and hosts without changing policy.
- [x] 2.2 Record focused verification results in the issue handoff.
