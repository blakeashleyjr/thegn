# Tasks

## 1. Live verification and decision record

- [ ] 1.1 On a Linux host with working KVM and a manually installed smolvm,
      capture the version, install method, checksum, host facts, raw output,
      and result for all 16 checks in `verification.md`.
- [ ] 1.2 On the owner's Mac, record the macOS rows separately; do not substitute
      Linux evidence. If unavailable, record the reason and leave macOS out of
      `live_tested_on`.
- [ ] 1.3 Apply every decision rule from THE-2090 to the observed results before
      WS07-P2-03 starts. A failed path-preserving mount check keeps smolvm
      unshipped; absent read-only/discard rootfs support means
      `read_only_root = "unsupported"` and sealed refusal.
- [ ] 1.4 Keep the shipped definition and runtime implementation in their
      downstream work items. This change records evidence and requirements only.

## 2. Validation

- [ ] 2.1 Run `openspec validate --all --strict` after the evidence record is
      complete.
