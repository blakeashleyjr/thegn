# WS03-P0-02: exec cost of the confinement helper (self-exec vs small static binary)

Decision input for WS03-P1-01, WS03-P1-06 (helper entrypoint) and WS03-P1-06b
(materialisation). Procedure:
[`WS03-P0-02`](../../superpowers/specs/sandbox-remote-spikes/WS03-P0-02.md).
Script: `scripts/spikes/ws03-p0-02.sh`, probe crate `scripts/spikes/probes/exec-cost/`.

## Decision

**Self-exec: `thegn __sandbox-exec`.** No `[[bin]] thegn-confine-exec`, and the
packaging list stays as it is.

- Rule: if self-exec's p95 overhead over `/bin/true` is above 8 ms on either
  machine, ship `[[bin]] thegn-confine-exec`; otherwise use self-exec.
- Measured on x86_64: p95 overhead 6.56 ms (run 1) and 6.41 ms (run 2). Both are
  below 8 ms.
- **aarch64 unverified (x86_64 only).** No aarch64 machine was available. The
  helper stays dev-channel on aarch64 until a measurement exists. Run the same
  command on the `ubuntu-24.04-arm` runner or on a device, then add a section
  here. If aarch64 is above 8 ms, the rule flips the decision to the small binary
  on every platform.
- **Caveat: this is not the named dev host.** The plan's dev host is x86_64 with
  kernel 7.2.15 (Ryzen AI 9 HX 370). These numbers come from a 4-vCPU cloud VM
  (Xeon @ 2.10 GHz, KVM guest, kernel 6.18.44). That machine is probably slower
  than the dev host, so its numbers are likely an upper bound, but the dev-host
  run has not been done. Treat the x86_64 verdict as provisional until it has.

### Both comparisons (WS03 plan section 3.6)

| Comparison | Limit | Self-exec (run 1 / run 2) | Static (run 1 / run 2) | Result |
|---|---|---|---|---|
| Spike trigger: bare-exec p95 overhead | > 8 ms ships the small binary | 6.56 / 6.41 ms | 0.31 / 0.23 ms | self-exec passes |
| Whole-helper p95 overhead budget | ≤ 10 ms (2 ms kept for Landlock and seccomp) | 6.56 / 6.41 ms, leaving 3.4–3.6 ms | 0.31 / 0.23 ms | self-exec passes |
| Whole-helper p50 overhead budget | ≤ 4 ms | **5.42 / 5.12 ms** | 0.18 / 0.16 ms | **self-exec fails** |

**Open question for the owner.** The issue's decision rule uses only the p95
trigger, so the rule selects self-exec. On this machine, however, the bare
self-exec already costs more than the whole-helper **p50** budget of 4 ms,
before any Landlock or seccomp work. The small static binary costs about 0.2 ms
at both percentiles. If the 4 ms p50 budget is binding, this record supports
`thegn-confine-exec` instead. The decision above follows the rule as written. A
dev-host run should settle whether the p50 miss holds on the reference machine.

## Where the self-exec time goes

`LD_DEBUG=statistics thegn __sandbox-exec -- /bin/true` reports **209,999
relative relocations** plus 2,477 symbol relocations. Relocation processing
takes about 80% of the dynamic loader's cycles (0.8–1.0 M cycles). The cost the
loader does not count is page faults: applying those relocations dirties the
4 MB RELRO region (`mprotect(…, 4030464, PROT_READ)`). `strace -r` shows about
3.2 ms passing before that `mprotect` and about 1.3 ms in the `execve` of the
146 MB image. The binary also loads `libstdc++`, `libasound`, `libc` and
`libgcc_s`; the static binary loads none of them. In short, the cost comes from
the PIE's size and dynamic linking, not from anything thegn does before
dispatch: the throwaway dispatch was the first statement of `run_main`.

## Raw numbers (x86_64)

Machine: Linux 6.18.44-fc-v1607 x86_64, `Intel(R) Xeon(R) Processor @ 2.10GHz`,
4 vCPUs, 16 GB, KVM guest. DMI product name: unknown. Governor: unknown (there
is no `cpufreq` in the guest, so it cannot be pinned). Toolchain: rustc 1.100.1.

Images:

| Image | Bytes | Notes |
|---|---|---|
| `thegn` (release, `-p thegn-host --bin thegn`, thin LTO, stripped) | 145,697,144 | dynamic PIE; `.rela.dyn` size 0x4bc498 (about 207k entries) |
| `confine-exec-static` (musl, `opt-level="z"`, fat LTO, `panic=abort`, stripped) | 402,104 | static, built for `x86_64-unknown-linux-musl` |

