# Linux confinement API spike: evidence record

**Status: partial, fail closed.** This fix-up corrects API and source claims, but
does not turn the source probe into observed evidence. No build, test, child
probe, or BPF disassembly was run for this pass. The current machine reports
Linux `7.3.8`, x86_64; its Landlock ABI was not queried. The issue's designated
host is Linux `7.2.15`, Landlock ABI 10, x86_64. These are different
environments. Unobserved behavior remains **no (unverified)** for downstream
decisions.

The source probe is `scripts/spikes/probes/confine-apis/`, invoked by
`scripts/spikes/ws03-p0-01.sh`. Its current `udp` feature names
`AccessNet::BindUdp` and `AccessNet::ConnectUdp`; Landlock 0.4.7
[`AccessNet`](https://github.com/landlock-lsm/rust-landlock/blob/v0.4.7/src/net.rs#L707-L719)
defines only `BindTcp` and `ConnectTcp`. This API absence is confirmed by the
pinned source, not by compiling the probe. Kernel v7.2 instead defines the UDP UAPI rights
`LANDLOCK_ACCESS_NET_BIND_UDP` and
`LANDLOCK_ACCESS_NET_CONNECT_SEND_UDP`, both added in ABI 10. The old
`LANDLOCK_ACCESS_NET_CONNECT_UDP` name is not the UAPI constant.

| Symbol or behavior                                              | Crate version               | Available                    | How shown (test name and result)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | Fallback if no                                                                                                                                                                                                                              |
| --------------------------------------------------------------- | --------------------------- | ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| UDP network rights (`BindUdp`, `ConnectUdp`)                    | landlock 0.4.7              | **No**                       | Pinned [`src/net.rs`](https://github.com/landlock-lsm/rust-landlock/blob/v0.4.7/src/net.rs#L707-L719) has only `BindTcp` and `ConnectTcp`. The `udp` probe was not compiled or run. On the designated ABI 10 host the planned child command is `confine-apis-spike landlock udp`; neither its crate result nor an independent raw-fallback result was captured.                                                                                                                                                                                                                                      | Use raw `landlock_add_rule` with UAPI `LANDLOCK_ACCESS_NET_BIND_UDP` and `LANDLOCK_ACCESS_NET_CONNECT_SEND_UDP` (kernel v7.2 [`include/uapi/linux/landlock.h`](https://github.com/torvalds/linux/blob/v7.2/include/uapi/linux/landlock.h)). |
| `AccessFs::ResolveUnix`                                         | landlock 0.4.7              | **No (unverified)**          | Planned child: `confine-apis-spike landlock resolve_unix`, on designated host `7.2.15`, ABI 10, x86_64; not run.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | If the pinned crate API is absent, use raw `landlock_add_rule` with `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` from kernel v7.2 `include/uapi/linux/landlock.h` (ABI 9).                                                                             |
| `Scope::AbstractUnixSocket`                                     | landlock 0.4.7              | **No (unverified)**          | Planned child: `confine-apis-spike landlock scope_abstract`, on designated host `7.2.15`, ABI 10, x86_64; not run.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | If the pinned crate API is absent, use raw `landlock_create_ruleset` with `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET` from kernel v7.2 `include/uapi/linux/landlock.h` (ABI 6).                                                                   |
| `Scope::Signal`                                                 | landlock 0.4.7              | **No (unverified)**          | Planned child: `confine-apis-spike landlock scope_signal`, on designated host `7.2.15`, ABI 10, x86_64; not run.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | If the pinned crate API is absent, use raw `landlock_create_ruleset` with `LANDLOCK_SCOPE_SIGNAL` from kernel v7.2 `include/uapi/linux/landlock.h` (ABI 6).                                                                                 |
| Per-right `CompatLevel::{HardRequirement, BestEffort}` behavior | landlock 0.4.7              | **No (unverified)**          | Existing `fs-v6-hard` and `fs-v6-best` probe cases request the same ABI 6 filesystem rights. The cases were not run, and switching compatibility level alone does not request a right newer than ABI 6. The designated host is ABI 10, so a controlled lower ABI is required to exercise a dropped right; no such child result exists.                                                                                                                                                                                                                                                               | Treat any required right not proven enforced as a hard failure. Best-effort may omit optional rights only when policy permits.                                                                                                              |
| `RestrictionStatus` fields and required-right decision          | landlock 0.4.7              | **No (unverified behavior)** | Pinned [`ruleset.rs`](https://github.com/landlock-lsm/rust-landlock/blob/v0.4.7/src/ruleset.rs#L2227-L2304) declares fields `ruleset`, `no_new_privs`, `landlock`, `log_same_exec`, `log_new_exec`, `log_subdomains`, and `all_threads`. `RulesetStatus` variants are `FullyEnforced`, `PartiallyEnforced`, and `NotEnforced`. No child result was captured. `ruleset` summarizes aggregate enforcement; it does not identify which right was dropped.                                                                                                                                               | Fail closed: a policy with required rights proceeds only when each required right is independently established as enforced; aggregate partial status cannot identify a missing required right.                                              |
| `SeccompCmpArgLen::Dword`                                       | seccompiler 0.5.0           | **No (unverified behavior)** | Planned child `seccomp dword` applies the generated program and attempts plain `TIOCSTI` (`0x5412`) and `TIOCSTI                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | (1 << 32)`; no result was captured. A control must distinguish filter `EPERM`from the underlying`/dev/null` ioctl denial (`ENOTTY`).                                                                                                        | Hand-written BPF that loads and compares the low 32 bits of `args[1]`. |
| `SeccompCmpOp::MaskedEq` with `Dword`                           | seccompiler 0.5.0           | **No (unverified behavior)** | Planned child `seccomp masked` and `dump masked`; neither ran. No plain/high-word results or single-rule disassembly is available.                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | Hand-written BPF that masks and compares the low 32 bits of `args[1]`.                                                                                                                                                                      |
| seccompiler architecture prologue and composition               | seccompiler 0.5.0           | **No (unverified behavior)** | seccompiler 0.5.0's [`TargetArch` selection](https://github.com/rust-vmm/seccompiler/blob/v0.5.0/src/backend/mod.rs#L71-L102) accepts an explicit target, but the current probe derives it from the running process and does not emit separate x86_64 and AArch64 programs. No generated instruction stream was captured. The one-rule disassembly and architecture branch/action are therefore unknown. The downstream design's caller prologue checks the accepted architecture, then x32 on x86_64, before the seccompiler table; the generated check's branch and composition remain unverified. | Retain the caller's architecture and x32 checks. Do not rely on composition until one-rule generated output is captured for both targets and its branch/action is inspected.                                                                |
| `open_tree_attr` syscall number, x86_64 and AArch64             | Linux kernel syscall tables | **Yes: 467 on both**         | x86_64 has its own native entry, `467 common open_tree_attr`, in [`arch/x86/entry/syscalls/syscall_64.tbl`](https://github.com/torvalds/linux/blob/master/arch/x86/entry/syscalls/syscall_64.tbl). AArch64's `arch/arm64/tools/syscall_64.tbl` is a symlink to [`scripts/syscall.tbl`](https://github.com/torvalds/linux/blob/master/scripts/syscall.tbl), whose shared entry is also 467. These table sources establish both numbers; no target execution was performed.                                                                                                                            | None. Keep the number 467 for both targets.                                                                                                                                                                                                 |

## Evidence still required

The issue designates a Linux `7.2.15`, ABI 10, x86_64 host. The prior record's
local `uname -r` observation is `7.3.8`; it is not the designated host. The
spike runner records `uname -r`, `rustc -V`, workspace MSRV, and raw ABI output
with `confine-apis-spike abi`. It then captures each child command's stdout,
stderr, and exit status. None of those commands was run in this fix-up.

For compatibility evidence, the existing `fs-v6-*` cases exercise only rights
available under ABI 6. A revised probe must request a right unsupported by a
controlled lower ABI, and record both `BestEffort` and `HardRequirement` child
results with the effective ABI. It must separately show full enforcement for
the supported-right control. A `RestrictionStatus` result is aggregate and
cannot prove which particular right was omitted.

For seccomp, capture plain and high-word-set ioctl results with the `/dev/null`
`ENOTTY` control, then disassemble a program containing one masked ioctl rule.
Capture output for explicit `TargetArch::x86_64` and `TargetArch::aarch64`, using
each target's ioctl syscall number. Record the architecture check's actual
branch and action, the low/high argument-word loads, and how that check composes
with the caller's architecture and x32 checks. The current inherited dump has
four rules and the runner only applies the generated program; neither suffices
as this evidence.

## MSRV and dependency declaration

Landlock 0.4.7's [manifest](https://github.com/landlock-lsm/rust-landlock/blob/v0.4.7/Cargo.toml)
declares `rust-version = "1.71"`, so its declared floor is at most the issue's
Rust 1.89 threshold. seccompiler 0.5.0's [manifest](https://github.com/rust-vmm/seccompiler/blob/v0.5.0/Cargo.toml)
declares no `rust-version`; its manifest has only the `json` feature and no `apply`
feature. A matching downstream Linux-only optional dependency setup is:

```toml
[target.'cfg(target_os = "linux")'.dependencies]
landlock = { version = "=0.4.7", optional = true }
seccompiler = { version = "=0.5.0", optional = true }

[features]
apply = ["dep:landlock", "dep:seccompiler"]
```

The pinned crates were not built with Rust 1.89, and seccompiler's missing
declared floor does not establish compatibility. No evidence-based pin change
can be selected without that build. This checkout separately declares
`rust-version = "1.96"` in the workspace `Cargo.toml`; a build at that floor
would not answer the issue's 1.89 question. Compatibility with 1.89 remains
unverified and fail-closed.
