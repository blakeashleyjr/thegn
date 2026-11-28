# Tasks — Harden Nix copy proxy lifecycle

## 1. Isolate proxy wrapper files

- [x] 1.1 Create each wrapper in a unique private directory and retain that
      directory for the full Nix copy attempt.
- [x] 1.2 Create the wrapper exclusively with owner-only permissions.
- [x] 1.3 Add regression coverage for a planted legacy path and simultaneous
      wrapper ownership.
