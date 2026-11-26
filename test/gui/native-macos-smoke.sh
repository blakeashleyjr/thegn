#!/usr/bin/env bash
# Owner-run Apple-silicon smoke against a private Unix-socket daemon.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
thegn="${THEGN_BIN:-}"
gui="${THEGN_GUI:-}"
[[ -x $thegn ]] || {
  echo "set THEGN_BIN to an executable thegn build" >&2
  exit 2
}
[[ -x $gui ]] || {
  echo "set THEGN_GUI to an executable thegn-gui build" >&2
  exit 2
}
for tool in python3 shasum sw_vers; do
  command -v "$tool" >/dev/null || {
    echo "missing required tool: $tool" >&2
    exit 2
  }
done

stamp="$(date -u +%Y%m%dT%H%M%SZ)"
artifact_root="${THEGN_2496_ARTIFACT_ROOT:-$HOME/.cache/thegn-remote/thegn/artifacts/THE-2496}"
out="${1:-$artifact_root/$stamp-$$/evidence}"
[[ ! -e $out ]] || {
  echo "evidence directory already exists: $out" >&2
  exit 2
}
mkdir -p "$out/screenshots"
out="$(cd "$out" && pwd)"
runtime="$(mktemp -d /tmp/tgng.XXXXXX)"
chmod 700 "$runtime"
root="$out/isolation"
daemon_pid=""
relay_pid=""
relay_control_sock="$runtime/r.ctl"
gui_pid=""
daemon_sock="$runtime/d.sock"
gui_sock="$runtime/g.sock"
# shellcheck disable=SC2329 # invoked by the EXIT trap below
cleanup() {
  if [[ -n $gui_pid ]] && kill -0 "$gui_pid" 2>/dev/null; then
    kill "$gui_pid" 2>/dev/null || true
    wait "$gui_pid" 2>/dev/null || true
  fi
  if [[ -n $relay_pid ]] && kill -0 "$relay_pid" 2>/dev/null; then
    # Ask the relay to retire its listener and active bridges before reaping
    # its supervisor. Bound both waits so a stuck bridge cannot stall cleanup.
    "$relay_control" stop >/dev/null 2>&1 || true
    kill -TERM "$relay_pid" 2>/dev/null || true
    for _ in $(seq 1 30); do
      kill -0 "$relay_pid" 2>/dev/null || break
      sleep 0.1
    done
    if kill -0 "$relay_pid" 2>/dev/null; then kill -KILL "$relay_pid" 2>/dev/null || true; fi
    wait "$relay_pid" 2>/dev/null || true
  fi
  if [[ -n $daemon_pid ]] && kill -0 "$daemon_pid" 2>/dev/null; then
    kill -TERM "$daemon_pid" 2>/dev/null || true
    for _ in $(seq 1 50); do
      kill -0 "$daemon_pid" 2>/dev/null || break
      sleep 0.1
    done
    if kill -0 "$daemon_pid" 2>/dev/null; then kill -KILL "$daemon_pid" 2>/dev/null || true; fi
    wait "$daemon_pid" 2>/dev/null || true
  fi
  rm -rf -- "$runtime"
  echo "native-macos-smoke: evidence retained at $out"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$root/state" "$root/config/thegn" "$root/data" "$root/cache" "$root/home" "$root/work"
chmod 700 "$root" "$root/work"
export HOME="$root/home" XDG_STATE_HOME="$root/state" XDG_RUNTIME_DIR="$runtime"
export XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data" XDG_CACHE_HOME="$root/cache"
export GIT_CONFIG_NOSYSTEM=1 THEGN_SANDBOX_BACKEND=none THEGN_LOG=info RUST_LOG=info

# All terminal clients use this wrapper, including commands pasted into a
# second terminal. Its environment and cwd cannot inherit pane/profile scope.
client="$out/native-client"
cat >"$client" <<EOF
#!/bin/sh
cd $(printf '%q' "$root/work")
exec /usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME=$(printf '%q' "$HOME") \\
  XDG_STATE_HOME=$(printf '%q' "$XDG_STATE_HOME") XDG_RUNTIME_DIR=$(printf '%q' "$XDG_RUNTIME_DIR") \\
  XDG_CONFIG_HOME=$(printf '%q' "$XDG_CONFIG_HOME") XDG_DATA_HOME=$(printf '%q' "$XDG_DATA_HOME") \\
  XDG_CACHE_HOME=$(printf '%q' "$XDG_CACHE_HOME") GIT_CONFIG_NOSYSTEM=1 \\
  THEGN_SANDBOX_BACKEND=none THEGN_LOG=info RUST_LOG=info "\$@"
EOF
chmod 700 "$client"

sock_config="${daemon_sock//\\/\\\\}"
sock_config="${sock_config//\"/\\\"}"
printf '[daemon]\nenabled = true\nsocket = "%s"\n' "$sock_config" >"$XDG_CONFIG_HOME/thegn/config.toml"

cat >"$root/work/native-smoke-fixture.sh" <<'EOF'
#!/bin/sh
printf 'NATIVE_SMOKE_READY\n'
while IFS= read -r line; do
  case "$line" in
    __SIZE__) printf 'NATIVE_SMOKE_SIZE '; stty size ;;
    __DISCONNECTED_MARKER__) printf 'NATIVE_SMOKE_DISCONNECTED_MARKER\n' ;;
    __EXIT__) printf 'NATIVE_SMOKE_EXIT\n'; exit 0 ;;
    *) printf 'NATIVE_SMOKE_INPUT:%s\n' "$line" ;;
  esac
