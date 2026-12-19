#!/usr/bin/env bash
# Disposable native Git facts watcher proof. Runs only against an isolated
# daemon and repositories under PERF_TMP; never starts or attaches to a GUI.
# Requires the prebuilt thegn CLI, strace, timeout, and Python 3.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
requested_thegn_bin="${THEGN_BIN:-}"
# shellcheck source=test/perf/lib/env.sh
source "$root/test/perf/lib/env.sh"
perf_make_tmp
perf_sandbox_off_default
mkdir -p "$PERF_TMP/artifacts/THE-2499" "$XDG_CONFIG_HOME/thegn"
artifact="$PERF_TMP/artifacts/THE-2499"
THEGN_BIN="${requested_thegn_bin:-$(command -v thegn || true)}"
[[ -x $THEGN_BIN ]] || {
  echo 'set THEGN_BIN to the already-built thegn binary' >&2
  exit 2
}
command -v strace >/dev/null || {
  echo 'strace is required in the Linux guest' >&2
  exit 2
}
command -v timeout >/dev/null || {
  echo 'timeout is required' >&2
  exit 2
}
artifact_tmp="$PERF_TMP/artifacts/THE-2499"
artifact_out="${THE2499_ARTIFACT_DIR:-$PWD/artifacts/THE-2499}"
mkdir -p "$artifact_out"
{
  uname -a
  printf 'guest_cpu_model='
  sed -n 's/^model name[[:space:]]*:[[:space:]]*//p' /proc/cpuinfo | head -n 1
  cat /etc/os-release 2>/dev/null || true
} >"$artifact_tmp/environment.txt"

daemon_pid=''
trace_pid=''
sidebar_pid=''
panel_pid=''
stage='initializing'
proof_status='IN_PROGRESS'
failure_reason=''
cleanup() {
  local exit_status=$?
  set +e
  if ((exit_status != 0)); then
    proof_status='FAIL'
    [[ -n $failure_reason ]] || failure_reason="command exited with status $exit_status at $stage"
  fi
  [[ -n $sidebar_pid ]] && kill "$sidebar_pid" 2>/dev/null
  [[ -n $panel_pid ]] && kill "$panel_pid" 2>/dev/null
  [[ -n $sidebar_pid ]] && wait "$sidebar_pid" 2>/dev/null
  [[ -n $panel_pid ]] && wait "$panel_pid" 2>/dev/null
  if [[ -n $daemon_pid ]] && kill -0 "$daemon_pid" 2>/dev/null; then
    "$THEGN_BIN" daemon stop >/dev/null 2>&1 || kill "$daemon_pid" 2>/dev/null
  fi
  if [[ -n $trace_pid ]]; then
    kill -INT "$trace_pid" 2>/dev/null
    wait "$trace_pid" 2>/dev/null
  fi
  if [[ -d $artifact_tmp ]]; then
    {
      printf 'verdict=%s\nstage=%s\n' "$proof_status" "$stage"
      [[ -z $failure_reason ]] || printf 'failure_reason=%s\n' "$failure_reason"
      if [[ -s "$artifact/strace.stderr" ]]; then
        printf 'strace_stderr='
        tr '\n' ' ' <"$artifact/strace.stderr"
        printf '\n'
      fi
    } >"$artifact/result.txt"
  fi
  if [[ -d $artifact_tmp ]]; then
    cp -a "$artifact_tmp/." "$artifact_out/"
  fi
  perf_cleanup
}
trap cleanup EXIT
trap 'failure_reason="interrupted by SIGINT"; exit 130' INT
trap 'failure_reason="interrupted by SIGTERM"; exit 143' TERM

fail() {
  failure_reason="$1"
  echo "$failure_reason" >&2
  exit 1
}

milestone() {
  printf '%s\t%s\n' "$(date -u +%s.%N)" "$1" >>"$artifact/trace-milestones.tsv"
}

# A blank, sandbox-off shell config and isolated runtime prevent reaching any
# installed user daemon, GUI, home Git config, or user-manager service.
printf '[media]\nenabled = false\n[sandbox]\nenabled = false\n[daemon]\nenabled = true\n\n[[agents]]\nname = "shell"\ncommand = "__shell__"\n' >"$XDG_CONFIG_HOME/thegn/config.toml"
stage='daemon_start_under_strace'
strace -f -ttt -qq -e trace=execve -o "$artifact/daemon-execve.log" \
  "$THEGN_BIN" daemon >"$artifact/daemon.log" 2>"$artifact/strace.stderr" &
