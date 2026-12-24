//! Live per-process introspection for pane bookkeeping: a pane's working
//! directory, its shell's foreground child job, and that child's argv.
//!
//! These back two session features — "respawn panes where they were"
//! (`snapshot::capture_pane_cwds`) and "offer to relaunch what was running"
//! (`snapshot::capture_pane_cmds`) — both of which run a loop over live panes at
//! persist time. That cost shape is why this is a syscall seam rather than a
//! `sysinfo` call: `sysinfo` would refresh the whole process table once per
//! pane, turning an O(panes) pass into O(panes x processes). Every function
//! here is O(1) or O(children) in the pid it is asked about.
//!
//! Platform coverage:
//! * **Linux** reads `/proc` directly (this is the original implementation,
//!   moved here unchanged).
//! * **macOS** uses the `libproc` / `sysctl` calls that `/proc` stands in for.
//!   No new dependency: `libc` already declares all of them for apple targets.
//! * **Everything else** returns `None`, which is what the `/proc` reads
//!   silently degraded to before this module existed.
//!
//! Every function is best-effort and returns `None` on any failure: a pid that
//! exited mid-call, a process owned by another user, a permission refusal. The
//! callers all treat absence as "no information", never as an error.

use std::path::PathBuf;

// ── Linux ───────────────────────────────────────────────────────────────────

/// The process's current working directory.
#[cfg(target_os = "linux")]
pub(crate) fn cwd_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// The direct child of `pid` that belongs to the terminal's FOREGROUND process
/// group, if any (a shell's foreground job).
///
/// The foreground group is asked of the terminal, not guessed from pid order:
/// `tpgid` (field 8 of `/proc/<pid>/stat`) is `tcgetpgrp` of `pid`'s
/// controlling tty. Background jobs, `&` helpers and daemons live in other
/// process groups and are never returned; an idle prompt (the shell itself is
/// the foreground group) has no such child and yields `None`. Fails closed:
/// no controlling tty or an unreadable stat is `None`, never a guess.
///
/// Cost: one stat read for `pid`, the O(children) children-file read, and one
/// stat read per child — the same order as the pid-order heuristic it replaced.
#[cfg(target_os = "linux")]
pub(crate) fn foreground_child(pid: u32) -> Option<u32> {
    let (_, tpgid) = stat_pgrps(pid)?;
    let kids = children_of(pid).unwrap_or_else(|| children_scan(pid));
    let with_pgrp: Vec<(u32, u32)> = kids
        .into_iter()
        .filter(|&c| c != pid)
        .filter_map(|c| Some((c, stat_pgrps(c)?.0)))
        .collect();
    select_foreground(tpgid, &with_pgrp)
}

/// The fallback `/proc/*/stat` walk: every direct child of `pid`. O(all
/// processes on the box); kept for kernels without CONFIG_PROC_CHILDREN.
#[cfg(target_os = "linux")]
fn children_scan(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return out;
    };
    for ent in rd.flatten() {
        let Some(child) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if child != pid && stat_ppid(child) == Some(pid) {
            out.push(child);
        }
    }
    out
}

/// `(pgrp, tpgid)` from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn stat_pgrps(pid: u32) -> Option<(u32, i64)> {
    parse_stat_pgrps(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Parse `(pgrp, tpgid)` out of a `/proc/<pid>/stat` line. Fields after the
/// final `)` (comm may contain anything): state ppid pgrp session tty_nr tpgid.
#[cfg(any(target_os = "linux", test))]
fn parse_stat_pgrps(stat: &str) -> Option<(u32, i64)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut it = rest.split_whitespace();
    let pgrp = it.nth(2)?.parse().ok()?;
    let tpgid = it.nth(2)?.parse().ok()?;
    Some((pgrp, tpgid))
}

/// The foreground-selection rule, pure so every platform shares it. `kids` are
/// `(pid, pgrp)` of a process's direct children; `tpgid` is the terminal's
/// foreground group. Only children IN that group qualify. Within it the group
/// leader (`pid == tpgid`, a pipeline's first stage) wins, else the lowest pid
/// (oldest member) so the answer is deterministic. `tpgid <= 0` (no controlling
/// terminal) selects nothing.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn select_foreground(tpgid: i64, kids: &[(u32, u32)]) -> Option<u32> {
    if tpgid <= 0 {
        return None;
    }
    let mut group = kids.iter().filter(|&&(_, g)| i64::from(g) == tpgid);
    let first = group.next()?;
    let mut best = first.0;
    for &(pid, _) in std::iter::once(first).chain(group) {
        if i64::from(pid) == tpgid {
            return Some(pid);
        }
        best = best.min(pid);
    }
    Some(best)
}

/// Direct children of `pid` from `/proc/<pid>/task/<tid>/children` — a
/// space-separated pid list maintained by the kernel (CONFIG_PROC_CHILDREN).
/// Children are recorded per *task* (thread): a child forked from a worker
/// thread lists under that thread's tid, not the main one's — so union every
/// task's file. O(threads + children), still far below the O(all processes)
/// stat walk. `None` when no task's file was readable (a kernel without the
/// option, or the pid died), so the caller can fall back. An EMPTY list from
/// readable files is a real answer (no children), not a miss.
#[cfg(target_os = "linux")]
fn children_of(pid: u32) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    let mut any_read = false;
    for ent in std::fs::read_dir(format!("/proc/{pid}/task"))
        .ok()?
        .flatten()
    {
        let tid = ent.file_name();
        let Some(tid) = tid.to_str() else { continue };
        if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/children")) {
            any_read = true;
            out.extend(raw.split_whitespace().filter_map(|s| s.parse::<u32>().ok()));
        }
    }
    any_read.then_some(out)
}