done
EOF
chmod 700 "$root/work/native-smoke-fixture.sh"
mkdir -p "$root/work/src"
cat >"$root/work/README.md" <<'EOF'
# THE-2496 disposable GUI workspace

Use this repository for native GUI sidebar tree and file selection checks.
EOF
printf 'native GUI sidebar selection fixture\n' >"$root/work/src/native-smoke.txt"

cat >"$root/work/relay.py" <<'PY'
#!/usr/bin/env python3
"""Parent-owned relay with a local control socket and verified readiness."""
import os, signal, socket, sys, threading

target, exposed, control = sys.argv[1:]
lock = threading.Lock()
listener = None
stopping = threading.Event()
bridges = {}
pause_next_connect = False

def bridge(client, server):
    upstream = None
    release_connect = None
    try:
        upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        global pause_next_connect
        with lock:
            # stop() may have raced the connect. Never let a bridge escape
            # the stop snapshot after the listener has been retired.
            if listener is not server or stopping.is_set():
                client.close()
                upstream.close()
                return
            bridge_state = bridges.get(client)
            if bridge_state is None:
                client.close()
                upstream.close()
                return
            bridge_state["upstream"] = upstream
            bridge_state["state"] = "registered"
            if pause_next_connect:
                pause_next_connect = False
                release_connect = threading.Event()
                bridge_state["release_connect"] = release_connect
        if release_connect is not None:
            release_connect.wait()
        with lock:
            if listener is not server or stopping.is_set():
                return
        # Register before connect so stop() can also shut down this in-flight
        # half of a bridge instead of acknowledging around a racing connect.
        upstream.connect(target)
        with lock:
            if listener is not server or stopping.is_set():
                return
            bridge_state["state"] = "established"
        def copy(src, dst):
            try:
                while True:
                    data = src.recv(65536)
                    if not data: break
                    dst.sendall(data)
            except OSError: pass
            try: dst.shutdown(socket.SHUT_WR)
            except OSError: pass
        a = threading.Thread(target=copy, args=(client, upstream), daemon=True)
        b = threading.Thread(target=copy, args=(upstream, client), daemon=True)
        a.start(); b.start(); a.join(); b.join()
    except OSError: pass
    finally:
        with lock:
            bridges.pop(client, None)
        client.close()
        if upstream: upstream.close()

