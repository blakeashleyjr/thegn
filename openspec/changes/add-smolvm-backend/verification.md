# smolvm live verification record

## Status: unverified; downstream definition blocked

No smolvm runtime check was run in this worktree environment. This is a local
preflight record, not evidence from the named Linux KVM dev box in the issue
brief, and it does not establish whether smolvm is installable on that intended
host. The worktree environment is NixOS 27.05 (`7.3.8 #1-NixOS x86_64`) on an
AMD Ryzen AI 9 HX 370 w/ Radeon 890M; it has no `/dev/kvm`. The existing
`~/.local/bin/smolvm` link resolves to `~/.smolvm/smolvm`, but its interpreter
is unavailable here. No fresh install was attempted because this environment
does not have KVM and is not the intended Linux host. The smolvm version,
installation method, and checksum are therefore unavailable here. No machine
was created, and no runtime output was captured.

Exact local preflight commands and outcomes:

| Command                                 | Exit status | Raw output / observation                                                                                          |
| --------------------------------------- | ----------- | ----------------------------------------------------------------------------------------------------------------- |
| `readlink -f "$HOME/.local/bin/smolvm"` | 0           | `$HOME/.smolvm/smolvm`                                                                                            |
| `test -e /dev/kvm`                      | 1           | No output; `/dev/kvm` is absent.                                                                                  |
| `test -r /dev/kvm -a -w /dev/kvm`       | 1           | No output; `/dev/kvm` is not both readable and writable.                                                          |
| `"$HOME/.local/bin/smolvm" --version`   | 126         | `/run/current-system/sw/bin/bash: $HOME/.local/bin/smolvm: /bin/bash: bad interpreter: No such file or directory` |

These results show only that the worktree environment could not run the
existing launcher and lacked KVM. They do not answer THE-141's fallback for its
named Linux dev box. That host still needs an installability attempt or an
explicitly recorded reason the host could not be accessed; WS07-P2-03 remains
blocked until the required Linux results exist.

The owner's Mac was not available in this session. The Mac rows are separately
marked not run; no Linux result substitutes for them. Since the spike did not
start, there are no spike machines to delete. No VMM process was launched.

## Host and version

| Host ID                                            | Platform facts                                                                                       | smolvm version                                  | Install method                                                                                                                                   | Checksum    |
| -------------------------------------------------- | ---------------------------------------------------------------------------------------------------- | ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ | ----------- |
| Worktree environment (not the named Linux dev box) | NixOS 27.05; kernel `7.3.8 #1-NixOS x86_64`; AMD Ryzen AI 9 HX 370 w/ Radeon 890M; `/dev/kvm` absent | unavailable: launcher cannot execute (exit 126) | Existing launcher resolves to `$HOME/.smolvm/smolvm`; no fresh install attempted because this environment lacks KVM and is not the intended host | unavailable |
| Owner-Mac                                          | Not available in this session                                                                        | unavailable                                     | Not run                                                                                                                                          | unavailable |

## Check results

Linux rows use the worktree environment and version `unavailable` as recorded above.
Mac rows use host ID `Owner-Mac` and version `unavailable`. No raw runtime-check
output from smolvm exists because the executable could not start; local
preflight output and statuses are recorded above.

| Check                                                           | Linux result                                         | Mac result                       | Evidence / decision                                                                      |
| --------------------------------------------------------------- | ---------------------------------------------------- | -------------------------------- | ---------------------------------------------------------------------------------------- |
| 1. Lifecycle, exec modes, exit codes and missing-machine errors | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | No verb, flag, exit-code, or stderr conclusion.                                          |
| 2. `machine ls --json` shape and label round-trip               | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | No JSON shape or label conclusion.                                                       |
| 3. Absent, stopped, and running `machine status --json`         | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | No status text or exit-code conclusion.                                                  |
| 4. Path-preserving directory volume                             | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Load-bearing check remains unresolved; do not ship smolvm or start WS07-P2-03.           |
| 5. Host ownership and mode of guest writes                      | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | `-u uid:gid` requirement remains unresolved.                                             |
| 6. `-w` for exec and create                                     | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Workdir behavior remains unresolved.                                                     |
| 7. Network disabled by default                                  | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Egress claim remains unverified.                                                         |
| 8. `--net --block-private` isolation                            | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Private, loopback, gateway, and LAN reachability remain unverified.                      |
| 9. `--allow-host` pinning                                       | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Hostname reachability and resolution timing remain unverified.                           |
| 10. `--secret-env` persistence and argv exposure                | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Secret support remains unverified.                                                       |
| 11. Explicit `--name` versus `SMOLVM_MACHINE_NAME`              | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Wrapper environment-clearing requirement remains unresolved.                             |
| 12. Branch, mounts, pause/resume, and identity                  | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Fork identity and repeated mount behavior remain unresolved.                             |
| 13. Guest process after exec client closes                      | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | `kill_tree` behavior remains unverified.                                                 |
| 14. Default image and size                                      | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | Default image remains unknown.                                                           |
| 15. Read-only/discard rootfs and write persistence              | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | `read_only_root` remains unknown; sealed admission must retain the conservative refusal. |
| 16. Resident process count and RSS                              | not run: no `/dev/kvm`; launcher interpreter missing | not run: owner's Mac unavailable | No measured count or RSS; process inventory and soak limits remain unverified.           |

## Decision-rule outcomes

- **Installability / THE-141:** unresolved for the named Linux dev box. The
  worktree preflight failure above is from a separate environment and does not
  satisfy the owner decision's fallback. No fresh install was attempted here;
  the named host still needs the installability result. macOS remains unrun.
- **Check 4 / shipped status:** unresolved. No path-preserving result exists;
  smolvm remains reserved and WS07-P2-03 is blocked pending a runnable host.
- **CLI argv differences:** unknown. No live CLI surface was observed, so the
  plan's argv template must not be treated as live-verified or corrected from
  this run.
- **Check 5 / ownership:** unknown. Whether the template must always pass
  `-u uid:gid` remains unresolved.
- **Checks 7–9 / network:** unknown. No egress leak was observed or ruled out;
  the `native:hostname-at-start` claim is not confirmed.
- **Check 10 / secrets:** unknown. Secret support and whether the manifest must
  declare `secrets = "unsupported"` remain unresolved.
- **Check 11 / hostile environment:** unknown. Whether the wrapper requires
  `env_clear` remains unresolved.
- **Check 12 / fork and mount behavior:** unknown. Fork identity and repeated
  `-v` behavior are not established.
- **Check 13 / exec-session close:** unknown. No conclusion about guest process
  survival or `kill_tree` can be made.
- **Check 14 / default image:** unknown. The default image and its size are not
  established.
- **Check 15 / read-only rootfs:** unknown. No rootfs option was inspected;
  retain the conservative sealed refusal unless a later run proves an
  appropriate read-only or discard option.
- **Check 16 / resident processes:** unknown. No process count or RSS was
  measured; process inventory and soak limits remain open.
- **Measured version / `version_req` lower bound:** unavailable. No version was
  returned, so do not finalize the lower bound.

No spike machine or VMM process was launched by this run.

## Strict OpenSpec validation

Attempted from the worktree root:

```text
$ openspec validate --all --strict
/run/current-system/sw/bin/bash: line 1: openspec: command not found
exit status: 127
```

Strict validation remains unverified. This environment has no `openspec`
executable, so the acceptance criterion must be rerun where the CLI is
available; hardware availability does not affect this validation requirement.