/// The parent pid from `/proc/<pid>/stat`. The `comm` field (field 2) can itself
/// contain spaces and parens, so the numeric fields are parsed after the final
/// `)`: state is the first token, ppid the second.
#[cfg(target_os = "linux")]
fn stat_ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Parse `/proc/<pid>/cmdline` (NUL-separated argv), preserving empty arguments.
/// `None` when unreadable or empty (e.g. a kernel thread).
#[cfg(target_os = "linux")]
pub(crate) fn cmdline(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    parse_proc_cmdline(&raw)
}

/// Decode Linux's NUL-terminated argv, consuming only its final terminator.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_cmdline(raw: &[u8]) -> Option<Vec<String>> {
    if raw.is_empty() {
        return None;
    }
    let args = if raw.last() == Some(&0) {
        &raw[..raw.len() - 1]
    } else {
        raw
    };
    if args.is_empty() {
        return None;
    }
    let argv: Vec<String> = args
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    (!argv.is_empty()).then_some(argv)
}

/// One descendant process sampled under a pane's shell, for the
/// spawn-progress card: the kernel-recorded argv (nothing from the
/// environment is ever read) and when it started. Exists on every platform so the
/// tracker can hold samples unconditionally; only `descendants_under` is
/// platform-gated below.
// Off Linux (and off `test`) nothing constructs or reads a sample — the
// stub below reports `None` — so silence the never-constructed/never-read
// dead-code pass the same way `ProcessMemoryStatus` below does.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProcSample {
    pub(crate) argv: Vec<String>,
    pub(crate) started: std::time::Instant,
}

/// Per-node sampling bounds: `children_of` keeps each level O(children), so a
/// walk is a handful of small procfs reads, but runaway fan-outs are still
/// capped, and the walk stops before it turns into a fork-bomb survey.
#[cfg(any(target_os = "linux", test))]
const DESCENDANT_MAX_NODES: usize = 24;
#[cfg(any(target_os = "linux", test))]
const DESCENDANT_MAX_DEPTH: u32 = 4;

/// Collect `(pid, depth)` for the descendants of `pid`, breadth-first with
/// `children_of`, capped by node/depth bounds. Pure (the child listing is
/// injected) so the shape is unit-testable without a live tree.
#[cfg(any(target_os = "linux", test))]
fn walk_descendants(
    root_kids: Vec<u32>,
    children: impl Fn(u32) -> Option<Vec<u32>>,
) -> Vec<(u32, u32)> {
    use std::collections::VecDeque;

    let mut queue: VecDeque<(u32, u32)> = root_kids.into_iter().map(|kid| (kid, 1)).collect();
    let mut found = Vec::new();
    while let Some((pid, depth)) = queue.pop_front() {
        if found.len() >= DESCENDANT_MAX_NODES {
            break;
        }
        found.push((pid, depth));
        if depth < DESCENDANT_MAX_DEPTH
            && let Some(kids) = children(pid)
        {
            queue.extend(kids.into_iter().map(|kid| (kid, depth + 1)));
        }
    }
    found
}

/// The live descendant processes under `pid`, leaf-most first (deepest first,
/// then lowest pid for determinism), at most `DESCENDANT_MAX_NODES` sampled.
/// `None` when the kernel lacks CONFIG_PROC_CHILDREN (or the root just died);
/// then the spawn-progress card shows thegn's own phases only, never a
/// partial tree. A pid that dies mid-walk simply drops out of the sample.
#[cfg(target_os = "linux")]
pub(crate) fn descendants_under(pid: u32) -> Option<Vec<ProcSample>> {
    let mut found = walk_descendants(children_of(pid)?, children_of);
    // Leaf-most first: a spawn's direct children are usually wrappers
    // (bwrap, systemd-run, the shell itself); the interesting work — the
    // thing the card exists to name — sits deeper. Deepest first, then
    // lowest pid, so the `MAX_PROC_LINES` truncation drops wrappers, not
    // workers, and successive samples read stable.
    found.sort_by_key(|&(pid, depth)| (std::cmp::Reverse(depth), pid));
    // Uptime and the tick rate are read once per walk, and resolution stops
    // as soon as the card's line budget is full (the sort already ordered
    // the candidates), so a wide tree costs a few procfs reads, not 24.
    let now = std::time::Instant::now();
    let uptime = uptime_secs()?;
    let ticks_per_sec = clock_ticks_per_sec()?;
    let mut out = Vec::new();
    for (pid, _depth) in found {
        if out.len() >= crate::spawn_progress::MAX_PROC_LINES {
            break;
        }
        let Some(argv) = cmdline(pid) else { continue };
        let Some(first) = argv.first() else { continue };
        if thegn_core::util::basename(first).is_empty() {
            continue;
        }
        let Some(ticks) = stat_starttime(pid) else {
            continue;
        };
        let Some(started) = started_at(now, uptime, ticks, ticks_per_sec) else {
            continue;
        };
        out.push(ProcSample { argv, started });
    }
    Some(out)
}

/// When a process with `starttime` `ticks` started, given the current
/// `/proc/uptime` reading. `None` for an age that is negative or not finite
/// (a broken or faked `/proc/uptime` can read NaN or infinity, and
/// `Duration::from_secs_f64` panics on those) or that predates `now`'s epoch.
#[cfg(any(target_os = "linux", test))]
fn started_at(
    now: std::time::Instant,
    uptime: f64,
    ticks: u64,
    ticks_per_sec: f64,
) -> Option<std::time::Instant> {
    let age_secs = uptime - ticks as f64 / ticks_per_sec;
    let age = std::time::Duration::try_from_secs_f64(age_secs).ok()?;
    now.checked_sub(age)
}

