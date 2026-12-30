//! The POSIX `sh` programs the SSH runner executes on the builder.
//!
//! Each one is passed to `sh -c` with positional arguments (never interpolated
//! into the text), so a project name, job id or recipe argument cannot change
//! what runs. They use only features present on both Linux and macOS (no
//! `/proc`, no GNU-only flags). All state lives under `$HOME/.thegn/jobs`:
//!
//! - `repos/<project>.git`: the bare repo the pinned commit is pushed to;
//! - `queue/<job>`: one file per queued or running heavy job (FIFO by name);
//! - `runs/<project>/<job>/`: `pid`, `log`, and `exit` or `cancelled` evidence;
//! - `work/<project>-<runner>/`: the checkout, reused job after job with its
//!   own index (`work/<project>-<runner>.index`) so unchanged files keep their
//!   timestamps, guarded by the `work/<project>-<runner>.lock` directory;
//! - `target/<project>-<runner>`: the warm `CARGO_TARGET_DIR`.
//!
//! The checkout path is stable on purpose: cargo keys a workspace crate's
//! artifacts by its source path and rebuilds a file whose timestamp moved, so
//! a fresh directory per job would rebuild (and keep) every workspace crate.

use thegn_core::remote::{REMOTE_PATH_DIRS, REMOTE_PATH_PRELUDE};

/// Where the builder's state lives, relative to its `$HOME` (also the prefix of
/// the push URL, which git resolves relative to the login directory).
pub const REMOTE_DIR: &str = ".thegn/jobs";

/// The first lines of every script: the base directory, followed by the shared
/// remote PATH prelude for git and cargo.
const PRELUDE: &str = r#"umask 077
base="$HOME/.thegn/jobs"
"#;

/// The same search path as a snippet for `git push --receive-pack`.
pub fn receive_pack() -> String {
    format!("PATH=\"{REMOTE_PATH_DIRS}\" git receive-pack")
}

/// Create the bare repo (once) and the state directories. Arguments: project.
pub fn prepare() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}set -e
repo="$base/repos/$1.git"
mkdir -p "$base/repos" "$base/queue" "$base/runs/$1" "$base/target" "$base/work"
chmod 700 "$HOME/.thegn" "$base" "$base/repos" "$base/queue" \
    "$base/runs" "$base/runs/$1" "$base/target" "$base/work"
[ -d "$repo" ] || git init --bare -q "$repo"
echo thegn-ssh-ready
"#
    )
}

/// Join the FIFO queue. Arguments: queue entry name.
pub fn enqueue() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}mkdir -p "$base/queue" && : >"$base/queue/$1" && echo queued
"#
    )
}

/// Refresh the caller's queue entry, drop entries nobody has refreshed for two
/// minutes (a client or job that died), and print the caller's zero-based
/// position. `ADMIT` is printed when that position is below the capacity. A
/// stale entry is kept while its job has a `running` marker and a live pid:
/// after the builder sleeps, the job may not have refreshed it yet.
/// Arguments: queue entry name, capacity.
pub fn admit() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}q="$base/queue"
[ -e "$q/$1" ] || {{ echo LOST; exit 0; }}
touch "$q/$1"
find "$q" -type f -mmin +2 2>/dev/null | while IFS= read -r stale; do
    live=
    for run in "$base"/runs/*/"${{stale##*/}}"; do
        [ -e "$run/running" ] || continue
        pid=
        read -r pid <"$run/pid" 2>/dev/null
        case $pid in '' | *[!0-9]*) continue ;; esac
        kill -0 "$pid" 2>/dev/null && live=1
    done
    [ -n "$live" ] || rm -f "$stale"
done
pos=0
for e in $(ls -1 "$q" | LC_ALL=C sort); do
    [ "$e" = "$1" ] && break
    pos=$((pos + 1))
done
echo "POS $pos"
[ "$pos" -lt "$2" ] && echo ADMIT
exit 0
"#
    )
}

/// Leave the queue without having started. Arguments: queue entry name.
pub fn dequeue() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}rm -f "$base/queue/$1"
echo dequeued
"#
    )
}