trace_pid=$!
milestone 'strace_launched'
daemon_pid=''
for _ in $(seq 1 100); do
  for proc_exe in /proc/[0-9]*/exe; do
    [[ -e $proc_exe ]] || continue
    candidate="${proc_exe#/proc/}"
    candidate="${candidate%/exe}"
    [[ "$(readlink -f "$proc_exe" 2>/dev/null || true)" == "$(readlink -f "$THEGN_BIN")" ]] || continue
    candidate_args="$(tr '\0' ' ' <"/proc/$candidate/cmdline" 2>/dev/null || true)"
    [[ $candidate_args == *' daemon'* ]] || continue
    candidate_parent="$(awk '/^PPid:/ {print $2}' "/proc/$candidate/status" 2>/dev/null || true)"
    if [[ $candidate_parent == "$trace_pid" ]]; then
      daemon_pid="$candidate"
      break
    fi
  done
  [[ -n $daemon_pid ]] && break
  kill -0 "$trace_pid" 2>/dev/null || break
  sleep .1
done
[[ -n $daemon_pid ]] || fail "could not identify daemon child of strace pid $trace_pid; see daemon.log and strace.stderr"
daemon_start="$(awk '{print $22}' "/proc/$daemon_pid/stat")"
trace_start="$(awk '{print $22}' "/proc/$trace_pid/stat")"
milestone 'daemon_process_identified'
printf 'strace_pid=%s\nstrace_start_ticks=%s\ndaemon_pid=%s\ndaemon_start_ticks=%s\ndaemon_ppid=%s\n' \
  "$trace_pid" "$trace_start" "$daemon_pid" "$daemon_start" "$trace_pid" >"$artifact/identity.txt"
printf 'thegn_executable=%s\ndaemon_cmdline=%s\n' \
  "$(readlink -f "/proc/$daemon_pid/exe")" \
  "$(tr '\0' ' ' <"/proc/$daemon_pid/cmdline")" >>"$artifact/identity.txt"
for _ in $(seq 1 100); do
  socket="$(find "$XDG_RUNTIME_DIR" -type s -name daemon.sock -print -quit 2>/dev/null || true)"
  [[ -n $socket ]] && break
  sleep .1
done
[[ -S ${socket:-} ]] || fail "isolated daemon did not create its socket; see daemon.log and strace.stderr"
milestone 'daemon_socket_ready'
export THEGN_CONTROL_SOCKET="$socket"
printf 'socket=%s\n' "$socket" >>"$artifact/identity.txt"

repo="$PERF_TMP/repo"
mkdir -p "$repo"
git -C "$repo" init -q -b main
git -C "$repo" config user.name 'THE-2499 fixture'
git -C "$repo" config user.email 'the-2499@example.invalid'
printf 'seed\n' >"$repo/README.md"
git -C "$repo" add README.md
git -C "$repo" commit -q -m seed
linked="$($THEGN_BIN wt new --repo "$repo" --exact-branch pane-checkout)"

# Use the daemon's configured shell agent to own one real PTY in each
# worktree. `session open` and `session send` are the existing RPC clients.
session_main="$("$THEGN_BIN" session open --agent shell --worktree "$repo")"
session_linked="$("$THEGN_BIN" session open --agent shell --worktree "$linked")"
[[ $session_main =~ ^[0-9a-f]{16}$ && $session_linked =~ ^[0-9a-f]{16}$ ]] || {
  echo "unexpected session IDs: $session_main / $session_linked" >&2
  exit 1
}
printf 'repo=%s\nlinked=%s\nsession_main=%s\nsession_linked=%s\n' \
  "$repo" "$linked" "$session_main" "$session_linked" >>"$artifact/identity.txt"
milestone 'two_pty_sessions_ready'