/// `starttime` (field 22 of `/proc/<pid>/stat`, ticks since boot), parsed
/// after the final `)` because `comm` can contain spaces and parens.
#[cfg(any(target_os = "linux", test))]
fn parse_stat_starttime(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn stat_starttime(pid: u32) -> Option<u64> {
    parse_stat_starttime(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Seconds since boot from `/proc/uptime` (first field), the clock
/// `starttime` ticks against.
#[cfg(target_os = "linux")]
fn uptime_secs() -> Option<f64> {
    std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Clock ticks per second for `starttime` conversion. `_SC_CLK_TCK` is 100 on
/// every mainstream Linux, but read it rather than assume it.
#[cfg(target_os = "linux")]
fn clock_ticks_per_sec() -> Option<f64> {
    // SAFETY: `sysconf(_SC_CLK_TCK)` is a pure value query with no errno
    // contract beyond returning -1 on the unknown option.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (ticks > 0).then_some(ticks as f64)
}

// ── macOS ───────────────────────────────────────────────────────────────────

/// The process's current working directory, via
/// `proc_pidinfo(PROC_PIDVNODEPATHINFO)` — the `/proc/<pid>/cwd` equivalent.
///
/// The kernel only hands another process's vnode info to the same user (or
/// root). That is exactly the set thegn cares about: every pane it tracks is its
/// own child.
#[cfg(target_os = "macos")]
pub(crate) fn cwd_of(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;

    // SAFETY: `info` is a correctly-sized, fully-owned `proc_vnodepathinfo`, and
    // we hand the kernel its exact size. `proc_pidinfo` either fills it and
    // returns the byte count, or fails — it never writes past `buffersize`.
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n < size {
        // A short read means the struct wasn't populated (dead pid, or denied).
        return None;
    }
    // SAFETY: the call above returned a full-size write, so `info` is init.
    let info = unsafe { info.assume_init() };
    // `vip_path` is declared as [[c_char; 32]; 32] rather than [c_char; 1024]
    // (a libc workaround for old rustc), so flatten it back to bytes.
    let raw: &[u8] = unsafe {
        std::slice::from_raw_parts(
            info.pvi_cdir.vip_path.as_ptr().cast::<u8>(),
            size_of_val(&info.pvi_cdir.vip_path),
        )
    };
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&raw[..end])))
}

/// The direct child of `pid` in the terminal's foreground process group, via
/// `proc_pidinfo(PROC_PIDTBSDINFO)` (`e_tpgid` of `pid`, `pbi_pgid` per child)
/// and `proc_listchildpids`. Same selection rule as the Linux arm.
#[cfg(target_os = "macos")]
pub(crate) fn foreground_child(pid: u32) -> Option<u32> {
    let tpgid = i64::from(bsd_pgrps(pid)?.1);
    let with_pgrp: Vec<(u32, u32)> = child_pids(pid)?
        .into_iter()
        .filter_map(|c| Some((c, bsd_pgrps(c)?.0)))
        .collect();
    select_foreground(tpgid, &with_pgrp)
}

/// `(pgrp, tpgid)` for `pid` from `proc_bsdinfo`.
#[cfg(target_os = "macos")]
fn bsd_pgrps(pid: u32) -> Option<(u32, u32)> {
    // SAFETY: zeroed POD out-param; the kernel is told its exact size.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let want = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let got = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::from_mut(&mut info).cast(),
            want,
        )
    };
    (got == want).then_some((info.pbi_pgid, info.e_tpgid))
}