Timings are wall time per spawn-and-wait in µs. Subjects ran interleaved, with
20 warm-up rounds and then 500 measured runs each:

| Run | Subject | p50 | p95 | min | max | Overhead p50 | Overhead p95 |
|---|---|---|---|---|---|---|---|
| 1 (2026-12-14T13:23Z) | `/bin/true` | 1264 | 1616 | 954 | 6104 | — | — |
| 1 | self-exec | 6681 | 8176 | 5435 | 13223 | 5417 | 6560 |
| 1 | static | 1443 | 1929 | 1134 | 4326 | 179 | 313 |
| 2 | `/bin/true` | 1181 | 1620 | 920 | 10125 | — | — |
| 2 | self-exec | 6300 | 8033 | 5110 | 11592 | 5119 | 6413 |
| 2 | static | 1342 | 1851 | 1119 | 5547 | 161 | 231 |

SHA-256 of each image, timed with `sha256sum`, best of 5, warm page cache:

| Image | Run 1 | Run 2 |
|---|---|---|
| `thegn` (146 MB) | 118.7 ms | 114.7 ms |
| `confine-exec-static` (0.4 MB) | 3.8 ms | 3.6 ms |

The `thegn` hash matches the plan's estimate of about 0.1 s for the
once-per-process materialisation hash (WS03-P1-06b), which must stay off the
event loop.

## Commands

```sh
# 1. Throwaway dispatch, applied but never committed, as the first statement of
#    run_main in crates/thegn-host/src/main.rs (ahead of the __lead-netbridge and
#    --voice-worker early dispatches, mem::tune_allocator and clap):
#      if argv[1] == "__sandbox-exec" { find "--"; Command::new(rest[0]).args(..).exec() }
cargo build --release -p thegn-host --bin thegn      # 17m59s on 4 vCPUs
cp target/release/thegn "$SCRATCH/thegn-selfexec"
git checkout crates/thegn-host/src/main.rs           # drop the throwaway

# 2. Measurement, twice (the musl target was installed, so the probe is static musl)
rustup target add x86_64-unknown-linux-musl
THEGN_SELF_EXEC_BIN="$SCRATCH/thegn-selfexec" scripts/spikes/ws03-p0-02.sh "$SCRATCH/ev-x86" 500
THEGN_SELF_EXEC_BIN="$SCRATCH/thegn-selfexec" scripts/spikes/ws03-p0-02.sh "$SCRATCH/ev-x86-2" 500

# 3. Attribution
LD_DEBUG=statistics "$SCRATCH/thegn-selfexec" __sandbox-exec -- /bin/true
strace -r -o st.txt "$SCRATCH/thegn-selfexec" __sandbox-exec -- /bin/true
```

## If `thegn-confine-exec` is chosen

This applies if the aarch64 or dev-host run exceeds the 8 ms p95 trigger, or
if the owner makes the 4 ms p50 budget binding. In that case WS03-P1-06 and
P1-06b target the small binary, and the following changes:

- **Cargo:** add `[[bin]] thegn-confine-exec`, sharing the same entrypoint code
  as `__sandbox-exec`. Build it static (musl) and size-optimised; about 0.4 MB
  was measured here.
- **nix `postInstall`** (`nix/package.nix`): install `thegn-confine-exec` beside
  `thegn`. Because the binary is static, it needs no dev-channel rename beyond
  the existing `binName` scheme. Also add it to `nix/release-package.nix`,
  which today runs `install -Dm755 thegn …` and `autoPatchelf` only for `thegn`.
- **Installer list:** every installer or bootstrap list that ships `thegn`
  (`nix/release-package.nix`, `scripts/lib/bootstrap-artifacts.sh`) gains the
  helper.
- **`smoke-pkg`** (`justfile`): assert that the packaged
  `bin/thegn-confine-exec` exists and that
  `thegn-confine-exec __sandbox-exec -- true` exits 0.
- **check-cross stub `main`:** non-Linux targets need a stub `main` (an
  error-exit) so that `check-cross` and the Windows/macOS checks still build the
  bin target.
- **Materialisation (B19), unchanged except for the source image:**
  content-addressed under `$XDG_STATE_HOME/thegn/bin/<sha256>/`, a 0500 file in
  a 0700 directory, bound read-only into the sandbox, never run via
  `current_exe()`. The image SHA-256 is computed once per process, off the loop;
  that is about 4 ms for the small binary versus about 115 ms for `thegn`.

If self-exec stands, which is this record's decision: no new binary, no
packaging change, and WS03-P1-06b hashes the `thegn` image once per process
(about 0.1 s) off the event loop.