def start():
    global listener
    with lock:
        if listener is not None: return
        # Check the daemon before publishing the GUI endpoint. If it is down,
        # fail without leaving a bound but unusable socket behind.
        upstream_probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            upstream_probe.settimeout(2)
            upstream_probe.connect(target)
        finally:
            upstream_probe.close()
        try: os.unlink(exposed)
        except FileNotFoundError: pass
        server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            server.bind(exposed)
            os.chmod(exposed, 0o600)
            server.listen(8)
            # The local connect verifies this instance is accepting before
            # readiness is returned. Reap the probe from the accept queue.
            probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                probe.settimeout(2)
                probe.connect(exposed)
            finally:
                probe.close()
            server.settimeout(2)
            queued, _ = server.accept()
            queued.close()
            server.settimeout(None)
        except BaseException:
            server.close()
            try: os.unlink(exposed)
            except FileNotFoundError: pass
            raise
        listener = server
        threading.Thread(target=accept, args=(server,), daemon=True).start()

def accept(server):
    while not stopping.is_set():
        try: client, _ = server.accept()
        except OSError: return
        with lock:
            if listener is not server or stopping.is_set():
                client.close()
                continue
            bridges[client] = {"upstream": None, "state": "pending", "release_connect": None}
        threading.Thread(target=bridge, args=(client, server), daemon=True).start()

def stop():
    global listener
    with lock:
        old, listener = listener, None
        if old:
            old.close()
            try: os.unlink(exposed)
            except FileNotFoundError: pass
        active = list(bridges.items())
        # Shutdown both directions before acknowledging stop. This makes an
        # accepted GUI stream observe EOF and interrupts blocked copy threads.
        for client, state in active:
            release_connect = state.get("release_connect")
            if release_connect is not None:
                release_connect.set()
            for sock in (client, state.get("upstream")):
                if sock is None:
                    continue
                try: sock.shutdown(socket.SHUT_RDWR)
                except OSError: pass
                try: sock.close()
                except OSError: pass

def terminate(_sig, _frame):
    stopping.set(); stop()
    try: os.unlink(control)
    except FileNotFoundError: pass
    raise SystemExit(0)

signal.signal(signal.SIGTERM, terminate)
ctl = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
try: os.unlink(control)
except FileNotFoundError: pass
ctl.bind(control); os.chmod(control, 0o600); ctl.listen(4)
start()
while True:
    conn, _ = ctl.accept()
    with conn:
        try:
            cmd = conn.recv(16).decode().strip()
            if cmd == "stop": stop(); reply = "stopped"
            elif cmd == "start": start(); reply = "ready"
            elif cmd == "pause-next":
                with lock: pause_next_connect = True
                reply = "paused-next"
            elif cmd == "status":
                with lock:
                    pending = sum(1 for state in bridges.values() if state["state"] in ("pending", "registered"))
                    registered = sum(1 for state in bridges.values() if state["state"] == "registered")
                    established = sum(1 for state in bridges.values() if state["state"] == "established")
                reply = f"pending={pending} registered={registered} established={established}"
            else: reply = "invalid command"
        except Exception as e: reply = f"error: {e}"
        conn.sendall(reply.encode())
PY
chmod 700 "$root/work/relay.py"

relay_control="$out/relay-control"
cat >"$relay_control" <<EOF
#!/bin/sh
set -eu
case "\${1:-}" in
  stop|start|pause-next|status)
    /usr/bin/python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.settimeout(3); s.connect(sys.argv[1]); s.sendall(sys.argv[2].encode()); r=s.recv(128).decode(); print(r); expected={"stop":"stopped","start":"ready","pause-next":"paused-next"}; sys.exit(0 if r == expected.get(sys.argv[2], "") or (sys.argv[2] == "status" and r.startswith("pending=")) else 1)' $(printf '%q' "$relay_control_sock") "\$1"
    ;;
  *) echo 'usage: relay-control start|stop' >&2; exit 2 ;;
