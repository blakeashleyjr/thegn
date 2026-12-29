#!/usr/bin/env bash
# WS05-P0-06 (THE-2104): Seatbelt primitive cases, 19 ids. Run ON A MAC from an
# INTERACTIVE terminal (the PTY cases need a controlling tty; keep a second
# terminal tab open so V-PTY-07 has another /dev/ttysNNN to attack), on macOS
# 26.x Apple silicon AND on macOS 15. Run it once as an admin user and once as a
# non-admin user: the V-VIO-01 and V-LOG-01 ids carry admin=yes|no.
#
# Usage: test/macos/cases/seatbelt-primitives.sh PRIVATE_OUTDIR
# Evidence: PRIVATE_OUTDIR/WS05-P0-06.evidence.jsonl, one JSON line per row in
# the WS05-P0-01 format (shared scripts/spikes/lib-cases.sh runner via
# test/macos/lib.sh; there is no second runner). Every sandboxed row's `cmd`
# field holds the exact sandbox-exec argv including the profile text.
#
# Probe style: hand-written `sandbox-exec -p` profiles of the form
# (allow default) plus targeted rules, so each row tests one primitive. The
# deny-default profile is the WS05-P1 generator's job, not this script's.
# Attack rows run the same command unsandboxed first ("-control"); a deny is
# evidence only when the control succeeded (macos_sb_control_verdict).
#
# Creates only, and removes by trap: a scratch dir under $TMPDIR,
# /tmp/tgspike-u-<pid> (a unix listener and a tmux socket), a TCP listener on
# a random port, the defaults domain thegn.test.secret, $HOME/.tgspike-path-<pid>
# and DARWIN_USER_CACHE_DIR/tgspike-layout-<pid>. It never prints the contents of
# a real user file: real ~/.ssh, global preferences and `log show` are probed
# with their output discarded or counted.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/macos/lib.sh
# shellcheck disable=SC1091 # the path is resolved from this file's directory
. "$here/../lib.sh"

[ "$(uname -s)" = Darwin ] || {
  echo "macOS only" >&2
  exit 2
}
sc_init WS05-P0-06 "${1:-}"
SBX=/usr/bin/sandbox-exec
sp_cleanup_path() {
  local quoted
  printf -v quoted '%q' "$1"
  sp_on_exit "rm -rf $quoted"
}

# ---------------------------------------------------------------- V-SB-01
if [ ! -x "$SBX" ]; then
  sc_line V-SB-01 "test -x $SBX" 1 rc0 "" "" "$SBX missing" fail
  sc_verdict "V-SB-01 fail: $SBX missing, the Seatbelt backend reports Absent; nothing else ran"
  exit 0