/// Start the recipe detached, in its own process group, with the pid recorded
/// in `runs/<project>/<job>/pid`. Prints `STARTED <pid>`. A failure before
/// anything was started prints `launch-failed: <why>` and exits 125; only
/// `launch-failed: pid` leaves it open whether the recipe started.
///
/// The detached process takes the work-tree lock (a dead holder's lock is
/// broken), brings `work/<key>` to exactly the pushed commit (`read-tree
/// --reset -u` rewrites only changed files, `clean -ffdx` drops everything
/// else) and runs the recipe there. Arguments: project, job id, commit,
/// target-dir key, then the recipe argv. The output is appended to `log`; the
/// exit status is written to `exit` (atomically) when it finishes, after which
/// the lock and the queue entry are released.
///
/// Where `caffeinate` exists (macOS), it holds off idle sleep for as long as
/// the job's pid lives, including the wait for the work-tree lock. The job is
/// detached, so no open SSH session can be relied on for that. It exits on its
/// own when the job does, and shares the job's process group for `kill`.
pub fn launch() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}fail() {{ echo "launch-failed: $1"; exit 125; }}
project=$1; job=$2; commit=$3; key=$4
shift 4
repo="$base/repos/$project.git"
run="$base/runs/$project/$job"
mkdir -p "$run" "$base/work/$key" "$base/target/$key" || fail dirs
chmod 700 "$HOME/.thegn" "$base" "$base/repos" "$base/queue" \
    "$base/runs" "$base/runs/$project" "$run" "$base/work" \
    "$base/work/$key" "$base/target" "$base/target/$key" || fail perms
git --git-dir="$repo" cat-file -e "$commit^{{commit}}" 2>/dev/null || fail commit
grp() {{
    if command -v setsid >/dev/null 2>&1; then setsid "$@"
    elif command -v perl >/dev/null 2>&1; then
        perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV or exit 127' -- "$@"
    else return 127
    fi
}}
command -v setsid >/dev/null 2>&1 || command -v perl >/dev/null 2>&1 || fail "no setsid or perl"
: >"$run/log"
( grp sh -c '
run=$1; entry=$2; repo=$3; job=$4; commit=$5; work=$6; target=$7; shift 7
echo $$ >"$run/pid.tmp" && mv "$run/pid.tmp" "$run/pid" || exit 125
: >"$run/running"
if [ -e "$run/cancel" ]; then
    : >"$run/stopped"
    rm -f "$run/running"
    rm -f "$entry"
    git --git-dir="$repo" update-ref -d "refs/thegn/jobs/$job" 2>/dev/null
    exit 0
fi
if command -v caffeinate >/dev/null 2>&1; then
    caffeinate -i -w $$ </dev/null >/dev/null 2>&1 &
fi
( while [ -e "$run/running" ]; do touch "$entry" 2>/dev/null; sleep 20; done ) </dev/null >/dev/null 2>&1 &
hb=$!
lock="$work.lock"
until mkdir "$lock" 2>/dev/null; do
    holder=
    read -r holder <"$lock/pid" 2>/dev/null
    if [ -n "$holder" ] && ! kill -0 "$holder" 2>/dev/null; then
        rm -rf "$lock"
    else
        sleep 1
    fi
done
echo $$ >"$lock/pid"
G() {{ GIT_INDEX_FILE="$work.index" git --git-dir="$repo" --work-tree="$work" "$@"; }}
if ! G read-tree --reset -u "$commit" >>"$run/log" 2>&1 \
    || ! G clean -ffdxq >>"$run/log" 2>&1; then
    echo "thegn-job: cannot check out the job commit" >>"$run/log"
    code=125
elif ! cd "$work"; then
    echo "thegn-job: cannot enter the checkout" >>"$run/log"
    code=125
else
    CARGO_TARGET_DIR=$target; THEGN_SELECTED_JOB=1
    export CARGO_TARGET_DIR THEGN_SELECTED_JOB
    "$@" </dev/null >>"$run/log" 2>&1
    code=$?
fi
rm -rf "$lock"
rm -f "$run/running"
kill "$hb" 2>/dev/null
echo "$code" >"$run/exit.tmp" && mv "$run/exit.tmp" "$run/exit"
rm -f "$entry"
git --git-dir="$repo" update-ref -d "refs/thegn/jobs/$job" 2>/dev/null
exit "$code"
' thegn-job-run "$run" "$base/queue/$job" "$repo" "$job" "$commit" "$base/work/$key" \
    "$base/target/$key" "$@" </dev/null >/dev/null 2>&1 & )
n=0
while [ ! -s "$run/pid" ] && [ "$n" -lt 100 ]; do
    sleep 0.1
    n=$((n + 1))
done
[ -s "$run/pid" ] || fail pid
read -r pid <"$run/pid"
echo "STARTED $pid"
"#
    )
}