esac
EOF
chmod 700 "$relay_control"

cat >"$out/native-env.sh" <<EOF
# Source in a second terminal for the smoke run. All clients go through the
# clean environment/cwd wrapper, and relay-control changes only the GUI link.
export THEGN_SMOKE_BIN=$(printf '%q' "$thegn") THEGN_SMOKE_DIR=$(printf '%q' "$out")
export THEGN_SMOKE_WORK=$(printf '%q' "$root/work") THEGN_SMOKE_SESSION_FILE=$(printf '%q' "$out/fixture.txt")
export THEGN_SMOKE_SOCKET=$(printf '%q' "$daemon_sock") THEGN_SMOKE_GUI_SOCKET=$(printf '%q' "$gui_sock")
export THEGN_SMOKE_CLIENT=$(printf '%q' "$client") THEGN_SMOKE_RELAY=$(printf '%q' "$relay_control")
thegn_smoke() { "\$THEGN_SMOKE_CLIENT" "\$THEGN_SMOKE_BIN" "\$@"; }
EOF

codesign -dv --verbose=2 "$gui" >"$out/gui-codesign.txt" 2>&1 || true

cat >"$out/manifest.txt" <<EOF
Issue: THE-2496 native GUI interaction smoke
Source commit: $(git -C "$repo" rev-parse HEAD)
GUI binary: $gui
GUI SHA-256: $(shasum -a 256 "$gui" | awk '{print $1}')
thegn binary: $thegn
thegn SHA-256: $(shasum -a 256 "$thegn" | awk '{print $1}')
macOS: $(sw_vers -productVersion) ($(sw_vers -buildVersion))
architecture: $(uname -m)
model: $(sysctl -n hw.model 2>/dev/null || echo unavailable)
daemon: owned foreground Unix daemon, pidfile=$out/daemon.pid
daemon socket: $daemon_sock
GUI socket relay: $gui_sock (same-user local Unix relay)
GUI feature requirement: a11y
evidence directory: $out
EOF

cd "$root/work"
"$client" /usr/bin/git init "$root/work" >"$out/worktree-init.log"
"$client" /usr/bin/git -C "$root/work" -c user.name='THE-2496 smoke' \
  -c user.email='the-2496-smoke@example.invalid' -c commit.gpgsign=false \
  add README.md src/native-smoke.txt
"$client" /usr/bin/git -C "$root/work" -c user.name='THE-2496 smoke' \
  -c user.email='the-2496-smoke@example.invalid' -c commit.gpgsign=false \
  commit -m 'Seed native GUI smoke workspace' >"$out/worktree-commit.log"
"$client" "$thegn" daemon --socket "$daemon_sock" >"$out/daemon.log" 2>&1 &
daemon_pid=$!
printf '%s\n' "$daemon_pid" >"$out/daemon.pid"
ready=0
for _ in $(seq 1 100); do
  if ! kill -0 "$daemon_pid" 2>/dev/null; then break; fi
  if "$client" "$thegn" api call hello >"$out/hello.json" 2>/dev/null; then
    ready=1
    break
  fi
  sleep 0.2
done
if [[ $ready != 1 ]]; then
  echo "isolated daemon not ready; see $out/daemon.log" >&2
  exit 1
fi
"$client" "$thegn" wt new --repo "$root/work" native-smoke-selection \
  >"$out/worktree-register.log" 2>&1

# Before any write request, assert the expected host identity, write scope,
# explicit endpoint and empty roster. The Unix socket retains same-UID auth.
python3 - "$out/hello.json" "$(hostname) thegn " <<'PY'
import json,sys
h=json.load(open(sys.argv[1]))
if not h.get("server", "").startswith(sys.argv[2]):
    raise SystemExit(f"unexpected daemon identity: {h!r}")
