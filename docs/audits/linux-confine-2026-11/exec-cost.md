# WS03-P0-02: exec cost of the confinement helper (self-exec vs small static binary)

Decision input for WS03-P1-01, WS03-P1-06 (helper entrypoint) and WS03-P1-06b
(materialisation). Procedure:
[`WS03-P0-02`](../../superpowers/specs/sandbox-remote-spikes/WS03-P0-02.md).
Script: `scripts/spikes/ws03-p0-02.sh`, probe crate `scripts/spikes/probes/exec-cost/`.

## Decision

**Provisional: no helper shape selected yet.** Keep WS03-P1-06 and P1-06b
blocked on this decision until the specified x86_64 dev-host reference run is
recorded. The current Xeon VM observations are preliminary and do not bound
latency on the dev host.

- Rule: if self-exec's bare-exec p95 overhead over `/bin/true` is above 8 ms on
  either reference machine, ship `[[bin]] thegn-confine-exec`; otherwise use
  self-exec.
- Preliminary Xeon VM observation: p95 overhead 6.56 ms (run 1) and 6.41 ms
  (run 2), leaving 1.44 ms and 1.59 ms below the 8 ms trigger. These runs used
  the PATH-resolved `true`, so they do not verify the required literal
  `/bin/true` subjects and are not the reference measurement.
- The x86_64 dev-host run has not been done. Record the machine model, governor
  or pinned frequency, commands and results below before applying the rule.
- **aarch64 unverified (x86_64 only).** No aarch64 machine was available. The
  helper stays dev-channel on aarch64 until a measurement exists. Run the same
  command on the `ubuntu-24.04-arm` runner or on a device, then add a section
  here. If aarch64 is above 8 ms, the rule flips the decision to the small binary
  on every platform.
- **Reference run pending.** The plan's dev host is x86_64 with kernel 7.2.15
  (Ryzen AI 9 HX 370). The preliminary numbers below come from a 4-vCPU cloud VM
  (Xeon @ 2.10 GHz, KVM guest, kernel 6.18.44). They do not establish an upper
  bound for dev-host latency. The current work machine (`ws-3`, kernel 7.3.8)
  is also not the specified reference host.

### Both comparisons (WS03 plan section 3.6)

| Comparison                            | Limit                                        | Self-exec (run 1 / run 2)                                                                          | Static (run 1 / run 2)                                                                             | Result                                                      |
| ------------------------------------- | -------------------------------------------- | -------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- | ----------------------------------------------------------- |
| Spike trigger: bare-exec p95 overhead | > 8 ms ships the small binary                | 6.56 / 6.41 ms                                                                                     | 0.31 / 0.23 ms                                                                                     | preliminary headroom: 1.44 / 1.59 ms; reference run pending |
| Whole-helper p95 overhead budget      | ≤ 10 ms (2 ms kept for Landlock and seccomp) | unverified: policy and environment setup are omitted                                               | unverified: policy and environment setup are omitted                                               | unverified                                                  |
| Whole-helper p50 overhead budget      | ≤ 4 ms                                       | unverified: policy and environment setup are omitted; preliminary bare-exec p50 was 5.42 / 5.12 ms | unverified: policy and environment setup are omitted; preliminary bare-exec p50 was 0.18 / 0.16 ms | bare-exec p50 is a separate observation                     |

The issue's binary-selection rule uses the bare-exec p95 trigger. The
preliminary bare-exec p50 comparison is separate: self-exec is above the 4 ms
whole-helper p50 budget before Landlock or seccomp, while the static binary is
about 0.2 ms. Whole-helper p50 and p95 remain unverified because this experiment
omits policy and environment setup. The reference run and later setup
measurements are needed to settle those budgets.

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

## Preliminary numbers (Xeon VM, x86_64)

These are retained as preliminary observations only. The script set
`true_bin="$(command -v true)"`; Bash's builtin causes that lookup to return
the token `true`, which the benchmark then resolves through `PATH`. Therefore
the baseline and both payloads did not establish the cost of invoking the
required literal `/bin/true`.
Rerun with the scratch script shown under Reference run; do not apply the
decision rule to these figures.

Machine: Linux 6.18.44-fc-v1607 x86_64, `Intel(R) Xeon(R) Processor @ 2.10GHz`,
4 vCPUs, 16 GB, KVM guest. DMI product name: unknown. Governor: unknown (there
is no `cpufreq` in the guest, so it cannot be pinned). Toolchain: rustc 1.100.1.

Images:

| Image                                                                           | Bytes       | Notes                                                       |
| ------------------------------------------------------------------------------- | ----------- | ----------------------------------------------------------- |
| `thegn` (release, `-p thegn-host --bin thegn`, thin LTO, stripped)              | 145,697,144 | dynamic PIE; `.rela.dyn` size 0x4bc498 (about 207k entries) |
| `confine-exec-static` (musl, `opt-level="z"`, fat LTO, `panic=abort`, stripped) | 402,104     | static, built for `x86_64-unknown-linux-musl`               |

Timings are wall time per spawn-and-wait in µs. Subjects ran interleaved, with
20 warm-up rounds and then 500 measured runs each:

| Run                   | Subject     | p50  | p95  | min  | max   | Overhead p50 | Overhead p95 |
| --------------------- | ----------- | ---- | ---- | ---- | ----- | ------------ | ------------ |
| 1 (2026-12-14T13:23Z) | `/bin/true` | 1264 | 1616 | 954  | 6104  | —            | —            |
| 1                     | self-exec   | 6681 | 8176 | 5435 | 13223 | 5417         | 6560         |
| 1                     | static      | 1443 | 1929 | 1134 | 4326  | 179          | 313          |
| 2                     | `/bin/true` | 1181 | 1620 | 920  | 10125 | —            | —            |
| 2                     | self-exec   | 6300 | 8033 | 5110 | 11592 | 5119         | 6413         |
| 2                     | static      | 1342 | 1851 | 1119 | 5547  | 161          | 231          |

SHA-256 of each image, timed with `sha256sum`, best of 5, warm page cache:

| Image                          | Run 1    | Run 2    |
| ------------------------------ | -------- | -------- |
| `thegn` (146 MB)               | 118.7 ms | 114.7 ms |
| `confine-exec-static` (0.4 MB) | 3.8 ms   | 3.6 ms   |

These are preliminary Xeon VM hash timings. The reference run must time both
images on the specified dev host. The `thegn` hash here is close to the plan's
estimate of about 0.1 s for the once-per-process materialisation hash
(WS03-P1-06b), which must stay off the event loop.

## Reference run (specified x86_64 dev host)

**Pending.** This worktree is on `ws-3` (kernel 7.3.8), not the reference host
(Ryzen AI 9 HX 370, kernel 7.2.15), and no release subjects or image hashes
were measured here. Fill this section from the reference run before marking
THE-2077 done. Record machine model, governor or pinned frequency, exact
commands, p50/p95 for all three subjects, image SHA-256 timings, and apply the
8 ms bare-exec p95 rule to the `/bin/true` results.

| Host detail                                                          | Reference result |
| -------------------------------------------------------------------- | ---------------- |
| Machine model / CPU                                                  | pending          |
| Kernel                                                               | pending          |
| Governor or pinned frequency                                         | pending          |
| Toolchain and release image sizes                                    | pending          |
| `/bin/true` p50 / p95                                                | pending          |
| self-exec `thegn __sandbox-exec -- /bin/true` p50 / p95 and overhead | pending          |
| static helper `-- /bin/true` p50 / p95 and overhead                  | pending          |
| `sha256sum` timing: `thegn` / static helper                          | pending          |
| Decision by bare-exec p95 rule                                       | pending          |

## Commands

```sh
# 1. Throwaway dispatch, applied but never committed, as the first statement of
#    run_main in crates/thegn-host/src/main.rs (ahead of the __lead-netbridge and
#    --voice-worker early dispatches, mem::tune_allocator and clap):
#      if argv[1] == "__sandbox-exec" { find "--"; Command::new(rest[0]).args(..).exec() }
cargo build --release -p thegn-host --bin thegn      # 17m59s on 4 vCPUs
cp target/release/thegn "$SCRATCH/thegn-selfexec"
git checkout crates/thegn-host/src/main.rs           # drop the throwaway

# 2. Preliminary VM measurement, twice (the musl target was installed, so the probe is static musl)
rustup target add x86_64-unknown-linux-musl
THEGN_SELF_EXEC_BIN="$SCRATCH/thegn-selfexec" scripts/spikes/ws03-p0-02.sh "$SCRATCH/ev-x86" 500
THEGN_SELF_EXEC_BIN="$SCRATCH/thegn-selfexec" scripts/spikes/ws03-p0-02.sh "$SCRATCH/ev-x86-2" 500

# 3. Reference run on the named dev host. Keep the change record-only by
#    patching a scratch copy of the script to use the literal /bin/true for
#    baseline and both payloads. Point it back to the repository's probes,
#    then confirm the substitutions before running it.
spike_dir="$(cd "$(dirname scripts/spikes/ws03-p0-02.sh)" && pwd)"
sed -e "s|^here=.*|here=\"$spike_dir\"|" \
  -e 's|^true_bin=.*|true_bin="/bin/true"|' \
  scripts/spikes/ws03-p0-02.sh > "$SCRATCH/ws03-p0-02-reference.sh"
rg -n '^(here|true_bin)=' "$SCRATCH/ws03-p0-02-reference.sh"
THEGN_SELF_EXEC_BIN="$SCRATCH/thegn-selfexec" \
  bash "$SCRATCH/ws03-p0-02-reference.sh" "$SCRATCH/ev-devhost" 500

# 4. Attribution, using the literal payload path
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
  `thegn-confine-exec -- /bin/true` exits 0.
- **check-cross stub `main`:** non-Linux targets need a stub `main` (an
  error-exit) so that `check-cross` and the Windows/macOS checks still build the
  bin target.
- **Materialisation (B19), unchanged except for the source image:**
  content-addressed under `$XDG_STATE_HOME/thegn/bin/<sha256>/`, a 0500 file in
  a 0700 directory, bound read-only into the sandbox, never run via
  `current_exe()`. The image SHA-256 is computed once per process, off the loop;
  that is about 4 ms for the small binary versus about 115 ms for `thegn`.

If the reference runs select self-exec, no new binary or packaging change is
needed, and WS03-P1-06b hashes the `thegn` image once per process off the event
loop. If the runs select `thegn-confine-exec`, the downstream changes above
apply.
