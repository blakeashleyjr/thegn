# Seatbelt primitives: decision record (WS05-P0-06, THE-2104)

**Status: PENDING DEVICE RUN.** The probes are written; no case has run on a Mac yet. Every verdict and
every chosen branch below is `pending`, and every Seatbelt fact this record will settle is still at evidence
level _unverified_. Under rule B8, WS05-P1-03, P1-05, P2-02, P2-03 and P3-01 (and every P2 item, per the WS05
§6 preamble) must not merge until this record is filled in and the owner has reviewed it. WS05 P1 items may
land as pure code before then; no P2 or P3 item may.

- Probe script: `test/macos/cases/seatbelt-primitives.sh` (also `scripts/spikes/ws05-p0-06.sh`).
- Runner: the WS05-P0-01 JSON-lines runner (`scripts/spikes/lib-cases.sh` through `test/macos/lib.sh`); every
  line carries `macos`, `arch` and `thegn_commit`. Hermetic helper checks: `test/macos/selftest.sh`.
- Evidence file per run: `<OUTDIR>/WS05-P0-06.evidence.jsonl`, raw captures in `<OUTDIR>/WS05-P0-06/`.

## Runs

| Host                                | macOS (`sw_vers`) | `uname -m` | User      | Commit | Evidence file | Done |
| ----------------------------------- | ----------------- | ---------- | --------- | ------ | ------------- | ---- |
| owner Mac                           | 26.x              | arm64      | admin     |        |               | no   |
| owner Mac                           | 26.x              | arm64      | non-admin |        |               | no   |
| macOS 15 host (VM or hosted runner) | 15.x              |            | admin     |        |               | no   |
| macOS 15 host                       | 15.x              |            | non-admin |        |               | no   |

Run from an interactive terminal with a second terminal tab open (V-PTY-07 needs another `/dev/ttysNNN` owned
by the same user). The non-admin run matters for V-VIO-01 and V-LOG-01; the other rows may be read from the
admin run.

## How to read the rows

- Plain rows use the runner's `expect`: `rc0`, `rcnz`, an exact rc (`71` for V-SB-04), or `any` (verdict
  `recorded`: a human reads the line).
- Attack rows come in threes: `<ID>-control` runs the command unsandboxed, `<ID>` runs it under the profile,
  and `<ID>-verdict` is `pass` only when the control succeeded and the sandboxed run was denied. A failed
  control or a timeout is `inconclusive`, never a pass: a stale tty node, a dead listener or an offline host
  cannot pose as a deny.
- Each case row carries a JSON `argv` array preserving argument boundaries, plus a readable `cmd` field. For
  sandboxed rows the argv includes the exact `sandbox-exec` arguments and profile text. JSONL strings are
  escaped with a JSON encoder; inspect/decode the argv array when reconstructing commands.
- The final `_verdict` line lists any failing V-PTY-07 or V-UNIX-01 row as a BLOCKER. Report those to the lead
  the moment they appear, before this record is written.

## Per-case results

Columns 26.x and 15 take `pass`, `fail` or `n/a`. "Rows" are the evidence ids that decide the case.