/// Direct children of `pid`, via `proc_listchildpids`.
#[cfg(target_os = "macos")]
fn child_pids(pid: u32) -> Option<Vec<u32>> {
    // Ask for the size first, then read. The count can change between the two
    // calls, so the buffer gets headroom and a short read is fine.
    // SAFETY: a null buffer with size 0 is the documented "how big?" query.
    let want = unsafe { libc::proc_listchildpids(pid as libc::pid_t, std::ptr::null_mut(), 0) };
    if want <= 0 {
        return None;
    }
    // The sizing query's units do not match the real call's (measured: it
    // answered 534 for a process with ONE child), so treat it purely as an
    // upper bound and add headroom rather than converting it.
    let cap = (want as usize).saturating_add(16);
    let mut pids: Vec<libc::pid_t> = vec![0; cap];
    // SAFETY: `pids` owns `cap` elements and we pass its exact byte length, so
    // the kernel cannot write out of bounds.
    let n = unsafe {
        libc::proc_listchildpids(
            pid as libc::pid_t,
            pids.as_mut_ptr().cast(),
            (cap * size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if n <= 0 {
        return None;
    }
    // `n` is a COUNT OF PIDS, not a byte length — unlike `proc_listpids`, whose
    // return you do divide by the element size. Dividing here silently broke the
    // common case: a shell with 1-3 children gave `n/4 == 0`, so every pane
    // reported "no foreground job" and the relaunch hint never captured
    // anything on macOS. Verified against the real syscall: 3 children ⇒ 3.
    let got = (n as usize).min(cap);
    Some(
        pids[..got]
            .iter()
            .filter(|&&c| c > 0 && c as u32 != pid)
            .map(|&c| c as u32)
            .collect(),
    )
}

/// The process's argv, via `sysctl(KERN_PROCARGS2)` — the
/// `/proc/<pid>/cmdline` equivalent.
#[cfg(target_os = "macos")]
pub(crate) fn cmdline(pid: u32) -> Option<Vec<String>> {
    // KERN_ARGMAX is the kernel's own cap on this blob, so one read always
    // suffices — no grow-and-retry loop.
    let mut argmax: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `mib` has the declared 2 entries and `argmax`/`len` are a matching
    // out-param pair; no new value is written (null/0).
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::from_mut(&mut argmax).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || argmax <= 0 {
        return None;
    }

    let mut buf: Vec<u8> = vec![0; argmax as usize];
    let mut out_len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    // SAFETY: `buf` owns `out_len` bytes and the kernel is told exactly that;
    // on success it updates `out_len` to what it actually wrote.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut out_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        // EINVAL for a dead pid, EPERM for another user's process.
        return None;
    }
    buf.truncate(out_len);
    parse_procargs2(&buf)
}

/// Decode a `KERN_PROCARGS2` blob into argv.
///
/// Layout: a `u32` argc, then the NUL-terminated executable path, then padding
/// NULs, then argument strings (the environment follows, and is ignored). The
/// exec path is deliberately skipped — it is the resolved binary, whereas
/// `argv[0]` is what the caller actually invoked. Only complete strings up to
/// argc are captured. Leading zero padding makes an empty `argv[0]` ambiguous;
/// this parser currently skips it, so that case can misidentify the boundary.
///
/// Kept out of the `cfg(target_os = "macos")` gate for `test` so the parsing —
/// the only part with real edge cases — is exercised on the Linux dev/CI box.
#[cfg(any(target_os = "macos", test))]
fn parse_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    let (argc_bytes, rest) = buf.split_at_checked(size_of::<u32>())?;
    let argc = u32::from_ne_bytes(argc_bytes.try_into().ok()?) as usize;
    if argc == 0 {
        return None;
    }
    // Skip the exec path and the alignment NULs padding it out.
    let after_path = rest.iter().position(|&b| b == 0)? + 1;
    let rest = &rest[after_path..];
    let start = rest.iter().position(|&b| b != 0)?;
    let rest = &rest[start..];

    let mut parts: Vec<&[u8]> = rest.split(|&b| b == 0).collect();
    // The piece after the final NUL is the unterminated remainder. Empty means
    // there is no further argument; a non-empty one was cut mid-string, so it
    // is not a whole argument either. Past argc it is environment and `take`
    // already drops it.
    if parts.len() <= argc || rest.last() != Some(&0) {
        parts.pop();
    }
    let argv: Vec<String> = parts
        .into_iter()
        .take(argc)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    // A truncated blob can yield fewer entries than argc promised; take what is
    // there rather than dropping the whole answer.
    (!argv.is_empty()).then_some(argv)
}

// ── Everything else (Windows, other unices) ─────────────────────────────────
//
// The pre-existing behaviour: these reads targeted `/proc` unconditionally and
// simply failed off Linux. Keeping explicit `None` arms makes that a decision
// rather than an accident.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn cwd_of(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn foreground_child(_pid: u32) -> Option<u32> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn cmdline(_pid: u32) -> Option<Vec<String>> {
    None
}

/// No `/proc` descendant sampling off Linux: the spawn-progress card falls
/// back to thegn's own phase lines (spec: `thegn//spec/platform/portability`).
/// One flat stub, so no call site carries an `#[cfg]` of its own.
#[cfg(not(target_os = "linux"))]
pub(crate) fn descendants_under(_pid: u32) -> Option<Vec<ProcSample>> {
    None
}

/// One reading of every process's current directory, so a scan over many
/// directories enumerates the process table once.
///
/// Enumerates `/proc` on Linux and `proc_listallpids` on macOS, filtering each
/// through `cwd_of`. Other platforms return an empty list, so `thegn wt prune`
/// cannot see processes parked in a worktree there. Unreadable entries (other
/// users' processes, pids that exited mid-scan) are skipped. On macOS that
/// includes every other user's process: the kernel only reveals the cwd of
/// same-user processes.
pub(crate) struct CwdSnapshot(Vec<(u32, PathBuf)>);

impl CwdSnapshot {
    pub(crate) fn capture() -> Self {
        let mut cwds: Vec<(u32, PathBuf)> = all_pids()
            .into_iter()
            .filter_map(|pid| Some((pid, cwd_of(pid)?)))
            .collect();
        cwds.sort_unstable();
        Self(cwds)
    }

    /// Pids whose current directory is `root` or inside it, ascending.
    pub(crate) fn pids_under(&self, root: &std::path::Path) -> Vec<u32> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        self.0
            .iter()
            .filter(|(_, cwd)| cwd.starts_with(&root))
            .map(|(pid, _)| *pid)
            .collect()
    }
}

/// Pids whose current directory is `root` or inside it, read now.
pub(crate) fn pids_with_cwd_under(root: &std::path::Path) -> Vec<u32> {
    CwdSnapshot::capture().pids_under(root)
}

#[cfg(target_os = "linux")]
fn all_pids() -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .collect()
}

