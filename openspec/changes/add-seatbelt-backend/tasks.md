# Tasks — shared Seatbelt SBPL generator

## 1. Independent writer foundation

- [x] 1.1 Add the target-independent SBPL operation table, profile rules,
      quoting, deterministic renderer, and unfiltered outbound guard.
- [x] 1.2 Route plugin path-rule rendering through the core writer while
      preserving the existing escaped profile spelling.
- [ ] 1.3 Add a syntax lint and goldens for complete plugin and pane profiles.

## 2. Pane Seatbelt policy — blocked on WS05-P0-06 evidence

- [ ] 2.1 Add path resolution and precedence with the evidence-selected
      firmlink and home-link behavior.
- [ ] 2.2 Lower `SandboxSpec`, mounts, git plan, hidden paths, and network
      policy to the SBPL model; keep trailing denies last.
- [ ] 2.3 Bind the exact pane tty at spawn and add pane launcher integration.
- [ ] 2.4 Add standard, sealed, open, network-mode, spaced-path, and plugin
      goldens plus the listed policy regression tests.