/// Report the run's state and the end of its log, rotating the log when it has
/// grown past the cap (the writer appends, so truncating in place is safe).
/// Prints header lines (`STATE`, `EXIT`, `TRUNC`, `SIZE`), a `---` line, then
/// the raw log tail. Arguments: project, job id, log cap, bytes kept on
/// rotation, tail bytes returned.
pub fn poll() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}run="$base/runs/$1/$2"
[ -d "$run" ] || {{ echo "STATE missing"; exit 0; }}
state=starting
if [ -s "$run/exit" ]; then state=exited
elif [ -e "$run/cancelled" ]; then state=cancelled
elif [ -s "$run/pid" ]; then
    read -r pid <"$run/pid"
    if kill -0 "$pid" 2>/dev/null; then state=running
    elif [ -s "$run/exit" ]; then state=exited
    else state=dead
    fi
fi
echo "STATE $state"
if [ "$state" = exited ]; then read -r c <"$run/exit"; echo "EXIT $c"; fi
log="$run/log"
size=0
[ -f "$log" ] && size=$(wc -c <"$log" | tr -d ' ')
if [ "$size" -gt "$3" ]; then
    tail -c "$4" "$log" >"$log.keep" && cat "$log.keep" >"$log"
    rm -f "$log.keep"
    : >"$run/trunc"
    size=$(wc -c <"$log" | tr -d ' ')
fi
if [ -e "$run/trunc" ]; then echo "TRUNC 1"; else echo "TRUNC 0"; fi
echo "SIZE $size"
echo "---"
[ -f "$log" ] && tail -c "$5" "$log"
exit 0
"#
    )
}

/// Stop the job's process group: TERM, ten seconds of grace, then KILL.
/// The job leader is started as a session leader, so its process group id
/// equals its pid. That lets us recognize surviving children after the leader
/// exits. Where `ps` reports session ids (Linux), a member must also match the
/// session; BSD/macOS `ps` has no `sid` keyword, so there the match is on the
/// group alone. Without a session id, identity relies on the process group and
/// has a pid-reuse window. Exit 0: group is gone; 3: it survived KILL; 4:
/// identity or liveness could not be established.
/// Arguments: project, job id.
pub fn kill() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}run="$base/runs/$1/$2"
repo="$base/repos/$1.git"
mkdir -p "$run"
: >"$run/cancel"
read -r pid <"$run/pid" 2>/dev/null
case $pid in
    '' | *[!0-9]*)
        n=0
        while [ "$n" -lt 20 ] && [ ! -e "$run/stopped" ] && [ ! -s "$run/pid" ]; do
            sleep 0.1
            n=$((n + 1))
        done
        if [ -e "$run/stopped" ]; then
            rm -f "$base/queue/$2"
            git --git-dir="$repo" update-ref -d "refs/thegn/jobs/$2" 2>/dev/null
            exit 0
        fi
        read -r pid <"$run/pid" 2>/dev/null
        case $pid in '' | *[!0-9]*) exit 4 ;; esac
        ;;