#[cfg(target_os = "macos")]
fn all_pids() -> Vec<u32> {
    // SAFETY: a null buffer with size 0 is the documented sizing query for
    // `proc_listallpids`.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let cap = (count as usize).saturating_add(64);
    let mut pids: Vec<libc::pid_t> = vec![0; cap];
    let bytes = (cap * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: `pids` owns `cap` pid_t slots and `bytes` is their exact size.
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if n <= 0 {
        return Vec::new();
    }
    pids.truncate((n as usize).min(cap));
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .map(|pid| pid as u32)
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn all_pids() -> Vec<u32> {
    Vec::new()
}

/// The process memory figures needed by allocator hygiene. Linux exposes both
/// values in `/proc/self/status`; other platforms have no equivalent through
/// this seam and return no information.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcessMemoryStatus {
    pub(crate) swap_kb: u64,
    pub(crate) rss_kb: u64,
}

#[cfg(target_os = "linux")]
pub(crate) fn memory_status() -> Option<ProcessMemoryStatus> {
    parse_memory_status(&std::fs::read_to_string("/proc/self/status").ok()?)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn memory_status() -> Option<ProcessMemoryStatus> {
    None
}

/// Parse the line-oriented `VmSwap` and `VmRSS` records from procfs.
#[cfg(any(target_os = "linux", test))]
fn parse_memory_status(text: &str) -> Option<ProcessMemoryStatus> {
    let mut swap_kb = None;
    let mut rss_kb = None;
    for line in text.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.split_whitespace().next();
        match name {
            "VmSwap" => swap_kb = Some(value?.parse().ok()?),
            "VmRSS" => rss_kb = Some(value?.parse().ok()?),
            _ => {}
        }
    }
    Some(ProcessMemoryStatus {
        swap_kb: swap_kb?,
        rss_kb: rss_kb?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a KERN_PROCARGS2-shaped blob: argc, exec path, padding, argv, env.
    fn blob(argc: u32, exec_path: &str, pad: usize, argv: &[&str], env: &[&str]) -> Vec<u8> {
        let mut v = argc.to_ne_bytes().to_vec();
        v.extend_from_slice(exec_path.as_bytes());
        v.push(0);
        v.extend(std::iter::repeat_n(0u8, pad));
        for a in argv {
            v.extend_from_slice(a.as_bytes());
            v.push(0);
        }
        for e in env {
            v.extend_from_slice(e.as_bytes());
            v.push(0);
        }
        v
    }

    /// Kills **and reaps** a fixture child on every exit path, panics included.
    ///
    /// The tests below spawn real `sleep`s to probe. Killing them only on the
    /// success path leaks a process out of every failing run — the same
    /// test-hygiene bug that, with a CPU-burning fixture, left strays holding
    /// cores for hours. `Drop` runs while unwinding, so the child dies with the
    /// test either way; `drop(g)` where a test needs it gone mid-body.
    #[cfg(unix)]
    struct KillOnDrop(std::process::Child);

    #[cfg(unix)]
    impl Drop for KillOnDrop {
        // test code: reaping the fixture child, never on the event loop.
        #[expect(clippy::disallowed_methods)]
        fn drop(&mut self) {
            // best-effort: the child may already have exited or been reaped.
            let _ = self.0.kill();
            // best-effort: teardown: the child may already have exited or been reaped
            let _ = self.0.wait(); // reap, so no zombie outlives the test binary
        }
    }

    #[test]
    fn procargs2_yields_argv_not_the_exec_path() {
        // The resolved binary differs from argv[0]; argv[0] is what we want.
        let b = blob(
            3,
            "/usr/local/bin/cargo",
            7,
            &["cargo", "nextest", "run"],
            &["PATH=/usr/bin", "HOME=/Users/x"],
        );
        assert_eq!(
            parse_procargs2(&b),
            Some(vec![
                "cargo".to_string(),
                "nextest".to_string(),
                "run".to_string()
            ])
        );
    }

    #[test]
    fn procargs2_stops_at_argc_and_never_leaks_the_environment() {
        let b = blob(1, "/bin/sh", 1, &["sh"], &["SECRET=hunter2"]);
        let argv = parse_procargs2(&b).expect("argv");
        assert_eq!(argv, vec!["sh".to_string()]);
        assert!(!argv.iter().any(|a| a.contains("SECRET")));
    }

    /// Regression (THE-3494): proc capture must retain empty argv fields all
    /// the way through the shell-ready relaunch command.
    #[test]
    #[cfg(target_os = "linux")]
    fn linux_cmdline_preserves_empty_arguments_for_relaunch() {
        let argv = parse_proc_cmdline(b"rg\0\0two words\0\0").expect("argv");
        let command = crate::session::PaneCmd { argv, cwd: None };
        assert_eq!(command.display(), "rg '' 'two words' ''");
    }

    /// macOS limits argv parsing by argc, so empty argv entries survive while
    /// environment strings after that count remain excluded.
    #[test]
    fn procargs2_preserves_empty_arguments_for_relaunch() {
        let b = blob(
            4,
            "/usr/bin/rg",
            0,
            &["rg", "", "two words", ""],
            &["SECRET=value"],
        );
        let argv = parse_procargs2(&b).expect("argv");
        let command = crate::session::PaneCmd { argv, cwd: None };
        assert_eq!(command.display(), "rg '' 'two words' ''");
        assert!(!command.argv.iter().any(|arg| arg.contains("SECRET")));
    }

    #[test]
    fn procargs2_survives_no_padding_between_path_and_argv() {
        // Alignment padding is not guaranteed; zero NULs after the path is legal.
        let b = blob(2, "/bin/ls", 0, &["ls", "-la"], &[]);
        assert_eq!(
            parse_procargs2(&b),
            Some(vec!["ls".to_string(), "-la".to_string()])
        );
    }

    #[test]
    fn procargs2_rejects_garbage_instead_of_panicking() {
        // Too short for the argc header, argc == 0, and a header-only blob:
        // every one is `None`, and none may index out of bounds.
        assert_eq!(parse_procargs2(&[]), None);
        assert_eq!(parse_procargs2(&[1, 2]), None);
        assert_eq!(parse_procargs2(&0u32.to_ne_bytes()), None);
        assert_eq!(parse_procargs2(&9u32.to_ne_bytes()), None);
        // argc promises more than the blob delivers — take what is there.
        let b = blob(5, "/bin/sh", 2, &["sh", "-c"], &[]);
        assert_eq!(
            parse_procargs2(&b),
            Some(vec!["sh".to_string(), "-c".to_string()])
        );
    }

    #[test]
    fn procargs2_keeps_interior_empty_arguments() {
        // `grep "" file`: dropping the empty pattern would relaunch `grep file`,
        // which reads stdin instead of matching every line of `file`.
        let b = blob(3, "/usr/bin/grep", 3, &["grep", "", "file"], &["HOME=/h"]);
        assert_eq!(
            parse_procargs2(&b),
            Some(vec!["grep".to_string(), String::new(), "file".to_string()])
        );
        // A genuine trailing empty argument is inside argc, so it stays too.
        let b = blob(3, "/usr/bin/printf", 0, &["printf", "x", ""], &["HOME=/h"]);
        assert_eq!(
            parse_procargs2(&b),
            Some(vec!["printf".to_string(), "x".to_string(), String::new()])
        );
    }

    #[test]
    fn procargs2_omits_unterminated_last_argument() {
        let mut b = blob(2, "/usr/bin/tool", 2, &["tool", "worker"], &[]);
        // Cut the buffer in the middle of the last argument, before its NUL.
        b.truncate(b.len() - 3);
        assert_eq!(parse_procargs2(&b), Some(vec!["tool".to_string()]));
    }

    /// Interior empty arguments are real argv entries (`grep "" file`);
    /// trailing ones are kept too (THE-3494), only the final NUL is consumed.
    #[test]
    fn cmdline_keeps_interior_empty_arguments() {
        assert_eq!(
            parse_proc_cmdline(b"grep\0\0file\0"),
            Some(vec!["grep".to_string(), String::new(), "file".to_string()])
        );
        assert_eq!(parse_proc_cmdline(b""), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn children_file_and_stat_walk_agree_on_a_live_child() {
        // Spawn a real child, then the O(1) children-file path and the
        // O(processes) stat-walk fallback must both find it — the fast path is
        // only correct if it never diverges from what the walk would say.
        let child = KillOnDrop(
            std::process::Command::new("sleep")
                .arg("30")
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn sleep"),
        );
        let me = std::process::id();
        let kids = children_of(me).expect("/proc/<pid>/task/<pid>/children readable");
        assert!(
            kids.contains(&child.0.id()),
            "children file lists the spawned child"
        );
        let mut fast = kids;
        let mut walk = children_scan(me);
        fast.sort_unstable();
        walk.sort_unstable();
        // The walk may see children other tests spawned meanwhile; the fast
        // path must agree on ours.
        assert!(
            walk.contains(&child.0.id()),
            "stat-walk fallback lists the spawned child"
        );
        assert!(fast.contains(&child.0.id()));
    }

    /// The syscall seam answers for a CHILD, not just for self.
    ///
    /// This is the shape that matters: a pane's shell is a child of the
    /// compositor, so pane restore (its cwd) and the relaunch hint (its argv)
    /// both read another process. `cwd_of`/`cmdline` were only ever tested
    /// against self — the one pid every OS lets you introspect — and
    /// `foreground_child` was tested under `cfg(target_os = "linux")` only, leaving
    /// the macOS libproc arm with no coverage at all.
    ///
    /// One test for both arms, so `/proc` and libproc are held to the same
    /// contract rather than each being trusted separately.
    #[test]
    #[cfg(unix)]
    fn child_cwd_and_argv_are_readable_from_the_parent() {
        let dir = std::env::temp_dir().join(format!("tg-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&dir).unwrap();
        // macOS hands back /private/var… for /var…; compare resolved paths.
        let dir = std::fs::canonicalize(&dir).unwrap();

        // `sleep` directly, NOT `sh -c "sleep 30"`: the shell exec-replaces
        // itself, so argv would legitimately read ["sleep", "30"] and the test
        // would be asserting the wrong thing about its own fixture.
        let child = KillOnDrop(
            std::process::Command::new("sleep")
                .arg("30")
                .current_dir(&dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn fixture child"),
        );
        // Give the child a moment to exec before introspecting it.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let pid = child.0.id();

        let got_cwd = cwd_of(pid).and_then(|p| std::fs::canonicalize(p).ok());
        let got_argv = cmdline(pid);

        drop(child); // kills + reaps
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller

        assert_eq!(
            got_cwd.as_deref(),
            Some(dir.as_path()),
            "a pane's cwd is read from the CHILD — this is what pane restore \
             brings back after a relaunch"
        );
        let argv = got_argv.expect("cmdline(child) must resolve — it is the relaunch hint");
        assert!(
            argv.first().is_some_and(|a| a.contains("sleep")),
            "argv[0] should name the running program, got {argv:?}"
        );
    }

    /// Every syscall wrapper answers `None` for a pid that is definitively gone,
    /// rather than crashing, blocking, or handing back a half-filled buffer.
    ///
    /// This is the safety contract the whole module rests on ("best-effort,
    /// `None` on any failure"), and it is the case these wrappers hit constantly
    /// in production: a pane's child exits between the persist loop listing it
    /// and reading it. The macOS arms are raw `proc_pidinfo`/`proc_listchildpids`/
    /// `sysctl` calls into caller-owned buffers, so a mis-read return value shows
    /// up here as garbage rather than a clean miss.
    ///
    /// The pid is dead *deterministically* — spawned, killed and reaped by this
    /// test — rather than a "probably unused" number that could belong to a live
    /// process on a busy machine.
    #[test]
    #[cfg(unix)]
    // test code: reaping the fixture child, never on the event loop.
    #[expect(clippy::disallowed_methods)]
    fn dead_pids_yield_none_from_every_probe() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn fixture child");
        let dead = child.id();
        let _ = child.kill(); // best-effort: teardown: the child may already have exited or been reaped
        // best-effort: teardown: the child may already have exited or been reaped
        let _ = child.wait(); // reaped: the pid is now truly gone, not a zombie

        assert_eq!(cwd_of(dead), None, "cwd_of(dead pid)");
        assert_eq!(cmdline(dead), None, "cmdline(dead pid)");
        assert_eq!(foreground_child(dead), None, "foreground_child(dead pid)");
    }

    /// A live process with no children reports no foreground job.
    ///
    /// The complement of the "finds the child" test, and the case the
    /// count-vs-bytes bug used to fake: it returned `None` for everything, so a
    /// test that only checked the empty case would have passed against a
    /// completely broken implementation.
    #[test]
    #[cfg(unix)]
    fn a_childless_process_has_no_foreground_child() {
        let child = KillOnDrop(
            std::process::Command::new("sleep")
                .arg("30")
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn fixture child"),
        );
        std::thread::sleep(std::time::Duration::from_millis(150));
        let got = foreground_child(child.0.id());
        drop(child); // kills + reaps
        assert_eq!(got, None, "`sleep` spawns nothing, so it has no children");
    }

    /// The selection rule is terminal-semantic, never pid order: only a child in
    /// the foreground group qualifies, the group leader wins, else the oldest
    /// member; no controlling terminal selects nothing.
    #[test]
    fn select_foreground_uses_the_group_not_pid_order() {
        // fg group 100 (a pipeline: leader 100, member 105), newer bg job 200.
        let kids = [(100, 100), (105, 100), (200, 200), (300, 300)];
        assert_eq!(select_foreground(100, &kids), Some(100));
        // Leader gone: lowest member, not highest.
        assert_eq!(
            select_foreground(100, &[(107, 100), (105, 100), (300, 300)]),
            Some(105)
        );
        // A newer background job is never chosen over an older foreground one.
        assert_eq!(select_foreground(50, &[(50, 50), (900, 900)]), Some(50));
        // Idle prompt: the shell itself is foreground, no child is in the group.
        assert_eq!(select_foreground(10, &[(200, 200), (300, 300)]), None);
        // No controlling terminal / unknown.
        assert_eq!(select_foreground(-1, &[(200, 200)]), None);
        assert_eq!(select_foreground(0, &[(200, 0)]), None);
        assert_eq!(select_foreground(5, &[]), None);
    }

    #[test]
    fn stat_pgrps_parse_survives_hostile_comm() {
        let line = "42 ((a) b c) S 1 77 77 34816 77 4194304 0 0";
        assert_eq!(parse_stat_pgrps(line), Some((77, 77)));
        assert_eq!(parse_stat_pgrps("1 (x) S 1 5 5 0 -1 0"), Some((5, -1)));
        assert_eq!(parse_stat_pgrps("garbage"), None);
        assert_eq!(parse_stat_pgrps("1 (x) S 1 5"), None);
    }

    #[test]
    fn memory_status_parser_is_line_oriented_and_bounded() {
        let pretty = "Name:\tthegn\nVmRSS:\t 128000 kB  \nVmSwap:\t 32000 kB\n";
        assert_eq!(
            parse_memory_status(pretty),
            Some(ProcessMemoryStatus {
                swap_kb: 32_000,
                rss_kb: 128_000,
            })
        );
        assert_eq!(parse_memory_status("Name:\tthegn\nVmRSS: 128 kB\n"), None);
        assert_eq!(
            parse_memory_status("VmSwap: 999999999999999999999999 kB\nVmRSS: 1 kB"),
            None
        );
        assert_eq!(
            parse_memory_status("VmSwap: 4 kB\nVmRSS: 16"),
            Some(ProcessMemoryStatus {
                swap_kb: 4,
                rss_kb: 16
            })
        );
    }

    /// Real PTY: a bash with job control runs an OLD foreground job beside
    /// NEWER background jobs. The probe must return the foreground one — the
    /// highest-pid heuristic returns a background `sleep`.
    #[test]
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only probe for a bash binary; not on any runtime path"
    )]
    fn foreground_child_ignores_newer_background_jobs_on_a_real_pty() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        if std::process::Command::new("bash")
            .arg("-c")
            .arg("true")
            .status()
            .is_err()
        {
            return; // no bash in this environment
        }
        let (mut m, mut sl) = (0, 0);
        // SAFETY: out-params are valid; null name/termios/winsize are allowed.
        let rc = unsafe {
            libc::openpty(
                &mut m,
                &mut sl,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(rc, 0, "openpty");
        // SAFETY: fresh fds we own.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(sl)) };
        let mk = || slave.try_clone().expect("dup slave");
        let mut cmd = std::process::Command::new("bash");
        // fg job is STARTED first (lowest pid) then foregrounded; two newer
        // background jobs follow it.
        cmd.arg("-c")
            .arg("set -m; sleep 41 & sleep 42 & sleep 43 & fg %1")
            .stdin(mk())
            .stdout(mk())
            .stderr(mk());
        // SAFETY: only async-signal-safe libc calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let sh = KillOnDrop(cmd.spawn().expect("spawn bash on a pty"));
        let sh_pid = sh.0.id();
        let _keep = (master.as_raw_fd(), &slave);

        // Wait (bounded) for all three jobs to exist.
        let mut got = None;
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if children_of(sh_pid).is_some_and(|k| k.len() >= 3) {
                got = foreground_child(sh_pid);
                if got.is_some() {
                    break;
                }
            }
        }
        let kids = children_of(sh_pid).unwrap_or_default();
        let oldest = kids.iter().copied().min();
        let newest = kids.iter().copied().max();
        drop(sh); // kills + reaps the shell
        let got = got.expect("a foreground child must be found");
        assert_eq!(Some(got), oldest, "the foreground job, not pid order");
        assert_ne!(Some(got), newest, "never the newest background job");
    }

    #[test]
    fn cmdline_and_cwd_agree_with_this_very_process() {
        // Whatever the platform arm, it must answer correctly for self — the one
        // pid every platform is allowed to introspect.
        let me = std::process::id();
        let cwd = cwd_of(me);
        let argv = cmdline(me);
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert_eq!(
                cwd.as_deref(),
                std::env::current_dir().ok().as_deref(),
                "cwd_of(self) must match std::env::current_dir"
            );
            let argv = argv.expect("cmdline(self) must resolve");
            assert!(!argv.is_empty());
        } else {
            assert!(cwd.is_none() && argv.is_none());
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn scan_finds_this_process_under_its_own_cwd() {
        let cwd = std::env::current_dir().unwrap();
        assert!(pids_with_cwd_under(&cwd).contains(&std::process::id()));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn scan_finds_a_child_parked_in_a_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let child = KillOnDrop(
            std::process::Command::new("sleep")
                .arg("30")
                .current_dir(dir.path())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let found = loop {
            if pids_with_cwd_under(dir.path()).contains(&pid) {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        drop(child);
        assert!(found, "sleep's pid must be listed under its cwd");
    }

    #[test]
    fn scan_ignores_a_directory_nothing_sits_in() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        assert!(pids_with_cwd_under(dir.path()).is_empty());
    }

    #[test]
    fn walk_descendants_shapes_the_sample_tree() {
        // 1 -> 10, 11; 10 -> 100 -> 1000 -> 10000 (1000's child would sit at
        // depth 5, past the cap, so the walk never even asks for it).
        let children = |pid: u32| match pid {
            1 => Some(vec![10, 11]),
            10 => Some(vec![100]),
            11 => Some(vec![110, 111]),
            100 => Some(vec![1000]),
            1000 => Some(vec![10000]),
            10000 => Some(vec![100000]),
            _ => None,
        };
        let found = walk_descendants(children(1).unwrap(), children);
        // Breadth-first order: shallower levels fully before deeper ones.
        assert_eq!(
            found,
            vec![
                (10, 1),
                (11, 1),
                (100, 2),
                (110, 2),
                (111, 2),
                (1000, 3),
                (10000, 4),
                // (100000, 5) is cut off by DESCENDANT_MAX_DEPTH.
            ]
        );
    }

    #[test]
    fn walk_descendants_keeps_going_when_a_child_vanishes() {
        // A pid that died mid-walk yields `None` — it drops out, the rest of
        // the tree still samples.
        let children = |pid: u32| match pid {
            1 => Some(vec![10, 11]),
            10 => None,
            11 => Some(vec![110]),
            _ => None,
        };
        let found = walk_descendants(children(1).unwrap(), children);
        assert_eq!(found, vec![(10, 1), (11, 1), (110, 2)]);
    }

    #[test]
    fn parse_stat_starttime_reads_field_22_after_the_comm_parens() {
        // comm contains spaces and a paren; the numeric fields start after the
        // FINAL ')' (field 3 = state is the first token, so field 22 is token
        // index 19).
        let stat = "1234 (foo (bar) baz) S 1 1234 1234 34816 1234 4194624 ...";
        assert_eq!(parse_stat_starttime(stat), None, "too short must be None");
        let tokens: Vec<&str> = "S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 42"
            .split(' ')
            .collect();
        assert_eq!(tokens.len(), 20);
        let stat = format!("1234 (foo (bar)) {}", tokens.join(" "));
        assert_eq!(parse_stat_starttime(&stat), Some(42));
    }

    /// Regression (THE-3494): a NaN or infinite `/proc/uptime` reading made
    /// `descendants_under` panic in `Duration::from_secs_f64`, because
    /// `age_secs < 0.0` lets NaN through. Bad readings must skip the process.
    #[test]
    fn started_at_rejects_non_finite_and_negative_ages_without_panicking() {
        let now = std::time::Instant::now();
        assert_eq!(started_at(now, f64::NAN, 100, 100.0), None);
        assert_eq!(started_at(now, f64::INFINITY, 100, 100.0), None);
        assert_eq!(started_at(now, f64::NEG_INFINITY, 100, 100.0), None);
        assert_eq!(started_at(now, 10.0, 100, f64::NAN), None);
        assert_eq!(started_at(now, 0.5, 100, 100.0), None, "negative age");
        assert_eq!(
            started_at(now, 3.0, 100, 100.0),
            now.checked_sub(std::time::Duration::from_secs(2))
        );
    }
}