scopes=h.get("scopes", [])
if "write" not in scopes and "admin" not in scopes:
    raise SystemExit(f"daemon greeting lacks required write authorization: {h!r}")
PY
"$client" "$thegn" api call sessions.list >"$out/sessions-initial.json"
python3 - "$out/sessions-initial.json" <<'PY'
import json, sys
v=json.load(open(sys.argv[1])); v=v.get("data",v) if isinstance(v,dict) else v
s=v.get("sessions",[]) if isinstance(v,dict) else v
if s: raise SystemExit(f"expected empty isolated daemon roster, got {s!r}")
PY
params="$(python3 -c 'import json,sys; print(json.dumps({"argv":[sys.argv[1]],"cwd":sys.argv[2],"rows":24,"cols":80}))' "$root/work/native-smoke-fixture.sh" "$root/work")"
"$client" "$thegn" api call sessions.open --params "$params" >"$out/session-open.json"
"$client" "$thegn" api call sessions.list >"$out/sessions-before-gui.json"
session="$(
  python3 - "$out/sessions-before-gui.json" <<'PY'
import json,sys
v=json.load(open(sys.argv[1])); v=v.get("data",v) if isinstance(v,dict) else v
s=v.get("sessions",[]) if isinstance(v,dict) else v
if not isinstance(s,list) or len(s)!=1 or not s[0].get("id"):
    raise SystemExit(f"expected one fixture session on isolated daemon, got {v!r}")
print(s[0]["id"])
PY
)"
printf 'session=%s\nsocket=%s\ngui_socket=%s\ndaemon_pid=%s\n' "$session" "$daemon_sock" "$gui_sock" "$daemon_pid" >"$out/fixture.txt"
/usr/bin/python3 "$root/work/relay.py" "$daemon_sock" "$gui_sock" \
  "$relay_control_sock" >"$out/relay.log" 2>&1 &
relay_pid=$!
relay_ready=0
for _ in $(seq 1 50); do
  kill -0 "$relay_pid" 2>/dev/null || {
    cat "$out/relay.log" >&2
    exit 1
  }
  if "$relay_control" start >"$out/relay-ready.txt" 2>&1; then
    relay_ready=1
    break
  fi
  sleep 0.1
done
[[ $relay_ready == 1 ]] || {
  echo 'relay supervisor failed readiness check' >&2
  exit 1
}

# Independently qualify relay stop/reconnect before the desktop smoke: force a
# registered pending upstream, prove the daemon and fixture survive stop, then
# send a real input request through the restored relay and stop that live bridge.
python3 - "$gui_sock" "$relay_control_sock" "$client" "$thegn" "$session" "$out" <<'PY'
import base64, errno, http.client, json, os, pathlib, socket, subprocess, sys, time

gui_sock, control_sock, client, thegn, session, out = sys.argv[1:]
out = pathlib.Path(out)
evidence = {"session": session}

def control(command):
    with socket.socket(socket.AF_UNIX) as ctl:
        ctl.settimeout(5)
        ctl.connect(control_sock)
        ctl.sendall(command.encode())
        return ctl.recv(128).decode()

def wait_status(expected):
    for _ in range(50):
        status = control("status")
        if expected in status:
            return status
        time.sleep(.02)
    raise RuntimeError(f"relay did not report {expected!r}; last status={status!r}")

def assert_unavailable(check):
    path_exists = os.path.lexists(gui_sock)
    connect_error = None
    probe = socket.socket(socket.AF_UNIX)
    try:
        probe.settimeout(.5)
        probe.connect(gui_sock)
    except OSError as exc:
        connect_error = {
            "errno": exc.errno,
            "name": errno.errorcode.get(exc.errno),
            "message": str(exc),
        }
    finally:
        probe.close()
    observed = {
        "path": gui_sock,
        "path_exists": path_exists,
        "connect_error": connect_error,
    }
    evidence.setdefault("listener_removal_checks", {})[check] = observed
    if path_exists or connect_error is None or connect_error["errno"] != errno.ENOENT:
        raise RuntimeError(
            f"GUI relay listener removal check {check!r} failed: {observed!r}; "
            "expected absent pathname and connect ENOENT"
        )
    return observed