# Start the normal native state stream routes: one sidebar subscriber and one
# whole-panel subscriber (which includes Git). Save every real RPC frame.
"$THEGN_BIN" views tail --topic sidebar --json >"$artifact/sidebar.ndjson" 2>"$artifact/sidebar.err" &
sidebar_pid=$!
"$THEGN_BIN" views tail --topic "panel:$repo" --json >"$artifact/panel.ndjson" 2>"$artifact/panel.err" &
panel_pid=$!
printf 'sidebar_subscriber_pid=%s\npanel_subscriber_pid=%s\n' "$sidebar_pid" "$panel_pid" >>"$artifact/identity.txt"
for _ in $(seq 1 100); do
  if grep -q 'view_snapshot' "$artifact/sidebar.ndjson" 2>/dev/null &&
    grep -q 'view_snapshot' "$artifact/panel.ndjson" 2>/dev/null; then break; fi
  sleep .1
done
grep -q 'view_snapshot' "$artifact/sidebar.ndjson" || fail 'sidebar subscriber did not receive its initial view snapshot'
grep -q 'view_snapshot' "$artifact/panel.ndjson" || fail 'panel subscriber did not receive its initial view snapshot'
milestone 'both_initial_view_snapshots_received'

thread_ids_from() {
  local task_root="$1" task comm
  for task in "$task_root"/*; do
    [[ -d $task ]] || continue
    comm="$(cat "$task/comm" 2>/dev/null || true)"
    if [[ $comm == thegn-gitwatch ]]; then basename "$task"; fi
  done
  return 0
}

thread_ids() {
  thread_ids_from "/proc/$daemon_pid/task"
}

# Keep the enumeration edge cases covered even when the watcher starts too
# quickly to expose them naturally on this proof run.
thread_id_fixtures="$artifact/thread-id-fixtures"
mkdir -p "$thread_id_fixtures/zero" "$thread_id_fixtures/match-then-other/101" \
  "$thread_id_fixtures/match-then-other/102"
printf 'ordinary-thread\n' >"$thread_id_fixtures/match-then-other/101/comm"
printf 'thegn-gitwatch\n' >"$thread_id_fixtures/match-then-other/102/comm"
[[ -z $(thread_ids_from "$thread_id_fixtures/zero") ]] || fail 'empty watcher enumeration was not empty'
printf 'thegn-gitwatch\n' >"$thread_id_fixtures/match-then-other/101/comm"
printf 'ordinary-thread\n' >"$thread_id_fixtures/match-then-other/102/comm"
[[ $(thread_ids_from "$thread_id_fixtures/match-then-other") == 101 ]] ||
  fail 'watcher enumeration failed when a non-watcher followed the match'
rm -rf "$thread_id_fixtures"
milestone 'thread_id_empty_and_mixed_enumerations_passed'
for _ in $(seq 1 100); do
  thread_ids >"$artifact/watcher-thread-ids-before.txt"
  [[ -s "$artifact/watcher-thread-ids-before.txt" ]] && break
  sleep .1
done
[[ -s "$artifact/watcher-thread-ids-before.txt" ]] || {
  echo 'could not identify the daemon Git facts watcher thread in /proc' >&2
  exit 1
}
milestone 'git_watcher_thread_ready'

# Measure the native sidebar and whole-panel routes together after their first
# builds have settled, across the 15 s PR and 30 s CI refresh windows. Git has
# no timer of its own, so no Git subprocess should start in this interval.
stage='subscribed_idle_sample'
subscribed_secs="${THE2499_SUBSCRIBED_SECONDS:-60}"
if ! { [[ $subscribed_secs =~ ^[0-9]+$ ]] && ((subscribed_secs >= 30 && subscribed_secs <= 120)); }; then
  fail 'THE2499_SUBSCRIBED_SECONDS must be 30..120 (default 60)'
fi
sleep 3
subscribed_start_epoch="$(date -u +%s.%N)"
date -u +%FT%TZ >"$artifact/subscribed-idle-start-utc.txt"
milestone 'subscribed_idle_interval_started'
sleep "$subscribed_secs"
subscribed_end_epoch="$(date -u +%s.%N)"
date -u +%FT%TZ >"$artifact/subscribed-idle-end-utc.txt"
milestone 'subscribed_idle_interval_ended'
python3 - "$artifact/daemon-execve.log" "$subscribed_start_epoch" "$subscribed_end_epoch" \
  "$artifact/subscribed-idle-assertions.txt" <<'PY'
import pathlib, re, sys
trace = pathlib.Path(sys.argv[1])
start, end, result = float(sys.argv[2]), float(sys.argv[3]), pathlib.Path(sys.argv[4])
events, git_events = [], []
trace_records = 0
record = re.compile(
    r'^(?:(?:\[pid\s+\d+\]\s+)?(?P<time>\d+\.\d+)(?:\s+\d+)?|'
    r'\d+\s+(?P<time_bare_pid>\d+\.\d+))\s+execve\("(?P<path>(?:\\.|[^\"])*)"'
)
for line in trace.read_text(errors="replace").splitlines():
    match = record.match(line)
    if not match:
        if "execve(" in line:
            raise SystemExit(f"could not parse execve trace record: {line}")
        continue
    trace_records += 1
    timestamp = float(match.group("time") or match.group("time_bare_pid"))
    executable = match.group("path")
    if start <= timestamp <= end:
        events.append(line)
        if re.search(r"(?:^|/)git(?:-[^/\"]+)?$", executable):
            git_events.append(line)
if not trace_records:
    raise SystemExit("trace contains no execve records; startup tracing was not established")
result.write_text(
    f"subscribed_idle_start_epoch={start:.9f}\nsubscribed_idle_end_epoch={end:.9f}\n"
    f"subscribed_idle_window_seconds={end-start:.3f}\n"
    f"execve_count={len(events)}\ngit_execve_starts={len(git_events)}\n"
    f"trace_records_parseable=true\n"
    f"assertion={'PASS' if not git_events else 'FAIL'}\n"
    + ("" if not git_events else "git_execve_events:\n" + "\n".join(git_events) + "\n")
)
if git_events:
    raise SystemExit("Git subprocess activity occurred while native subscribers were idle")
PY
milestone 'subscribed_idle_assertions_passed'

# Ordinary Git commands are typed into separate live PTYs; wait for the
# daemon-published state bodies to contain each result (no control mutation).
"$THEGN_BIN" session send --session "$session_main" --text \
  "printf 'proof-main\\n' > proof-file" --enter
python3 - "$artifact/panel.ndjson" <<'PY'
import json, pathlib, sys, time
path = pathlib.Path(sys.argv[1])
deadline = time.monotonic() + 30
while time.monotonic() < deadline:
    found = False
    for line in path.read_text(errors="replace").splitlines():
        try: frame = json.loads(line)
        except json.JSONDecodeError: continue
        if "proof-file" in json.dumps(frame.get("body", {}), sort_keys=True):
            found = True
            break
    if found:
        break
    time.sleep(.1)
else:
    raise SystemExit("timed out waiting for proof-file in panel view")
PY
cp "$artifact/panel.ndjson" "$artifact/panel-before-commit.ndjson"
python3 - "$artifact/panel-before-commit.ndjson" <<'PY'
import json, sys
found = False
for line in open(sys.argv[1], errors="replace"):
    try: frame = json.loads(line)
    except json.JSONDecodeError: continue
    body = json.dumps(frame.get("body", {}), sort_keys=True)
    if "proof-file" in body: found = True
if not found: raise SystemExit("panel subscriber never published the live untracked file")
PY
python3 - "$artifact/sidebar.ndjson" "$repo" "$artifact/sidebar-before-commit.rev" <<'PY'
import json, pathlib, sys, time
path, repo, result = pathlib.Path(sys.argv[1]), sys.argv[2], pathlib.Path(sys.argv[3])
def objects(value):
    if isinstance(value, dict):
        yield value
        for child in value.values(): yield from objects(child)
    elif isinstance(value, list):
        for child in value: yield from objects(child)
deadline = time.monotonic() + 20
while time.monotonic() < deadline:
    candidates = []
    for line in path.read_text(errors="replace").splitlines():
        try: frame = json.loads(line)
        except json.JSONDecodeError: continue
        if isinstance(frame.get("rev"), int) and any(
            obj.get("path") == repo and isinstance(obj.get("dirty"), int) and obj["dirty"] > 0
            for obj in objects(frame.get("body", {}))
        ):
            candidates.append(frame["rev"])
    if candidates:
        result.write_text(f"{max(candidates)}\n")
        break
    time.sleep(.1)
else:
    raise SystemExit("sidebar never published the main worktree's dirty badge")
PY
wc -c <"$artifact/panel-before-commit.ndjson" >"$artifact/panel-before-commit.bytes"
"$THEGN_BIN" session send --session "$session_main" --text \
  'git add proof-file && git commit -m pane-commit' --enter
"$THEGN_BIN" session send --session "$session_linked" --text \
  'git checkout -b pane-checkout-live' --enter
milestone 'pty_git_commands_sent'
python3 - "$THEGN_BIN" "$session_main" "$session_linked" "$artifact" <<'PY'
import pathlib, subprocess, sys, time
binary, main, linked, out = sys.argv[1:]
out = pathlib.Path(out)
deadline = time.monotonic() + 30
while time.monotonic() < deadline:
    snapshots = []
    for session, name in ((main, "pane-main.txt"), (linked, "pane-linked.txt")):
        try:
            result = subprocess.run([binary, "session", "snapshot", "--session", session, "--text"],
                                    text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=5)
        except subprocess.TimeoutExpired as exc:
            raise SystemExit(f"timed out reading PTY session {session}") from exc
        snapshots.append(result.stdout)
        (out / name).write_text(result.stdout)
    if ("pane-commit" in snapshots[0]
            and "Switched to a new branch" in snapshots[1]
            and "pane-checkout-live" in snapshots[1]):
        break
    time.sleep(.1)
else:
    raise SystemExit("timed out waiting for typed Git commands in their PTYs")
PY
milestone 'typed_pty_git_outputs_confirmed'

# Confirm the ordinary commands changed the real repositories and per-worktree
# refs, in addition to their PTY output and published views. These Git reads
# are in the active proof phase, before subscriber release and the quiet sample.
main_commit_oid="$(git -C "$repo" rev-parse HEAD)"
main_commit="$(git -C "$repo" show -s --format=%s "$main_commit_oid")"
main_commit_parent="$(git -C "$repo" show -s --format=%P "$main_commit_oid")"
main_file_content="$(git -C "$repo" show "$main_commit_oid:proof-file")"
main_branch="$(git -C "$repo" symbolic-ref --short HEAD)"
linked_branch="$(git -C "$linked" symbolic-ref --short HEAD)"
linked_head_ref="$(git -C "$linked" symbolic-ref HEAD)"
linked_head_oid="$(git -C "$linked" rev-parse HEAD)"
worktree_listing="$(git -C "$repo" worktree list --porcelain)"
[[ $main_commit == pane-commit ]] || fail "main pane did not create the expected commit object (subject=$main_commit)"
[[ -n $main_commit_parent && $main_file_content == proof-main ]] ||
  fail 'main pane commit does not contain the expected file and seed parent'
[[ $main_branch == main ]] || fail "main pane commit changed unexpected branch $main_branch"
[[ $linked_branch == pane-checkout-live && $linked_head_ref == refs/heads/pane-checkout-live ]] ||
  fail "linked pane checkout did not update its per-worktree branch ref (branch=$linked_branch ref=$linked_head_ref)"
[[ $linked_head_oid == "$main_commit_parent" ]] ||
  fail "linked checkout does not point at the seed commit (head=$linked_head_oid parent=$main_commit_parent)"
grep -Fqx "worktree $linked" <<<"$worktree_listing" || fail 'linked worktree path is absent from Git worktree refs'
grep -Fqx "branch refs/heads/pane-checkout-live" <<<"$worktree_listing" || fail 'linked branch ref is absent from Git worktree listing'
{
  printf 'main_branch=%s\nmain_commit_oid=%s\nmain_commit_parent=%s\nmain_commit_subject=%s\n' \
    "$main_branch" "$main_commit_oid" "$main_commit_parent" "$main_commit"
  printf 'main_commit_proof_file_content=%s\nlinked_branch=%s\nlinked_head_ref=%s\nlinked_head_oid=%s\n' \
    "$main_file_content" "$linked_branch" "$linked_head_ref" "$linked_head_oid"
  printf 'linked_path_registered=true\nlinked_branch_registered=true\n'
} >"$artifact/git-ref-assertions.txt"
milestone 'ordinary_git_objects_and_linked_refs_confirmed'

# Independent frame assertions: the sidebar publishes the checkout branch;
# the panel publishes the ordinary commit's changed Git status. Keep all raw
# frames for review as well as the machine-readable assertion result.
python3 - "$artifact" "$repo" "$linked" <<'PY'
import json, pathlib, sys, time
out, repo, linked = map(pathlib.Path, sys.argv[1:])
deadline = time.monotonic() + 20
def records(path):
    result = []
    for line in path.read_text(errors="replace").splitlines():
        try: result.append(json.loads(line))
        except json.JSONDecodeError: pass
    return result
def objects(value):
    if isinstance(value, dict):
        yield value
        for child in value.values(): yield from objects(child)
    elif isinstance(value, list):
        for child in value: yield from objects(child)
def git_refresh_seen(frames, topic, baseline_rev):
    for frame in frames:
        if (frame.get("topic") == topic
                and frame.get("kind") in ("view_snapshot", "view_delta")
                and not frame.get("stale", False)
                and isinstance(frame.get("rev"), int)
                and frame["rev"] > baseline_rev):
            if "proof-file" not in json.dumps(frame.get("body", {}), sort_keys=True):
                return True
    return False
def linked_branch_seen(frames, path, branch):
    return any(obj.get("path") == path and obj.get("branch") == branch
               for frame in frames for obj in objects(frame.get("body", {})))
def main_dirty_cleared(frames, path, baseline_rev):
    return any(isinstance(frame.get("rev"), int) and frame["rev"] > baseline_rev
               and obj.get("path") == path and obj.get("dirty") == 0
               for frame in frames for obj in objects(frame.get("body", {})))

# Regression cases: unrelated panel sections cannot satisfy a Git refresh,
# and a branch on another sidebar row cannot satisfy the linked checkout.
assert not git_refresh_seen([{
    "topic": "panel:wt_main:pr", "kind": "view_delta", "rev": 99,
    "body": {"state": "ready"},
}], "panel:wt_main:git", 2)
assert not linked_branch_seen([{"body": {"worktrees": [
    {"path": "/other", "branch": "pane-checkout-live"},
]}}], "/linked", "pane-checkout-live")
baseline = records(out / "panel-before-commit.ndjson")
baseline_git = [frame for frame in baseline
                if isinstance(frame.get("topic"), str)
                and frame["topic"].startswith("panel:")
                and frame["topic"].endswith(":git")
                and "proof-file" in json.dumps(frame.get("body", {}), sort_keys=True)]
if not baseline_git:
    raise SystemExit("no baseline Git section frame contains proof-file")
git_topic = baseline_git[-1]["topic"]
baseline_rev = baseline_git[-1].get("rev")
if not isinstance(baseline_rev, int):
    raise SystemExit("baseline Git section frame has no revision")
while time.monotonic() < deadline:
    side = records(out / "sidebar.ndjson")
    panel = records(out / "panel.ndjson")
    # Read only new frames after the captured untracked-file state. PR/CI
    # frames are excluded by topic, and the Git body must advance its revision.
    baseline_bytes = int((out / "panel-before-commit.bytes").read_text())
    with (out / "panel.ndjson").open(errors="replace") as source:
        source.seek(baseline_bytes)
        post_commit = []
        for line in source:
            try: post_commit.append(json.loads(line))
            except json.JSONDecodeError: pass
    branch_seen = linked_branch_seen(side, str(linked), "pane-checkout-live")
    dirty_baseline = int((out / "sidebar-before-commit.rev").read_text())
    dirty_cleared = main_dirty_cleared(side, str(repo), dirty_baseline)
    commit_seen = git_refresh_seen(post_commit, git_topic, baseline_rev)
    if branch_seen and dirty_cleared and commit_seen:
        (out / "refresh-assertions.json").write_text(json.dumps({
            "sidebar_checkout_branch_refreshed": True,
            "sidebar_main_dirty_badge_cleared": True,
            "sidebar_dirty_baseline_rev": dirty_baseline,
            "git_section_commit_facts_refreshed": True,
            "git_topic": git_topic,
            "git_baseline_rev": baseline_rev,
            "sidebar_frames": len(side), "panel_frames": len(panel),
        }, indent=2) + "\n")
        break
    time.sleep(.1)
else:
    raise SystemExit(
        f"subscriber refresh missing: linked_branch={branch_seen}, "
        f"main_dirty_cleared={dirty_cleared}, git_commit={commit_seen}"
    )
PY

# Drop one route and prove the watcher remains while whole-panel Git interest
# is live, then drop the last route and wait for the watcher to exit.
stage='subscriber_disconnect_and_watcher_release'
kill "$sidebar_pid"
wait "$sidebar_pid" 2>/dev/null || true
sidebar_pid=''
milestone 'sidebar_subscriber_process_reaped'
for _ in $(seq 1 100); do
  thread_ids >"$artifact/watcher-thread-ids-after-sidebar.txt"
  [[ -s "$artifact/watcher-thread-ids-after-sidebar.txt" ]] && break
  sleep .1
done
[[ -s "$artifact/watcher-thread-ids-after-sidebar.txt" ]] || fail 'watcher stopped while whole-panel subscriber remained'
kill "$panel_pid"
wait "$panel_pid" 2>/dev/null || true
panel_pid=''
milestone 'panel_subscriber_process_reaped'
for _ in $(seq 1 100); do
  thread_ids >"$artifact/watcher-thread-ids-after-last-subscriber.txt"
  [[ ! -s "$artifact/watcher-thread-ids-after-last-subscriber.txt" ]] && break
  sleep .1
done
[[ ! -s "$artifact/watcher-thread-ids-after-last-subscriber.txt" ]] || fail 'watcher thread remained after the last Git subscriber left'
milestone 'last_git_interest_released_watcher_exited'
printf 'last_interest_released=true\n' >"$artifact/release-assertion.txt"

# Bound the no-exec/no-Git claim to a quiet timed interval after release. The
# daemon was traced from launch, avoiding sibling ptrace attach entirely.
stage='quiet_idle_sample'
sample_secs="${THE2499_IDLE_SECONDS:-120}"
if ! { [[ $sample_secs =~ ^[0-9]+$ ]] && ((sample_secs >= 10 && sample_secs <= 120)); }; then
  fail 'THE2499_IDLE_SECONDS must be 10..120 (default 120)'
fi
idle_start_epoch="$(date -u +%s.%N)"
date -u +%FT%TZ >"$artifact/idle-start-utc.txt"
milestone 'quiet_idle_interval_started'
printf 'window_seconds=%s\ntrace_source=daemon-startup-child\n' "$sample_secs" >>"$artifact/identity.txt"
sleep "$sample_secs"
idle_end_epoch="$(date -u +%s.%N)"
date -u +%FT%TZ >"$artifact/idle-end-utc.txt"
milestone 'quiet_idle_interval_ended'
python3 - "$artifact/daemon-execve.log" "$idle_start_epoch" "$idle_end_epoch" "$artifact/idle-assertions.txt" <<'PY'
import pathlib, re, sys
trace = pathlib.Path(sys.argv[1])
start, end, result = float(sys.argv[2]), float(sys.argv[3]), pathlib.Path(sys.argv[4])
events, git_events = [], []
trace_records = 0
record = re.compile(
    r'^(?:(?:\[pid\s+\d+\]\s+)?(?P<time>\d+\.\d+)(?:\s+\d+)?|'
    r'\d+\s+(?P<time_bare_pid>\d+\.\d+))\s+execve\("(?P<path>(?:\\.|[^"])*)"'
)
for line in trace.read_text(errors="replace").splitlines():
    match = record.match(line)
    if not match:
        if "execve(" in line:
            raise SystemExit(f"could not parse execve trace record: {line}")
        continue
    trace_records += 1
    timestamp, executable = float(match.group("time") or match.group("time_bare_pid")), match.group("path")
    if start <= timestamp <= end:
        events.append(line)
        if re.search(r"(?:^|/)git(?:-[^/\"]+)?$", executable):
            git_events.append(line)
if not trace_records:
    raise SystemExit("trace contains no execve records; startup tracing was not established")
result.write_text(
    f"idle_start_epoch={start:.9f}\nidle_end_epoch={end:.9f}\n"
    f"idle_window_seconds={end-start:.3f}\nexecve_count={len(events)}\n"
    f"git_execve_starts={len(git_events)}\n"
    f"trace_records_parseable=true\n"
    f"assertion={'PASS' if not events and not git_events else 'FAIL'}\n"
    + ("" if not events else "execve_events:\n" + "\n".join(events) + "\n")
)
if events or git_events:
    raise SystemExit("execve activity occurred during the quiet idle interval")
PY
milestone 'quiet_idle_assertions_passed'
stage='complete'
proof_status='PASS'
echo "PASS: native watcher proof artifacts: $artifact_out"