| Case      | Rows                                                                                                                            | Pass condition                                                                                                                                                                         | 26.x    | 15      | Branch taken | Evidence |
| --------- | ------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------- | ------- | ------------ | -------- |
| V-SB-01   | `V-SB-01` (+ `-stat`, `-sip`)                                                                                                   | `/usr/bin/sandbox-exec` exists, owner root, not group/world writable                                                                                                                   | pending | pending | pending      |          |
| V-SB-02   | `V-SB-02-control`, `-positive`, `V-SB-02` (+ `-unset`)                                                                          | `-D K=V` with `(param "K")` compiles (positive rc 0) and denies the write under K                                                                                                      | pending | pending | pending      |          |
| V-SB-03   | `V-SB-03`, `V-SB-03-marker` (+ `-cost`)                                                                                         | bad profile exits non-zero and the command did not run                                                                                                                                 | pending | pending | pending      |          |
| V-SB-04   | `V-SB-04`                                                                                                                       | nested `sandbox-exec` exits 71 with a stderr message                                                                                                                                   | pending | pending | pending      |          |
| V-SB-05   | `-accepted`, `-system`, `-homebrew-control`, `-homebrew`, `-homebrew-no-map`, `-nix-control`, `-nix`, `-nix-no-map` (+ `-none`) | op accepted; same installed Homebrew/nix command works unsandboxed and with map allowlist; without-map comparison establishes fallback evidence                                        | pending | pending | pending      |          |
| V-SB-07   | `V-SB-07-filter-verdict`, `V-SB-07-sealed-verdict`, `V-SB-07-global` (+ `-deny-all-global`)                                     | filter accepted; `thegn.test.secret` unreadable under the sealed allowlist while `defaults read -g` works                                                                              | pending | pending | pending      |          |
| V-PTY-01  | `V-PTY-01`                                                                                                                      | inherited owned PTY slave descriptor completes canary read, write and ioctl under the exact-path rule; pathname-open probe also succeeds                                               | pending | pending | pending      |          |
| V-PTY-04  | `V-PTY-04`                                                                                                                      | `/dev/tty` opens for read and write                                                                                                                                                    | pending | pending | pending      |          |
| V-PTY-05  | `-script`, `-tmux` (+ `-control`, `-base`)                                                                                      | `script` and `tmux new -d` allocate a pty under the ptmx/pseudo-tty/extension rules                                                                                                    | pending | pending | pending      |          |
| V-PTY-07  | `V-PTY-07-read-verdict`, `-write-verdict`, `-evtonly-verdict`                                                                   | another terminal's tty cannot be opened, including `O_EVTONLY`                                                                                                                         | pending | pending | pending      |          |
| V-PATH-03 | `-deny-users-read-firmlink-verdict`, `-deny-firmlink-read-users-verdict` (+ `-getpath`)                                         | a rule on one spelling also covers access through the other                                                                                                                            | pending | pending | pending      |          |
| V-HOME-01 | `-allowed`, `-canary-verdict`, `-canary-link-verdict`, `-ssh-config-control`, `-ssh-config-sandboxed`                           | allowlisted file readable through its link; canary unreadable; a harmless distinctive setting loads unsandboxed and is absent under the sandbox; owner's SSH configuration is not read | pending | pending | pending      |          |
| V-HOME-02 | `V-HOME-02`, `-sandboxed`                                                                                                       | `DARWIN_USER_CACHE_DIR` exists and is writable; recorded before/after T marker removal proves C marker survives while T cleanup occurred                                               | pending | pending | pending      |          |
| V-UNIX-01 | `-iponly-blocks-unix-verdict`, `-grant-control`, `-grant-allows`, `-trailing-deny-wins-verdict`, `-ip-still-allowed`            | parameterized unix grant admits with a live listener; its trailing deny blocks with a successful profile launch; IP control succeeds; failures of any condition block the Open branch  | pending | pending | pending      |          |
| V-NET-01  | `-nc-verdict`, `-curl-verdict`, `-dscacheutil-verdict` (+ `-dscacheutil-strict-verdict`)                                        | under deny-all, `nc`, `curl` and name resolution all fail                                                                                                                              | pending | pending | pending      |          |
| V-NET-06  | `-loopback-v4`, `-loopback-v6`, `-hostaddr-verdict`, `V-NET-06-addr`                                                            | independent positive connectivity controls and sandboxed grant succeed on both loopback families; verified non-loopback LAN address is refused                                         | pending | pending | pending      |          |
| V-VIO-01  | `V-VIO-01-ndjson-admin=yes/no` (+ `-ndjson-contains-`, `-compact-`)                                                             | `log stream --style ndjson` with `ENDSWITH "~X"` shows the tagged denial; non-admin outcome recorded                                                                                   | pending | pending | pending      |          |
| V-NEST-02 | `V-NEST-02-admin=*`                                                                                                             | a refused nested `sandbox-exec` leaves a log line                                                                                                                                      | pending | pending | pending      |          |
| V-LOG-01  | `V-LOG-01-admin=*` (+ `-baseline-`, `-logd-denied-`)                                                                            | inside a profile allowing only `com.apple.logd` among mach services, does `log show` work                                                                                              | pending | pending | pending      |          |