def call(capability, params=None):
    argv = [client, thegn, "api", "call", capability]
    if params is not None:
        argv += ["--params", json.dumps(params)]
    return json.loads(subprocess.check_output(argv, text=True))

def snapshot():
    result = call("sessions.snapshot", {"s": session})
    value = result.get("data", result)
    return result, base64.b64decode(value["ansi_b64"])

def input_line(line):
    payload = base64.b64encode((line + "\n").encode()).decode()
    call("sessions.input", {"s": session, "b64": payload})

def wait_for(text):
    for _ in range(50):
        result, raw = snapshot()
        if text.encode() in raw:
            return result
        time.sleep(.1)
    raise RuntimeError(f"fixture did not render {text!r} in decoded ansi_b64 snapshot")

def fixture_reply(marker):
    return wait_for(f"NATIVE_SMOKE_INPUT:{marker}")

try:
    evidence["fixture_ready"] = wait_for("NATIVE_SMOKE_READY").get("ok", True)
    paused = control("pause-next")
    if paused != "paused-next":
        raise RuntimeError(f"relay did not arm pending-upstream case: {paused!r}")
    pending = socket.socket(socket.AF_UNIX)
    pending.settimeout(5)
    pending.connect(gui_sock)
    evidence["pending_upstream_status"] = wait_status("pending=1")
    evidence["registered_upstream_status"] = wait_status("registered=1")
    stopped = control("stop")
    if stopped != "stopped":
        raise RuntimeError(f"relay stop with pending upstream did not acknowledge: {stopped!r}")
    if pending.recv(1) != b"":
        raise RuntimeError("pending upstream client did not receive EOF after stop")
    pending.close()
    pending_socket_check = assert_unavailable("after_pending_stop")
    evidence["pending_upstream_stop"] = {"control": stopped, "client": "EOF", "socket": pending_socket_check}
    evidence["daemon_during_pending_stop"] = snapshot()[0]

    offline_marker = "__HARNESS_OFFLINE_MARKER__"
    input_line(offline_marker)
    offline_snapshot = fixture_reply(offline_marker)
    evidence["offline_marker"] = offline_marker
    evidence["offline_fixture_reply"] = offline_snapshot
    evidence["offline_socket_check"] = assert_unavailable("after_offline_fixture_reply")

    restored = control("start")
    if restored != "ready":
        raise RuntimeError(f"relay restore failed: {restored!r}")

    post_marker = "__HARNESS_RECONNECTED_MARKER__"
    payload = json.dumps({"b64": base64.b64encode((post_marker + "\n").encode()).decode()}).encode()
    restored_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    restored_sock.settimeout(5)
    restored_sock.connect(gui_sock)
    request = (f"POST /v1/sessions/{session}/input HTTP/1.1\r\n"
               f"Host: localhost\r\nContent-Type: application/json\r\n"
               f"Content-Length: {len(payload)}\r\nConnection: keep-alive\r\n\r\n").encode() + payload
    restored_sock.sendall(request)
    response = http.client.HTTPResponse(restored_sock)
    response.begin()
    response_body = response.read()
    if response.status != 200:
        raise RuntimeError(f"restored relay HTTP input returned {response.status}: {response_body!r}")
    response_json = json.loads(response_body)
    if not response_json.get("sent"):
        raise RuntimeError(f"restored relay response did not confirm input: {response_json!r}")
    evidence["restored_http_request"] = {"path": f"POST /v1/sessions/{session}/input", "status": response.status, "body": response_json}
    evidence["established_bridge_status"] = wait_status("established=1")
    evidence["post_reconnect_fixture_reply"] = fixture_reply(post_marker)
    stopped_established = control("stop")
    if stopped_established != "stopped":
        raise RuntimeError(f"relay stop with established bridge did not acknowledge: {stopped_established!r}")
    if restored_sock.recv(1) != b"":
        raise RuntimeError("established bridge did not receive EOF after stop")
    restored_sock.close()
    established_socket_check = assert_unavailable("after_established_stop")
    evidence["established_bridge_stop"] = {"control": stopped_established, "client": "EOF", "socket": established_socket_check}
    final_start = control("start")
    if final_start != "ready":
        raise RuntimeError(f"final relay restart failed: {final_start!r}")
    final_marker = "__HARNESS_FINAL_ATTACH_MARKER__"
    final_payload = json.dumps({"b64": base64.b64encode((final_marker + "\n").encode()).decode()}).encode()
    final_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    final_sock.settimeout(5)
    final_sock.connect(gui_sock)
    final_request = (f"POST /v1/sessions/{session}/input HTTP/1.1\r\n"
                     f"Host: localhost\r\nContent-Type: application/json\r\n"
                     f"Content-Length: {len(final_payload)}\r\nConnection: close\r\n\r\n").encode() + final_payload
    final_sock.sendall(final_request)
    final_response = http.client.HTTPResponse(final_sock)
    final_response.begin()
    final_response_body = final_response.read()
    final_sock.close()
    if final_response.status != 200:
        raise RuntimeError(f"final relay attach probe returned {final_response.status}: {final_response_body!r}")
    final_response_json = json.loads(final_response_body)
    if not final_response_json.get("sent"):
        raise RuntimeError(f"final relay attach probe did not confirm input: {final_response_json!r}")
    evidence["final_restart_attach_probe"] = {
        "control": final_start,
        "path": f"POST /v1/sessions/{session}/input",
        "status": final_response.status,
        "body": final_response_json,
        "fixture_reply": fixture_reply(final_marker),
    }
    print(f"relay reconnect qualified: session={session}; pending and established bridge stops; final relay restart reached the same fixture")