esac
[ "$pid" -gt 1 ] || exit 4
if [ -n "$(ps -o sid= -p $$ 2>/dev/null)" ]; then cols=pgid=,sid=; has_sid=1; else cols=pgid=; has_sid=0; fi
members() {{
    ps_output=$(ps -eo "pid=,$cols" 2>/dev/null) || return 1
    printf '%s\n' "$ps_output" | awk -v id="$pid" -v s="$has_sid" '$2 == id && (s == 0 || $3 == id) {{ print $1 }}'
}}
current=$(ps -o "$cols" -p "$pid" 2>/dev/null | awk -v s="$has_sid" 'NF {{ print $1 " " (s == 1 ? $2 : $1) }}')
if [ -n "$current" ]; then
    current_pgid=${{current%% *}}
    current_sid=${{current#* }}
    [ "$current_pgid" = "$pid" ] && [ "$current_sid" = "$pid" ] || exit 4
fi
group=$(members) || exit 4
if [ -n "$group" ]; then
    kill -TERM "-$pid" 2>/dev/null
    n=0
    while [ "$n" -lt 10 ] && [ -n "$(members)" ]; do
        sleep 1
        n=$((n + 1))
    done
    if [ -n "$(members)" ]; then
        kill -KILL "-$pid" 2>/dev/null
        sleep 1
    fi
fi
group=$(members) || exit 4
[ -z "$group" ] || exit 3
# A TERM/KILL ends the leader before it can clear its own `running` marker,
# so the marker cannot prove liveness; the leader process itself can.
if [ -e "$run/running" ] && [ ! -s "$run/exit" ] && kill -0 "$pid" 2>/dev/null; then exit 3; fi
rm -f "$base/queue/$2" "$run/running"
git --git-dir="$repo" update-ref -d "refs/thegn/jobs/$2" 2>/dev/null
: >"$run/cancelled"
for l in "$base"/work/*.lock; do
    [ -d "$l" ] || continue
    h=
    read -r h <"$l/pid" 2>/dev/null
    [ "$h" = "$pid" ] && rm -rf "$l"
done
exit 0
"#
    )
}

/// After a result was read: drop the job's queue entry and ref, and delete
/// run logs older than three days. Arguments: project, job id.
pub fn clean() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}repo="$base/repos/$1.git"
rm -f "$base/queue/$2"
git --git-dir="$repo" update-ref -d "refs/thegn/jobs/$2" 2>/dev/null
for run in "$base/runs/$1"/*; do
    [ -d "$run" ] || continue
    [ -e "$run/exit" ] || [ -e "$run/cancelled" ] || continue
    find "$run" -maxdepth 0 -type d -mtime +3 -exec rm -rf {{}} + 2>/dev/null
done
echo cleaned
exit 0
"#
    )
}

/// Admission gate: the builder's free RAM (`FREE_RAM_KB`), free disk on the
/// state directory's filesystem (`FREE_KB`) and one-minute load (`LOAD1`), each
/// omitted when the host cannot read it. Linux reads `/proc`; macOS uses
/// `vm_stat` and `sysctl`. No arguments.
pub fn gate() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}if [ -r /proc/meminfo ]; then
    awk '/^MemAvailable:/ {{ print "FREE_RAM_KB " $2 }}' /proc/meminfo
elif command -v vm_stat >/dev/null 2>&1; then
    vm_stat | awk '/page size of/ {{ ps = $8 }} /^Pages (free|inactive):/ {{ p += $3 }} END {{ if (ps > 0) print "FREE_RAM_KB " int(p * ps / 1024) }}'
fi
df -Pk "$base" 2>/dev/null | awk 'NR==2 {{ print "FREE_KB " $4 }}'
if [ -r /proc/loadavg ]; then
    awk '{{ print "LOAD1 " $1 }}' /proc/loadavg
elif command -v sysctl >/dev/null 2>&1; then
    sysctl -n vm.loadavg 2>/dev/null | awk '{{ print "LOAD1 " $2 }}'
fi
exit 0
"#
    )
}

/// Doctor probe: is the state directory writable, is git there, is cargo
/// there, how much disk is free and, on a Mac, after how many idle minutes the
/// system sleeps under the active power settings (`SLEEP_MIN`, 0 for never;
/// omitted when `pmset` is missing or reports no figure). No arguments.
pub fn check() -> String {
    format!(
        r#"{PRELUDE}{REMOTE_PATH_PRELUDE}if mkdir -p "$base/repos" 2>/dev/null && t="$base/repos/.w$$" && : >"$t" 2>/dev/null; then
    rm -f "$t"; echo WRITABLE
else
    echo READONLY
fi
if git --version >/dev/null 2>&1; then echo GIT; else echo NOGIT; fi
if cargo --version >/dev/null 2>&1; then echo CARGO; else echo NOCARGO; fi
df -Pk "$base" 2>/dev/null | awk 'NR==2 {{ print "FREE_KB " $4 }}'
if command -v pmset >/dev/null 2>&1; then
    pmset -g 2>/dev/null | awk '$1 == "SleepDisabled" && $2 == 1 {{ off = 1 }} $1 == "sleep" {{ m = $2 }} END {{ if (off) m = 0; if (m != "") print "SLEEP_MIN " m }}'
fi
exit 0
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_job_script_and_receive_pack_carry_the_shared_path() {
        let scripts = [
            prepare(),
            enqueue(),
            admit(),
            dequeue(),
            launch(),
            poll(),
            kill(),
            clean(),
            gate(),
            check(),
        ];
        for script in scripts {
            assert!(
                script.contains(REMOTE_PATH_PRELUDE),
                "job script missing shared PATH prelude"
            );
        }
        assert_eq!(
            receive_pack(),
            format!("PATH=\"{REMOTE_PATH_DIRS}\" git receive-pack")
        );
    }
}