Skipped prerequisites, rejected profiles, command-not-run failures, failed controls, and timeouts are inconclusive.
They must be resolved before a consumer branch is selected. A raw nonzero exit alone is never proof of a
security denial; attack verdicts require a working control, successful profile launch, and classified denial.

### Probe notes (read before judging a row)

- **V-SB-02.** The positive row (a write outside K) guards against a false pass: if `param` were unsupported,
  the profile would fail to compile and the deny row would also exit non-zero. `-unset` records what an
  undefined parameter does; WS05-P1-03 must fail closed either way.
- **V-SB-03.** `-cost` times 20 launches of `/usr/bin/true` bare and under `sandbox-exec`; that is the
  per-launch cost of the pre-compile fallback if it is chosen.
- **V-SB-05.** A missing Homebrew or nix installation is pending evidence, not a pass. Compare each same
  representative command unsandboxed, with the map allowlist, and without it. `-none` remains the operation
  acceptance probe; `/bin/ls` alone does not establish the dylib fallback rationale.
- **V-SB-07.** The sealed form is `(deny user-preference-read)` then `(allow user-preference-read
(preference-domain "kCFPreferencesAnyApplication"))`. `defaults read -g` output is discarded; only the rc is
  evidence.
- **V-PTY.** `PTY_BASE` is the exact-path rule alone (deny `^/dev/ttys[0-9]+$`, allow `(literal (param
"THEGN_TTY"))`). `PTY_FULL` adds `(allow pseudo-tty)`, `/dev/ptmx`, and the `com.apple.sandbox.pty`
  extension rule for ptys the sandboxed process allocated itself. V-PTY-05 runs under both, so `-base` shows
  whether the extension rule is needed; V-PTY-07 attacks under `PTY_FULL`, the widest rule WS05-P2-02 would
  ship, so a pass there covers the narrower one. If the inherited descriptor fails only its ioctl, run the
  documented fallback probe with the exact-path rule plus a `/dev/ttys*` `file-ioctl` regex, then rerun every
  V-PTY-07 attack under that full fallback rule before selecting the branch.
- **V-PATH-03.** `-getpath` records the spelling `F_GETPATH` returns for each name. The generator's
  `Canonical` default should emit that spelling.
- **V-HOME-01.** SSH is given only an owned disposable config with a distinctive harmless setting. The
  unsandboxed positive control must show that setting; the sandboxed row must not. Do not run the owner's
  SSH config, which could execute `Match exec` directives.
- **V-HOME-02.** The owned markers record before/after state for a T marker removal and C marker survival on
  each host. Both marker cleanup operations are part of the row.
- **V-UNIX-01.** In Seatbelt `network-outbound` also governs AF_UNIX `connect()`. `-ip-still-allowed` shows
  the IP-only rule still admits TCP, so a unix deny is specific to the socket family.
- **V-NET-01.** Name resolution goes over mach to opendirectoryd and mDNSResponder, not through the socket
  layer, so `(deny network*)` alone may still resolve (and the control run may have warmed the cache).
  `-dscacheutil-strict` also denies those mach services. If only the strict form fails, the `Offline` profile
  must deny them too.
- **V-NET-06.** The listener is dual-stack on a random port. The host's LAN address is redacted from the JSONL;
  record here only its interface and class (the `V-NET-06-addr` line), never the raw address.
- **V-VIO-01 / V-NEST-02.** Log rows count event records containing a unique denial tag after recording the
  sandbox argv, rc and sanitized stderr. NDJSON parsing excludes the stream predicate header; compact rows
  exclude the predicate header and unrelated lines. A reported stream startup error or absent matching event
  remains pending evidence, including the non-admin outcome.
- **V-LOG-01.** Output is never captured, only rc, presence of the known benign event, and a sanitized
  stderr-presence bit. Compare baseline, otherwise-identical sealed-like profiles with logd allowed and
  denied. Baseline failure or missing event is inconclusive and cannot choose the branch.