except Exception as exc:
    evidence["failure"] = f"{type(exc).__name__}: {exc}"
    raise
finally:
    (out / "relay-reconnect.json").write_text(json.dumps(evidence, indent=2) + "\n")
PY

cat <<EOF
Native GUI smoke is ready.
Isolated state: $root
Evidence directory: $out
Fixture session: $session
Daemon socket: $daemon_sock
GUI relay socket: $gui_sock

The GUI opens interactively. In a second terminal, source
$out/native-env.sh and use test/gui/native-macos-capture.sh at each checkpoint.
Use the reserved Ctrl+Shift+Space focus chord after clicking the intended pane.
Follow test/gui/native-macos-smoke.md for same-session relay reconnect steps.
EOF

/usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$HOME" \
  XDG_STATE_HOME="$XDG_STATE_HOME" XDG_RUNTIME_DIR="$XDG_RUNTIME_DIR" \
  XDG_CONFIG_HOME="$XDG_CONFIG_HOME" XDG_DATA_HOME="$XDG_DATA_HOME" \
  XDG_CACHE_HOME="$XDG_CACHE_HOME" GIT_CONFIG_NOSYSTEM=1 \
  THEGN_SANDBOX_BACKEND=none THEGN_LOG=info RUST_LOG=info \
  "$gui" --socket "$gui_sock" --session "$session" --interactive \
  >"$out/gui.log" 2>&1 &
gui_pid=$!
printf '%s\n' "$gui_pid" >"$out/gui.pid"
if wait "$gui_pid"; then status=0; else status=$?; fi
printf 'GUI exit status: %s\n' "$status" >>"$out/manifest.txt"
exit "$status"
