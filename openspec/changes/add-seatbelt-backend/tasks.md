# Tasks — shared Seatbelt SBPL generator

## 1. Independent writer foundation

- [x] 1.1 [WS05-P1-01] Add the target-independent SBPL operation table,
      complete profile and rule renderers, typed filters, validated parameter
      keys, escaping, deterministic output, and unfiltered outbound guard.
- [x] 1.2 [WS05-P1-01] Route the complete plugin profile through the core
      writer while preserving plugin system grants and network behavior.
- [x] 1.3 [WS05-P1-02] Add a Linux syntax lint and full-profile plugin goldens.
- [ ] 1.4 [WS05-P1-02] Extend syntax lint and fixtures as new writer forms are
      introduced; compile every pane golden with its parameter list on the
      owner's Mac and record the existing THE-536D real-Mac test results.

## 2. Pane Seatbelt policy — pending the THE-2104 decision record

- [ ] 2.1 [WS05-P1-03] Add path resolution and precedence using the evidence-
      selected firmlink and home-link behavior.
- [ ] 2.2 [WS05-P1-04, WS05-P1-05] Add base tables with provenance, lower
      `SandboxSpec`, mounts, git plan, hidden paths, network policy, and the
      exact tty rule and parameter; keep trailing denies last.
- [ ] 2.3 [WS05-P1-06] Add standard, sealed, open, network-mode, and spaced-
      worktree-path pane goldens; lint every fixture and test no unfiltered
      outbound rules and last-position deny tails across profiles and modes.
      Add `sealed_denies_real_home_and_tmp`,
      `standard_denies_hidden_paths_after_home_read`, `nat_is_ip_only`,
      `none_has_no_ip_rules`, `control_dirs_denied_last`,
      `tty_rule_is_exact_param`, and `profile_under_64k`.
- [ ] 2.4 [WS05-P2-02] Bind the tty at spawn and integrate the pane launcher.

## 3. Final validation

- [ ] 3.1 Validate the OpenSpec change, run the Linux lint on every golden, and
      record the owner-Mac golden compilation and THE-536D real-Mac results.

## 4. Daemon denial stream — THE-3031

- [ ] 4.1 [WS05-P3-02, THE-3031] Supervise one bounded unified-log child for
      registered pane tags, including permission refusal latching, replacement
      startup ordering, and child reap on final removal or shutdown.