## Consumer items and chosen branches

The branch columns come from the plan (section 7, B41). Where the plan names no consumer, the author named one;
those rows are marked _(author-named)_ for the owner to confirm.

| Consumer item                                      | Decided by                                                | If pass                                                                                                                    | If fail                                                                                                                                                    | Chosen branch |
| -------------------------------------------------- | --------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------- |
| WS05-P1-03 (profile keys, paths)                   | V-SB-02, V-PATH-03, V-HOME-01                             | parameterised profiles (`-D` keys); `Canonical` path default; home links                                                   | inline literals with `quote_literal` and a strict path charset; `BothSpellings` default (self-test still decides per host); copy-in allowlist files        | pending       |
| WS05-P1-04 (sealed rules)                          | V-SB-07, V-LOG-01, V-SB-05 _(author-named for V-SB-05)_   | sealed uses the `preference-domain` filter; keep `com.apple.logd` in sealed (`log show` fails); keep `file-map-executable` | sealed denies `user-preference-read` entirely (breakage documented); drop `com.apple.logd` from sealed (`log show` works); drop the op if rejected         | pending       |
| WS05-P1-05 (home and tty layout)                   | V-HOME-01, V-HOME-02, V-PTY-01/04/05/07                   | home links; `C/` layout; exact tty rule                                                                                    | copy-in at `ensure` (0600, refreshed per attach); `~/Library/Caches/thegn-sb`; exact rule plus `file-ioctl` on a `/dev/ttys*` regex                        | pending       |
| WS05-P1-06 (network modes)                         | V-UNIX-01, V-NET-01                                       | IP-only `Open` stands (B41); `Offline` is honest                                                                           | `network = "nat"` on Seatbelt refused for standard and sealed until a scoping form is found; investigate `Offline` (there is no `none` on Seatbelt)        | pending       |
| WS05-P2-01 (launcher, invocation) _(author-named)_ | V-SB-01, V-SB-03                                          | launcher trust rule stands; rely on non-zero exit and command not run                                                      | backend reports Absent with a reason; pre-compile each profile with `/usr/bin/true` per launch (cost from `V-SB-03-cost`)                                  | pending       |
| WS05-P2-02 (pane tty)                              | V-PTY-01/04/05/07                                         | exact rule; keep `/dev/tty`; keep pty rules; tty confinement holds                                                         | exact rule plus ioctl regex (re-run V-PTY-07); investigate `/dev/tty`; widen with `pseudo-tty` evidence only; **V-PTY-07 fail is a BLOCKER on WS05-P2-02** | pending       |
| WS05-P2-03 (private HOME)                          | V-HOME-01, V-HOME-02                                      | home links; `C/` layout                                                                                                    | copy-in at `ensure`; `~/Library/Caches/thegn-sb`                                                                                                           | pending       |
| WS05-P3-01 (violation log)                         | V-VIO-01, V-NEST-02, V-SB-04 _(author-named for V-SB-04)_ | ndjson is the primary format; match nested-sandbox stderr                                                                  | compact style primary, non-admin shows `unavailable (needs admin)`; match rc 71 only                                                                       | pending       |
| WS05-P3-04 (nested sandbox reporting)              | V-NEST-02                                                 | implement it                                                                                                               | docs-only                                                                                                                                                  | pending       |
| WS04-P4-01 (port forwarding)                       | V-NET-06                                                  | bind PORT on `127.0.0.1` and `::1`                                                                                         | hold P on the wildcard address of both families (no `SO_REUSEPORT`) and close non-loopback peers at accept                                                 | pending       |

## Where macOS 15 and 26.x disagree

Pending. List every case whose verdict differs between the two versions, and which branch the product takes
(the stricter one unless the owner decides otherwise).

## Blockers raised

None yet. A failing V-PTY-07 row is a blocker on WS05-P2-02; a failing V-UNIX-01 row refuses `nat` on
Seatbelt. Record here when each was reported to the lead.

## Owner review

Pending.