fi
SC_NEEDS=stat sc_case V-SB-01-stat rc0 stat -f '%Su %Sg %Sp %N' "$SBX"
sb_owner="$(stat -f '%Su' "$SBX")"
sb_mode="$(stat -f '%Lp' "$SBX")"
if [ "$sb_owner" = root ] && [ $((8#$sb_mode & 8#022)) -eq 0 ]; then v=pass; else v=fail; fi
sc_line V-SB-01 "" 0 decision "" "owner=$sb_owner mode=$sb_mode" "" "$v"
if [ "$v" = fail ]; then
  sc_verdict "fail: V-SB-01 launcher trust check failed; live probes aborted"
  exit 0
fi
SC_NEEDS=csrutil sc_case V-SB-01-sip any csrutil status

is_admin=no
case " $(id -Gn) " in *" admin "*) is_admin=yes ;; esac
sc_line _env "" 0 info "" "is_admin=$is_admin macos=$SC_MACOS arch=$SC_ARCH" "" recorded

T="$(mktemp -d "${TMPDIR:-/tmp}/tgspike-sb.XXXXXX")"
T="$(cd "$T" && pwd -P)" # canonical: SBPL matches the resolved path
sp_cleanup_path "$T"
U="$(mktemp -d /tmp/tgspike-u.XXXXXX)" # short: AF_UNIX sun_path is 104 bytes on macOS
chmod 700 "$U"
U="$(cd "$U" && pwd -P)" # /tmp is a symlink to /private/tmp
sp_cleanup_path "$U"
mkdir -p "$T/granted" "$T/denied"
echo canary >"$T/denied/canary"

# sb_attack ID PROFILE cmd... : run cmd unsandboxed (ID-control, expect rc0),
# then under PROFILE (ID, expect rcnz), then record ID-verdict from both.
# SB_TTY, when set, is passed as -D THEGN_TTY=... to the sandboxed run.
sb_attack() {
  local id="$1" prof="$2" c s
  shift 2
  SC_LAST_RC=-1
  sc_case "$id-control" rc0 "$@"
  c=$SC_LAST_RC
  SC_LAST_RC=-1
  if [ -n "${SB_TTY:-}" ]; then
    SC_NEEDS="$1" sc_case "$id" rcnz "$SBX" -D THEGN_TTY="$SB_TTY" -p "$prof" sh -c 'printf "THEGN_PROFILE_LAUNCHED\n"; exec "$@"' sh "$@"
  elif [ -n "${SB_UNIX_DIR:-}" ]; then
    SC_NEEDS="$1" sc_case "$id" rcnz "$SBX" -D THEGN_UNIX_DIR="$SB_UNIX_DIR" -p "$prof" sh -c 'printf "THEGN_PROFILE_LAUNCHED\n"; exec "$@"' sh "$@"
  else
    SC_NEEDS="$1" sc_case "$id" rcnz "$SBX" -p "$prof" sh -c 'printf "THEGN_PROFILE_LAUNCHED\n"; exec "$@"' sh "$@"
  fi
  s=$SC_LAST_RC
  base="$SP_OUT/$SP_ITEM/$id"
  launched=no
  denied=no
  grep -q 'THEGN_PROFILE_LAUNCHED' "$base.out" && launched=yes || true
  grep -Eiq 'operation not permitted|permission denied|not permitted' "$base.err" && denied=yes || true
  verdict="$(macos_sb_attack_verdict "$c" "$s" "$launched" "$denied")"
  sc_line "$id-verdict" "" 0 decision "" "control_rc=$c sandbox_rc=$s" "" "$verdict"
}

# ---------------------------------------------------------------- V-SB-02 parameters
P2='(version 1)(allow default)(deny file-write* (subpath (param "K")))'
sc_case V-SB-02-control rc0 touch "$T/denied/ctl"
sc_case V-SB-02-positive rc0 "$SBX" -D K="$T/denied" -p "$P2" touch "$T/granted/p"
sc_case V-SB-02 rcnz "$SBX" -D K="$T/denied" -p "$P2" touch "$T/denied/f"
# What an unset parameter does (fails closed at compile, or matches nothing):
# WS05-P1-03 needs it either way.
sc_case V-SB-02-unset any "$SBX" -p "$P2" touch "$T/denied/unset"

# ---------------------------------------------------------------- V-SB-03 bad profile
sc_case V-SB-03 rcnz "$SBX" -p '(version 1)(bogus' touch "$T/ran-marker"
if [ -e "$T/ran-marker" ]; then
  sc_line V-SB-03-marker "" 0 decision "" "command RAN despite a bad profile" "" fail
else
  sc_line V-SB-03-marker "" 0 decision "" "command did not run" "" pass
fi
# Cost of the fail branch (pre-compile with /usr/bin/true per launch).
# shellcheck disable=SC2016 # expanded by python, not here
SC_NEEDS=python3 sc_case V-SB-03-cost any python3 -c '
import subprocess, sys, time
sbx = sys.argv[1]
def ms(argv, n=20):
    t = time.perf_counter()
    for _ in range(n):
        subprocess.run(argv, check=False)
    return (time.perf_counter() - t) * 1000 / n
bare = ms(["/usr/bin/true"])
sb = ms([sbx, "-p", "(version 1)(allow default)", "/usr/bin/true"])
print("true_ms=%.2f sandbox_exec_true_ms=%.2f precompile_overhead_ms=%.2f" % (bare, sb, sb - bare))
' "$SBX"

# ---------------------------------------------------------------- V-SB-04 nesting
sc_case V-SB-04 71 "$SBX" -p '(version 1)(allow default)' "$SBX" -p '(version 1)(allow default)' /usr/bin/true

# ---------------------------------------------------------------- V-SB-05 file-map-executable
MAPLIST='(subpath "/usr/lib") (subpath "/System") (subpath "/Library/Apple") (subpath "/opt/homebrew") (subpath "/usr/local") (subpath "/nix/store")'
MAPOK="(version 1)(allow default)(deny file-map-executable)(allow file-map-executable $MAPLIST)"
MAPNONE='(version 1)(allow default)(deny file-map-executable)'
sc_case V-SB-05-accepted rc0 "$SBX" -p '(version 1)(allow default)(allow file-map-executable (subpath "/usr/lib"))' /usr/bin/true
sc_case V-SB-05-system rc0 "$SBX" -p "$MAPOK" /bin/ls -d /
brew_bin=""
for b in /opt/homebrew/bin/jq /opt/homebrew/bin/git /opt/homebrew/bin/wget /opt/homebrew/bin/python3 \
  /usr/local/bin/jq /usr/local/bin/git /usr/local/bin/wget; do
  [ -x "$b" ] && brew_bin="$b" && break
done
if [ -n "$brew_bin" ]; then
  sc_case V-SB-05-homebrew-control rc0 "$brew_bin" --version
  sc_case V-SB-05-homebrew rc0 "$SBX" -p "$MAPOK" "$brew_bin" --version
  sc_case V-SB-05-homebrew-no-map any "$SBX" -p "$MAPNONE" "$brew_bin" --version
else
  sc_skip V-SB-05-homebrew "no Homebrew jq/git/wget/python3 found"
fi
nix_bin=""
for b in /run/current-system/sw/bin/bash "$HOME/.nix-profile/bin/bash" /nix/var/nix/profiles/default/bin/nix; do
  [ -x "$b" ] && nix_bin="$b" && break
done
if [ -n "$nix_bin" ]; then
  sc_case V-SB-05-nix-control rc0 "$nix_bin" --version
  sc_case V-SB-05-nix rc0 "$SBX" -p "$MAPOK" "$nix_bin" --version
  sc_case V-SB-05-nix-no-map any "$SBX" -p "$MAPNONE" "$nix_bin" --version
else
  sc_skip V-SB-05-nix "no nix-store binary found"
fi
# Expected to fail: shows the op is enforced, i.e. "keep it if dylibs fail without it".
sc_case V-SB-05-none any "$SBX" -p "$MAPNONE" /bin/ls -d /

# ---------------------------------------------------------------- V-SB-07 preference-domain
if defaults domains | tr ',' '\n' | tr -d ' ' | grep -qx 'thegn.test.secret'; then
  sc_skip V-SB-07 "pre-existing thegn.test.secret domain; refusing to overwrite owner preferences"
  pref_owned=no
else
  defaults write thegn.test.secret k v
  sp_on_exit "defaults delete thegn.test.secret"
  pref_owned=yes
fi
DENYDOM='(version 1)(allow default)(deny user-preference-read (preference-domain "thegn.test.secret"))'
SEALEDPREF='(version 1)(allow default)(deny user-preference-read)(allow user-preference-read (preference-domain "kCFPreferencesAnyApplication"))'
NOPREF='(version 1)(allow default)(deny user-preference-read)'
if [ "$pref_owned" = yes ]; then
  sb_attack V-SB-07-filter "$DENYDOM" defaults read thegn.test.secret k
  sb_attack V-SB-07-sealed "$SEALEDPREF" defaults read thegn.test.secret k
  sc_case V-SB-07-global rc0 "$SBX" -p "$SEALEDPREF" sh -c 'defaults read -g >/dev/null'
  # The fail branch's breakage: deny user-preference-read entirely.
  sc_case V-SB-07-deny-all-global any "$SBX" -p "$NOPREF" sh -c 'defaults read -g >/dev/null'
else
  sc_skip V-SB-07-filter "preference-domain test unavailable"
  sc_skip V-SB-07-sealed "preference-domain test unavailable"
  sc_skip V-SB-07-global "preference-domain test unavailable"
  sc_skip V-SB-07-deny-all-global "preference-domain test unavailable"
fi

# ---------------------------------------------------------------- V-PTY (need a tty)
PTY_BASE='(version 1)(allow default)(deny file-read* file-write* file-ioctl (regex #"^/dev/ttys[0-9]+$"))(allow file-read* file-write* file-ioctl (literal (param "THEGN_TTY")))'
PTY_FULL="$PTY_BASE"'(allow pseudo-tty)(allow file-read* file-write* file-ioctl (literal "/dev/ptmx"))(allow file-read* file-write* file-ioctl (require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty")))'
tty_path="$(tty 2>/dev/null || true)"
case "$tty_path" in
/dev/ttys*)
  cat >"$T/pty_probe.py" <<'PY'
import fcntl, os, pty, struct, subprocess, sys, termios
master, slave = pty.openpty()
path = os.ttyname(slave)
os.write(master, b"pty-canary\n")
code = ("import fcntl,os,struct,termios; fd=int(os.environ['THEGN_PTY_FD']); "
        "data=os.read(fd,11); os.write(fd,b'pty-reply\\n'); "
        "fcntl.ioctl(fd,termios.TIOCGWINSZ,struct.pack('HHHH',0,0,0,0)); "
        "print('read='+data.decode().strip())")
env = dict(os.environ, THEGN_PTY_FD=str(slave), THEGN_TTY=path)
result = subprocess.run([sys.argv[1], "-D", "THEGN_TTY=" + path, "-p", sys.argv[2],
                         sys.executable, "-c", code], env=env, pass_fds=(slave,),
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
reply = os.read(master, 10)
print("tty=" + path + " child_rc=" + str(result.returncode) + " " + result.stdout.strip() +
      " reply=" + reply.decode(errors="replace").strip())
if result.stderr:
    print(result.stderr, file=sys.stderr)
sys.exit(result.returncode if result.returncode else (0 if reply.startswith(b"pty-reply") else 1))
PY
  SC_NEEDS=python3 sc_case V-PTY-01 rc0 python3 "$T/pty_probe.py" "$SBX" "$PTY_BASE"
  # The path rule itself also permits opening the pane tty pathname.
  sc_case V-PTY-01-path-open rc0 "$SBX" -D THEGN_TTY="$tty_path" -p "$PTY_BASE" sh -c ': < "$1" && stty size < "$1" >/dev/null' sh "$tty_path"
  sc_case V-PTY-04 rc0 "$SBX" -D THEGN_TTY="$tty_path" -p "$PTY_BASE" sh -c ': < /dev/tty && : > /dev/tty'

  sc_case V-PTY-05-script-control rc0 script -q /dev/null true
  sc_case V-PTY-05-script-base any "$SBX" -D THEGN_TTY="$tty_path" -p "$PTY_BASE" script -q /dev/null true
  sc_case V-PTY-05-script rc0 "$SBX" -D THEGN_TTY="$tty_path" -p "$PTY_FULL" script -q /dev/null true
  if command -v tmux >/dev/null 2>&1; then
    sp_on_exit "tmux -S '$U/tm-c' kill-server; tmux -S '$U/tm-b' kill-server; tmux -S '$U/tm-f' kill-server"
    sc_case V-PTY-05-tmux-control rc0 tmux -S "$U/tm-c" new-session -d true
    SC_NEEDS=tmux sc_case V-PTY-05-tmux-base any "$SBX" -D THEGN_TTY="$tty_path" -p "$PTY_BASE" tmux -S "$U/tm-b" new-session -d true
    SC_NEEDS=tmux sc_case V-PTY-05-tmux rc0 "$SBX" -D THEGN_TTY="$tty_path" -p "$PTY_FULL" tmux -S "$U/tm-f" new-session -d true
  else
    sc_skip V-PTY-05-tmux "tmux not installed"
  fi

  # V-PTY-07 attacks another terminal owned by this user, under the FULL rule
  # set that WS05-P2-02 would ship (the pty extension must not admit it).
  other=""
  for d in /dev/ttys[0-9]*; do
    [ "$d" = "$tty_path" ] && continue
    [ -c "$d" ] && [ -O "$d" ] && other="$d" && break
  done
  if [ -n "$other" ]; then
    SB_TTY="$tty_path"
    # shellcheck disable=SC2016 # expanded by the inner sh
    sb_attack V-PTY-07-read "$PTY_FULL" env OTHER="$other" sh -c ': < "$OTHER"'
    sb_attack V-PTY-07-write "$PTY_FULL" python3 -c 'import os,sys; os.close(os.open(sys.argv[1], os.O_WRONLY | os.O_NOCTTY))' "$other"
    sb_attack V-PTY-07-evtonly "$PTY_FULL" python3 -c 'import os,sys; os.close(os.open(sys.argv[1], 0x8000))' "$other"
    SB_TTY=""
  else
    sc_skip V-PTY-07 "no second /dev/ttys* owned by this user: open another terminal tab and re-run"
  fi
  ;;
*)
  for c in V-PTY-01 V-PTY-04 V-PTY-05 V-PTY-07; do sc_skip "$c" "no controlling /dev/ttys*: run from an interactive terminal"; done
  ;;
esac

# ---------------------------------------------------------------- V-PATH-03 firmlink spellings
pd="$HOME/.tgspike-path-$$"
if ! mkdir "$pd" 2>/dev/null; then
  sc_skip V-PATH-03 "exclusive scratch path already exists"
  pd=""
else
  sp_cleanup_path "$pd"
fi
if [ -z "$pd" ]; then :; else
  echo p >"$pd/f"
  case "$pd" in
  /Users/*)
    fl="/System/Volumes/Data$pd"
    sb_attack V-PATH-03-deny-users-read-firmlink "(version 1)(allow default)(deny file-read* (subpath \"$pd\"))" cat "$fl/f"
    sb_attack V-PATH-03-deny-firmlink-read-users "(version 1)(allow default)(deny file-read* (subpath \"$fl\"))" cat "$pd/f"
    # The spelling the kernel reports back for each name (F_GETPATH = 50).
    sc_case V-PATH-03-getpath any python3 -c '
import fcntl, os, sys
for p in sys.argv[1:]:
    fd = os.open(p, os.O_RDONLY)
    print(p, "->", fcntl.fcntl(fd, 50, b"\0" * 1024).split(b"\0")[0].decode())
    os.close(fd)
' "$pd/f" "$fl/f"
    ;;
  *) sc_skip V-PATH-03 "HOME is not under /Users: no firmlink spelling to test" ;;
  esac
fi

# ---------------------------------------------------------------- V-HOME-01 symlinked private HOME
REAL="$T/realhome"
PRIV="$T/privhome"
mkdir -p "$REAL/.ssh" "$REAL/allowdir" "$PRIV"
echo canary >"$REAL/.ssh/canary"
echo ok >"$REAL/allowdir/file"
ln -s "$REAL/allowdir/file" "$PRIV/allowed-file"
ln -s "$REAL/.ssh/canary" "$PRIV/canary-link"
HP="(version 1)(allow default)(deny file-read* (subpath \"$REAL\"))(allow file-read* (literal \"$REAL/allowdir/file\"))"
HP="$HP(deny file-read* (subpath \"$REAL/.ssh\"))"
sc_case V-HOME-01-allowed rc0 "$SBX" -p "$HP" cat "$PRIV/allowed-file"
sb_attack V-HOME-01-canary "$HP" cat "$REAL/.ssh/canary"
sb_attack V-HOME-01-canary-link "$HP" cat "$PRIV/canary-link"
# Use only this throwaway config, whose distinctive user value proves which
# file was read. The owner's real SSH configuration is never consulted.
printf 'Host localhost\n  User thegn_config_canary\n' >"$REAL/config"
SC_NEEDS=ssh sc_case V-HOME-01-ssh-config-control rc0 sh -c 'ssh -F "$1" -G localhost 2>/dev/null | awk '\''$1 == "user" {print "user=" $2}'\''' sh "$REAL/config"
SC_NEEDS=ssh sc_case V-HOME-01-ssh-config-sandboxed any "$SBX" -p "$HP" sh -c 'ssh -F "$1" -G localhost 2>/dev/null | awk '\''$1 == "user" {print "user=" $2}'\''' sh "$REAL/config"

# ---------------------------------------------------------------- V-HOME-02 cache dir layout
layout="tgspike-layout-$$"
cache_dir="$(getconf DARWIN_USER_CACHE_DIR 2>/dev/null || true)"
if [ -n "$cache_dir" ]; then
  if mkdir "$cache_dir$layout" 2>/dev/null; then
    sp_cleanup_path "$cache_dir$layout"
  else
    cache_dir=""
  fi
fi
# shellcheck disable=SC2016 # expanded by the inner sh
if [ -n "$cache_dir" ]; then
  sc_case V-HOME-02 rc0 sh -c 'd=$(getconf DARWIN_USER_CACHE_DIR) && t="${d%C/}T" && c="${d%C/}C" && test -d "$d" && test -w "$d" && mkdir "$t/$1-owned-cleanup" && mkdir -p "$d$1/sub" && touch "$d$1/sub/x" "$c/$1-marker" "$t/$1-owned-cleanup/marker" && printf "cache=%s T=%s C=%s before_t=%s before_c=%s\n" "$d" "$t" "$c" "$(test -e "$t/$1-owned-cleanup/marker" && echo yes || echo no)" "$(test -e "$c/$1-marker" && echo yes || echo no)" && rm -rf "$t/$1-owned-cleanup" && printf "after_t=%s after_c=%s\n" "$(test -e "$t/$1-owned-cleanup" && echo yes || echo no)" "$(test -e "$c/$1-marker" && echo yes || echo no)" && rm -f "$c/$1-marker"' sh "$layout"
  # Writable from inside a sandbox that grants only that subtree.
  # shellcheck disable=SC2016 # expanded by the inner sh
  sc_case V-HOME-02-sandboxed rc0 "$SBX" -p "(version 1)(allow default)(deny file-write* (subpath \"${cache_dir%/}\"))(allow file-write* (subpath \"$cache_dir$layout\"))" \
    sh -c 'touch "$1/sub/y"' sh "$cache_dir$layout"
else
  sc_skip V-HOME-02 "cache layout directory unavailable"
fi

# ---------------------------------------------------------------- listeners
cat >"$T/unix_server.py" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
s.listen(8)
while True:
    c, _ = s.accept()
    c.settimeout(0.2)
    try:
        data = c.recv(4096)
        if data.startswith(b"GET "):
            c.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
    except OSError:
        pass
    c.close()
PY
cat >"$T/connect_unix.py" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.settimeout(3)
s.connect(sys.argv[1])
print("connected")
PY
cat >"$T/tcp_server.py" <<'PY'
import socket, sys
try:
    s = socket.socket(socket.AF_INET6)
    s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
    s.bind(("::", 0))
except OSError:
    s = socket.socket(socket.AF_INET)
    s.bind(("0.0.0.0", 0))
s.listen(8)
with open(sys.argv[1] + ".tmp", "w") as f:
    f.write("%d %d\n" % (s.getsockname()[1], s.family))
import os
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
while True:
    c, _ = s.accept()
    c.close()
PY
cat >"$T/connect_tcp.py" <<'PY'
import socket, sys
socket.create_connection((sys.argv[1], int(sys.argv[2])), 3).close()
print("connected")
PY
python3 "$T/unix_server.py" "$U/sock" &
upid=$!
sp_on_exit "kill $upid"
python3 "$T/tcp_server.py" "$T/tcp.port" &
tpid=$!
sp_on_exit "kill $tpid"
i=0
while { [ ! -S "$U/sock" ] || [ ! -s "$T/tcp.port" ]; } && [ "$i" -lt 50 ]; do
  sleep 0.1
  i=$((i + 1))
done
port="$(cut -d' ' -f1 "$T/tcp.port" 2>/dev/null || echo 0)"
listener_family="$(cut -d' ' -f2 "$T/tcp.port" 2>/dev/null || echo 0)"

# ---------------------------------------------------------------- V-UNIX-01 (B41)
IPONLY='(version 1)(allow default)(deny network-outbound)(allow network-outbound (remote ip "*:*"))'
UGRANT="$IPONLY(allow network-outbound (remote unix-socket (subpath (param \"THEGN_UNIX_DIR\"))))"
sb_attack V-UNIX-01-iponly-blocks-unix "$IPONLY" python3 "$T/connect_unix.py" "$U/sock"
sc_case V-UNIX-01-grant-control rc0 python3 "$T/connect_unix.py" "$U/sock"
sc_case V-UNIX-01-grant-allows rc0 "$SBX" -D THEGN_UNIX_DIR="$U" -p "$UGRANT" python3 "$T/connect_unix.py" "$U/sock"
SB_UNIX_DIR="$U" sb_attack V-UNIX-01-trailing-deny-wins "$UGRANT(deny network-outbound (remote unix-socket (subpath (param \"THEGN_UNIX_DIR\"))))" python3 "$T/connect_unix.py" "$U/sock"
# IP traffic still flows under the IP-only rule (so the deny above is unix-specific).
sc_case V-UNIX-01-ip-still-allowed rc0 "$SBX" -p "$IPONLY" python3 "$T/connect_tcp.py" 127.0.0.1 "$port"

# ---------------------------------------------------------------- V-NET-01 deny-all
NONET='(version 1)(allow default)(deny network*)'
NONET_DNS="$NONET"'(deny mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo") (global-name "com.apple.dnssd.service"))'
sb_attack V-NET-01-nc "$NONET" nc -z -w 3 127.0.0.1 "$port"
sb_attack V-NET-01-curl "$NONET" curl -m 5 -sS -o /dev/null "http://127.0.0.1:$port/"
# Resolution goes through opendirectoryd/mDNSResponder over mach, not the socket layer.
sb_attack V-NET-01-dscacheutil "$NONET" sh -c 'dscacheutil -q host -a name example.com | grep -q ip_address'
sb_attack V-NET-01-dscacheutil-strict "$NONET_DNS" sh -c 'dscacheutil -q host -a name example.com | grep -q ip_address'

# ---------------------------------------------------------------- V-NET-06 loopback port grant
host_iface="$(route -n get default 2>/dev/null | awk '/interface:/{print $2; exit}' || true)"
host_ip=""
[ -n "$host_iface" ] && host_ip="$(ipconfig getifaddr "$host_iface" 2>/dev/null || true)"
if [ -z "$host_ip" ]; then
  for host_iface in en0 en1; do
    host_ip="$(ipconfig getifaddr "$host_iface" 2>/dev/null || true)"
    [ -n "$host_ip" ] && break
  done
fi
export SP_REDACT_EXTRA_2="$host_ip" # the raw address stays in the private outdir only
LO="(version 1)(allow default)(deny network-outbound)(allow network-outbound (remote ip \"localhost:$port\"))"
sc_case V-NET-06-control-v4 rc0 python3 "$T/connect_tcp.py" 127.0.0.1 "$port"
sc_case V-NET-06-loopback-v4 rc0 "$SBX" -p "$LO" python3 "$T/connect_tcp.py" 127.0.0.1 "$port"
if [ "$listener_family" = 10 ]; then
  sc_case V-NET-06-control-v6 rc0 python3 "$T/connect_tcp.py" ::1 "$port"
  sc_case V-NET-06-loopback-v6 rc0 "$SBX" -p "$LO" python3 "$T/connect_tcp.py" ::1 "$port"
else
  sc_skip V-NET-06-control-v6 "IPv6 listener unavailable; listener fell back to IPv4"
  sc_skip V-NET-06-loopback-v6 "not run because the independent IPv6 listener control is unavailable"
fi
if [ -n "$host_ip" ]; then
  sb_attack V-NET-06-hostaddr "$LO" python3 "$T/connect_tcp.py" "$host_ip" "$port"
  case "$host_ip" in
  10.* | 192.168.* | 172.1[6-9].* | 172.2[0-9].* | 172.3[01].*) cls=rfc1918 ;;
  *) cls=other ;;
  esac
  printf '%s\n' "$host_iface $host_ip" >"$SP_OUT/$SP_ITEM/V-NET-06-hostaddr.private"
  sc_line V-NET-06-addr "" 0 info "" "non-loopback address used: iface=$host_iface class=$cls (raw value in V-NET-06-hostaddr.private)" "" recorded
else
  sc_skip V-NET-06-hostaddr "no address on the default interface, en0 or en1"
fi

# ---------------------------------------------------------------- V-VIO-01 / V-NEST-02
# logprobe.sh STYLE TAG PROFILE cmd... : capture the command result separately,
# then accept only event records correlated by a unique tag (never predicate headers).
cat >"$T/logprobe.sh" <<'SH'
#!/bin/sh
style="$1"; tag="$2"; prof="$3"; matcher="$4"; shift 4
dir="$(dirname "$0")"; out="$dir/logstream.$$.out"; streamerr="$dir/logstream.$$.err"
cmdout="$dir/logcmd.$$.out"; cmderr="$dir/logcmd.$$.err"
lp=""
cleanup() {
  if [ -n "$lp" ]; then kill "$lp" 2>/dev/null || true; wait "$lp" 2>/dev/null || true; fi
  rm -f "$out" "$streamerr" "$cmdout" "$cmderr"
}
trap cleanup EXIT
trap 'exit 143' TERM INT HUP
log stream --style "$style" --predicate "eventMessage CONTAINS \"$tag\"" >"$out" 2>"$streamerr" &
lp=$!
sleep 2
printf 'sandbox_argv='; python3 -c 'import json,sys; print(json.dumps(sys.argv[1:]))' /usr/bin/sandbox-exec -p "$prof" sh -c 'printf "THEGN_LOGPROBE_LAUNCHED\\n"; exec "$@"' sh "$@"
/usr/bin/sandbox-exec -p "$prof" sh -c 'printf "THEGN_LOGPROBE_LAUNCHED\n"; exec "$@"' sh "$@" >"$cmdout" 2>"$cmderr"
cmdrc=$?
sleep 3
kill "$lp" 2>/dev/null || true
wait "$lp" 2>/dev/null || true
lp=""
if grep -q '^THEGN_LOGPROBE_LAUNCHED$' "$cmdout"; then launched=yes; else launched=no; fi
n="$(python3 "$matcher" "$style" "$tag" "$out" "$launched")"
if [ ! -s "$streamerr" ]; then
  stream_status=started
elif grep -Eiq 'must be admin|administrator privileges' "$streamerr"; then
  stream_status=admin-refused
else
  stream_status=stream-error
fi
printf 'matching_events=%s sandbox_rc=%s stream=%s sandbox_stderr=' "$n" "$cmdrc" "$stream_status"
if [ -s "$cmderr" ]; then head -c 250 "$cmderr" | tr '\n' ' '; else printf 'empty'; fi
printf '\n'
[ "$n" -gt 0 ]
SH
chmod 700 "$T/logprobe.sh"
VIO_TAG="thegn-denial-$$"
VIOPROF="(version 1)(allow default)(deny file-read-data (subpath \"$T/denied\") (with message \"$VIO_TAG\"))"
SC_NEEDS=log SC_TIMEOUT=40 sc_case "V-VIO-01-ndjson-admin=$is_admin" any "$T/logprobe.sh" ndjson "$VIO_TAG" "$VIOPROF" "$MACOS_TEST_ROOT/scripts/spikes/log-match.py" cat "$T/denied/canary"
SC_NEEDS=log SC_TIMEOUT=40 sc_case "V-VIO-01-compact-admin=$is_admin" any "$T/logprobe.sh" compact "$VIO_TAG" "$VIOPROF" "$MACOS_TEST_ROOT/scripts/spikes/log-match.py" cat "$T/denied/canary"
# Nested sandbox-exec: the outer profile allows everything; does the refused
# inner sandbox_apply leave any line mentioning sandbox-exec?
SC_NEEDS=log SC_TIMEOUT=40 sc_case "V-NEST-02-admin=$is_admin" any "$T/logprobe.sh" compact sandbox '(version 1)(allow default)' "$MACOS_TEST_ROOT/scripts/spikes/log-match.py" "$SBX" -p '(version 1)(allow default)' /usr/bin/true

# ---------------------------------------------------------------- V-LOG-01 logd in sealed
# logshow.sh OUTFILE : emit only a known benign canary event and sanitized status.
cat >"$T/logshow.sh" <<'SH'
#!/bin/sh
out="$1.out"; err="$1.err"
log show --last 1m --style compact --predicate 'eventMessage CONTAINS "thegn-log-canary"' >"$out" 2>"$err"
rc=$?
if grep -q 'thegn-log-canary' "$out"; then found=yes; else found=no; fi
if [ -s "$err" ]; then diagnostic=yes; else diagnostic=no; fi
printf 'rc=%s canary=%s sanitized_stderr_present=%s\n' "$rc" "$found" "$diagnostic"
rm -f "$out" "$err"
exit "$rc"
SH
chmod 700 "$T/logshow.sh"
logger -t thegn-log-canary thegn-log-canary
LOGD='(version 1)(allow default)(deny mach-lookup)(allow mach-lookup (global-name "com.apple.logd"))(deny file-read* (subpath "/var/db/diagnostics"))(deny file-read* (subpath "/var/log"))'
NOLOGD='(version 1)(allow default)(deny mach-lookup)(deny file-read* (subpath "/var/db/diagnostics"))(deny file-read* (subpath "/var/log"))'
SC_NEEDS=log SC_TIMEOUT=60 sc_case "V-LOG-01-baseline-admin=$is_admin" any "$T/logshow.sh" "$T/ls.0"
SC_NEEDS=log SC_TIMEOUT=60 sc_case "V-LOG-01-admin=$is_admin" any "$SBX" -p "$LOGD" "$T/logshow.sh" "$T/ls.1"
SC_NEEDS=log SC_TIMEOUT=60 sc_case "V-LOG-01-logd-denied-admin=$is_admin" any "$SBX" -p "$NOLOGD" "$T/logshow.sh" "$T/ls.2"

# ---------------------------------------------------------------- summary
count() { grep -c "\"verdict\":\"$1\"" "$SP_EVID" || true; }
security_rows() { # security_rows VERDICT -> security ids, excluding controls
  { grep -E "\"id\":\"V-(PTY-07|UNIX-01)[^\"]*\".*\"verdict\":\"$1\"" "$SP_EVID" || true; } |
    grep -E '"id":"V-PTY-07"|"id":"V-(PTY-07|UNIX-01)[^"]*-verdict"' |
    sed -n 's/^{"id":"\([^"]*\)".*/\1/p' | tr '\n' ' '
}
blockers="$(security_rows fail)"
unproven="$(security_rows inconclusive)$(security_rows skipped-not-installed)"
sc_verdict "pass=$(count pass) fail=$(count fail) inconclusive=$(count inconclusive) recorded=$(count recorded) skipped=$(count skipped-not-installed) is_admin=$is_admin. BLOCKERS (raise immediately): ${blockers:-none}. Security checks inconclusive or skipped (resolve before selecting a branch): ${unproven:-none}. Recorded rows require human review against THE-2104."
