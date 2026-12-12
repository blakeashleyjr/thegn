# Linux confinement API spike: evidence record

**Status: partial, fail closed.** The standalone probe is present at
`scripts/spikes/probes/confine-apis/`, with runner
`scripts/spikes/ws03-p0-01.sh`. Neither was built or run for this record because
this lane forbids builds and tests. The available machine reports Linux
`7.3.8`, x86_64; its Landlock ABI was not queried. It is not evidence for the
issue's designated kernel `7.2.15`, ABI 10 host. Every unproven crate API below
is recorded as **no (unverified)** for downstream fail-closed decisions. This
does not assert that the crate lacks the API.

The probe source names the intended cases; all results remain pending. No
throwaway tests or captured BPF disassembly are available in this checkout.

| Symbol or behavior | Crate version | Available | How shown (test name and result) | Fallback if no |
| --- | --- | --- | --- | --- |
| `AccessNet::{BindUdp, ConnectUdp}` UDP rights | landlock 0.4.7 | **No (unverified)** | `udp` feature / `landlock udp` child: not run | Raw `landlock_add_rule` with `LANDLOCK_ACCESS_NET_BIND_UDP` and `LANDLOCK_ACCESS_NET_CONNECT_UDP`; verify the constants in the target kernel UAPI headers. |
| `AccessFs::ResolveUnix` | landlock 0.4.7 | **No (unverified)** | `resolve_unix` feature / `landlock resolve_unix` child: not run | Raw `landlock_add_rule` with the matching `LANDLOCK_ACCESS_FS_*` constant, verified against the target kernel headers. |
| `Scope::AbstractUnixSocket` | landlock 0.4.7 | **No (unverified)** | `scope_abstract` feature / `landlock scope_abstract` child: not run | Raw `landlock_create_ruleset` with the matching scope flag constant, after confirming the kernel UAPI operation and constant. |
| `Scope::Signal` | landlock 0.4.7 | **No (unverified)** | `scope_signal` feature / `landlock scope_signal` child: not run | Raw `landlock_create_ruleset` with the matching scope flag constant, after confirming the kernel UAPI operation and constant. |
| Per-right `CompatLevel::{HardRequirement, BestEffort}` behavior | landlock 0.4.7 | **No (unverified)** | `fs-v6-hard` and `fs-v6-best` are source cases, but neither ran; the probe configures compatibility on the ruleset and does not separately exercise per-right compatibility | Use raw Landlock syscalls and handle `EINVAL` or unsupported rights explicitly; do not rely on best-effort behavior until tested. |
| `RestrictionStatus` fields and required-right partial-enforcement comparison | landlock 0.4.7 | **No (unverified)** | Probe source prints debug status in `fs-v6-hard` / `fs-v6-best`; neither ran. Required-versus-partial field comparison is not implemented in the probe. | Fail closed when a required right cannot be shown enforced; inspect the crate source and add a field-level probe before relying on status. |
| `SeccompCmpArgLen::Dword` argument comparison | seccompiler 0.5.0 | **No (unverified)** | `seccomp dword`: not run; no plain or high-bits-set `TIOCSTI` result | Hand-written BPF fragment that loads and compares the low 32 bits of `args[1]`. |
| `SeccompCmpOp::MaskedEq` with `Dword` | seccompiler 0.5.0 | **No (unverified)** | `seccomp masked` and `dump masked`: not run; no ioctl result or disassembly | Hand-written BPF fragment that masks and compares the low 32 bits of `args[1]`. |
| seccompiler architecture prologue and composition with a caller prologue | seccompiler 0.5.0 | **No (unverified)** | `dump masked` would report whether generated instructions load `seccomp_data.arch` at offset 4; not run. Combined-prologue behavior is not covered by the probe. | Keep the explicit caller-written architecture check before the rule table; inspect generated BPF and jump flow before composing the filters. |
| `open_tree_attr` syscall number, x86_64 and aarch64 | Linux kernel UAPI | **Yes: 467 on both** | The upstream generic UAPI header defines `__NR_open_tree_attr` as 467. x86_64 and aarch64 use this generic number. Header evidence only; neither target was probed. Source: [Linux `asm-generic/unistd.h`](https://github.com/torvalds/linux/blob/master/include/uapi/asm-generic/unistd.h#L3515-L3517). | None. The number is 467; retain target compile-time checks. |

## ABI-host evidence still required

The task's host description (`7.2.15`, ABI 10, x86_64) has not been reproduced
or captured. The current machine reports `7.3.8` x86_64, which alone does not
establish its Landlock ABI. Run the probe's `abi` command on the designated host
to capture `host_landlock_abi=10`, then run each Landlock case in a child and
retain stdout, stderr, and exit status. Add cases for a supported right and a
right above the host ABI under both `BestEffort` and `HardRequirement`; record
the exact `RestrictionStatus` fields and variants and the required-right
comparison. The supplied probe source does not currently demonstrate these
cases.

On that host, capture all three seccomp cases and `dump masked`. The evidence
must show plain and high-32-bits-set ioctl behavior, whether the generated code
loads offset `0x18` (low 32 bits of `args[1]`) and omits offset `0x1c`, and the
architecture check's instructions and composition with the caller prologue.
The supplied probe targets only the running architecture; compile for AArch64
separately if target selection is supported. No disassembly can be included
until this capture exists.

Keep the proof privilege-free and bounded: each irreversible
`restrict_self` or `apply_filter` call belongs in a child process, with a fixed
timeout. Retain the exact command, toolchain, kernel release, ABI output, and
per-case output.

## MSRV

The issue states workspace Rust 1.89, but this checkout's `Cargo.toml` declares
`rust-version = "1.96"`. That discrepancy needs coordinator reconciliation.
The published `rust-version` values for `landlock 0.4.7` and `seccompiler
0.5.0` were not captured, and no build was run. Compatibility with either 1.89
or 1.96 is therefore **unverified**. Keep the requested exact dependency pins
until crate metadata and a build on the reconciled workspace toolchain are
recorded.
