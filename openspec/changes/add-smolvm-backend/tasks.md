# Tasks

## 1. Live verification and decision record

- [ ] 1.1 On the named Linux KVM dev box, attempt the installability check and,
      if runnable, capture the version, install method, checksum, host facts,
      raw output, and result for all 16 checks in `verification.md`. If the host
      cannot be accessed or smolvm cannot be installed, record the exact reason
      and command evidence. The current worktree preflight does not satisfy this
      task or THE-141's fallback.
- [ ] 1.2 On the owner's Mac, record the macOS rows separately; do not substitute
      Linux evidence. If unavailable, record the reason. Missing Mac rows do not
      block writing the definition, but they must remain unverified and the Mac
      must be omitted from `live_tested_on` until those rows pass.
- [ ] 1.3 Gate the work separately: all required Linux live results and applied
      decision rules are required before starting WS07-P2-03; an installability
      failure answers THE-141's fallback but leaves WS07-P2-03 blocked until a
      later Linux session supplies the required results. Activation on a
      platform requires its relevant live checks and applied decision rules;
      claiming macOS support requires passing Mac rows.
      Keep the existing activation restriction: no enter, teardown, or
      liveness code and no matrix-class flip before the CLI surface is verified
      against a real live smolvm install. A failed path-preserving mount check
      keeps smolvm unshipped; absent read-only/discard rootfs support means
      `read_only_root = "unsupported"` and sealed refusal. Verify the rootfs
      option with a same-instance cross-pane check: write a root file in one
      pane, read it from later enters of the same running instance, then
      stop/start and read again; any visible write fails the check.
- [ ] 1.4 Manually complete the observations not established by the probe:
      check 7 DNS lookup; check 9 hostname re-resolution after an IP change;
      check 10 argv while secret-bearing exec is active; and check 16 with one
      idle machine, recording the 60-second count/RSS and post-stop/post-delete
      counts. After cleanup, explicitly verify every machine is deleted and no
      VMM or helper remains; the probe's trap is not cleanup evidence.
- [ ] 1.5 Keep the shipped definition and runtime implementation in their
      downstream work items. This change records evidence and requirements only.

## 2. Validation

- [ ] 2.1 Run and record `openspec validate --all --strict` against the proposed
      change, including the unverified fallback record when that is the
      deliverable. This strict validation is required independently of the next
      hardware session.
