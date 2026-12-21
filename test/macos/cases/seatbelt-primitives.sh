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
SC_NEEDS=csrutil sc_case V-SB-01-sip any csrutil status

is_admin=no
case " $(id -Gn) " in *" admin "*) is_admin=yes ;; esac
sc_line _env "" 0 info "" "is_admin=$is_admin macos=$SC_MACOS arch=$SC_ARCH" "" recorded

T="$(mktemp -d "${TMPDIR:-/tmp}/tgspike-sb.XXXXXX")"
T="$(cd "$T" && pwd -P)" # canonical: SBPL matches the resolved path
sp_on_exit "rm -rf '$T'"
U="/tmp/tgspike-u-$$" # short: AF_UNIX sun_path is 104 bytes on macOS
mkdir -m 700 "$U"
U="$(cd "$U" && pwd -P)" # /tmp is a symlink to /private/tmp
sp_on_exit "rm -rf '$U'"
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
    SC_NEEDS="$1" sc_case "$id" rcnz "$SBX" -D THEGN_TTY="$SB_TTY" -p "$prof" "$@"
  else
    SC_NEEDS="$1" sc_case "$id" rcnz "$SBX" -p "$prof" "$@"
  fi
  s=$SC_LAST_RC
  sc_line "$id-verdict" "" 0 decision "" "control_rc=$c sandbox_rc=$s" "" "$(macos_sb_control_verdict "$c" "$s")"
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
  sc_case V-SB-05-homebrew rc0 "$SBX" -p "$MAPOK" "$brew_bin" --version
else
  sc_skip V-SB-05-homebrew "no Homebrew jq/git/wget/python3 found"
fi
nix_bin=""
for b in /run/current-system/sw/bin/bash "$HOME/.nix-profile/bin/bash" /nix/var/nix/profiles/default/bin/nix; do
  [ -x "$b" ] && nix_bin="$b" && break
done
if [ -n "$nix_bin" ]; then
  sc_case V-SB-05-nix rc0 "$SBX" -p "$MAPOK" "$nix_bin" --version
else
  sc_skip V-SB-05-nix "no nix-store binary found"
fi
# Expected to fail: shows the op is enforced, i.e. "keep it if dylibs fail without it".
sc_case V-SB-05-none any "$SBX" -p "$MAPNONE" /bin/ls -d /

# ---------------------------------------------------------------- V-SB-07 preference-domain
defaults write thegn.test.secret k v
sp_on_exit "defaults delete thegn.test.secret"
DENYDOM='(version 1)(allow default)(deny user-preference-read (preference-domain "thegn.test.secret"))'
SEALEDPREF='(version 1)(allow default)(deny user-preference-read)(allow user-preference-read (preference-domain "kCFPreferencesAnyApplication"))'
NOPREF='(version 1)(allow default)(deny user-preference-read)'
sb_attack V-SB-07-filter "$DENYDOM" defaults read thegn.test.secret k
sb_attack V-SB-07-sealed "$SEALEDPREF" defaults read thegn.test.secret k
sc_case V-SB-07-global rc0 "$SBX" -p "$SEALEDPREF" sh -c 'defaults read -g >/dev/null'
# The fail branch's breakage: deny user-preference-read entirely.
sc_case V-SB-07-deny-all-global any "$SBX" -p "$NOPREF" sh -c 'defaults read -g >/dev/null'

# ---------------------------------------------------------------- V-PTY (need a tty)
PTY_BASE='(version 1)(allow default)(deny file-read* file-write* file-ioctl (regex #"^/dev/ttys[0-9]+$"))(allow file-read* file-write* file-ioctl (literal (param "THEGN_TTY")))'
PTY_FULL="$PTY_BASE"'(allow pseudo-tty)(allow file-read* file-write* file-ioctl (literal "/dev/ptmx"))(allow file-read* file-write* file-ioctl (require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty")))'
tty_path="$(tty 2>/dev/null || true)"
case "$tty_path" in
/dev/ttys*)
  # shellcheck disable=SC2016 # expanded by the inner sh
  sc_case V-PTY-01 rc0 env THEGN_TTY="$tty_path" "$SBX" -D THEGN_TTY="$tty_path" -p "$PTY_BASE" \
    sh -c ': < "$THEGN_TTY" && stty -a < "$THEGN_TTY" >/dev/null && stty size < "$THEGN_TTY" && printf "" > "$THEGN_TTY"'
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
mkdir -p "$pd"
echo p >"$pd/f"
sp_on_exit "rm -rf '$pd'"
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

# ---------------------------------------------------------------- V-HOME-01 symlinked private HOME
REAL="$T/realhome"
PRIV="$T/privhome"
mkdir -p "$REAL/.ssh" "$REAL/allowdir" "$PRIV"
echo canary >"$REAL/.ssh/canary"
echo ok >"$REAL/allowdir/file"
ln -s "$REAL/allowdir/file" "$PRIV/allowed-file"
ln -s "$REAL/.ssh/canary" "$PRIV/canary-link"
HP="(version 1)(allow default)(deny file-read* (subpath \"$REAL\"))(allow file-read* (literal \"$REAL/allowdir/file\"))"
if [ -d "$HOME/.ssh" ]; then
  HP="$HP(deny file-read* (subpath \"$HOME/.ssh\"))"
fi
sc_case V-HOME-01-allowed rc0 "$SBX" -p "$HP" cat "$PRIV/allowed-file"
sb_attack V-HOME-01-canary "$HP" cat "$REAL/.ssh/canary"
sb_attack V-HOME-01-canary-link "$HP" cat "$PRIV/canary-link"
if [ -d "$HOME/.ssh" ]; then
  # Listing goes to /dev/null: only the rc is evidence, never the file names.
  # shellcheck disable=SC2016 # expanded by the inner sh
  sb_attack V-HOME-01-real-ssh "$HP" sh -c 'ls -A "$HOME/.ssh" >/dev/null'
else
  sc_skip V-HOME-01-real-ssh "no ~/.ssh on this host"
fi
# ssh resolves ~ from the passwd entry, not $HOME: report how many default
# identity paths point into the private HOME, and the rc, not the config.
# shellcheck disable=SC2016 # expanded by the inner sh
SC_NEEDS=ssh sc_case V-HOME-01-ssh-G any env HOME="$PRIV" PRIV="$PRIV" "$SBX" -p "$HP" sh -c \
  'out=$(ssh -G localhost 2>&1); rc=$?; printf "%s\n" "$out" | awk -v p="$PRIV" '\''/^identityfile /{n++; if (index($2, p) == 1) h++} END {print "identityfiles=" n+0 " under_private_home=" h+0}'\''; exit $rc'

# ---------------------------------------------------------------- V-HOME-02 cache dir layout
layout="tgspike-layout-$$"
cache_dir="$(getconf DARWIN_USER_CACHE_DIR 2>/dev/null || true)"
if [ -n "$cache_dir" ]; then
  sp_on_exit "rm -rf '$cache_dir$layout'"
fi
# shellcheck disable=SC2016 # expanded by the inner sh
sc_case V-HOME-02 rc0 sh -c 'd=$(getconf DARWIN_USER_CACHE_DIR) && test -d "$d" && test -w "$d" && mkdir -p "$d$1/sub" && touch "$d$1/sub/x" && printf "%s\n" "$d" && ls -d "${d%C/}T" "${d%C/}C"' sh "$layout"
# Writable from inside a sandbox that grants only that subtree.
if [ -n "$cache_dir" ]; then
  # shellcheck disable=SC2016 # expanded by the inner sh
  sc_case V-HOME-02-sandboxed rc0 "$SBX" -p "(version 1)(allow default)(deny file-write* (subpath \"${cache_dir%/}\"))(allow file-write* (subpath \"$cache_dir$layout\"))" \
    sh -c 'touch "$1/sub/y"' sh "$cache_dir$layout"
fi

# ---------------------------------------------------------------- listeners
cat >"$T/unix_server.py" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
s.listen(8)
while True:
    c, _ = s.accept()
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

# ---------------------------------------------------------------- V-UNIX-01 (B41)
IPONLY='(version 1)(allow default)(deny network-outbound)(allow network-outbound (remote ip "*:*"))'
UGRANT="$IPONLY(allow network-outbound (remote unix-socket (subpath \"$U\")))"
sb_attack V-UNIX-01-iponly-blocks-unix "$IPONLY" python3 "$T/connect_unix.py" "$U/sock"
sc_case V-UNIX-01-grant-allows rc0 "$SBX" -p "$UGRANT" python3 "$T/connect_unix.py" "$U/sock"
sc_case V-UNIX-01-trailing-deny-wins rcnz "$SBX" -p "$UGRANT(deny network-outbound (remote unix-socket (subpath \"$U\")))" python3 "$T/connect_unix.py" "$U/sock"
# IP traffic still flows under the IP-only rule (so the deny above is unix-specific).
sc_case V-UNIX-01-ip-still-allowed rc0 "$SBX" -p "$IPONLY" python3 "$T/connect_tcp.py" 127.0.0.1 "$port"

# ---------------------------------------------------------------- V-NET-01 deny-all
NONET='(version 1)(allow default)(deny network*)'
NONET_DNS="$NONET"'(deny mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo") (global-name "com.apple.dnssd.service"))'
sb_attack V-NET-01-nc "$NONET" nc -z -w 3 1.1.1.1 443
sb_attack V-NET-01-curl "$NONET" curl -m 5 -sS -o /dev/null https://1.1.1.1
# Resolution goes through opendirectoryd/mDNSResponder over mach, not the socket layer.
sb_attack V-NET-01-dscacheutil "$NONET" sh -c 'dscacheutil -q host -a name example.com | grep -q ip_address'
sb_attack V-NET-01-dscacheutil-strict "$NONET_DNS" sh -c 'dscacheutil -q host -a name example.com | grep -q ip_address'

# ---------------------------------------------------------------- V-NET-06 loopback port grant
host_iface="$(route -n get default 2>/dev/null | awk '/interface:/{print $2; exit}')"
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
sc_case V-NET-06-loopback-v4 rc0 "$SBX" -p "$LO" python3 "$T/connect_tcp.py" 127.0.0.1 "$port"
sc_case V-NET-06-loopback-v6 any "$SBX" -p "$LO" python3 "$T/connect_tcp.py" ::1 "$port"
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
# logprobe.sh STYLE PREDICATE GREP_PATTERN PROFILE cmd... : stream the unified
# log while the sandboxed command runs; print the matching line count, the
# first three matches, and on zero matches the head of the stream output (this
# is where "Must be admin" appears for a non-admin user).
cat >"$T/logprobe.sh" <<'SH'
#!/bin/sh
style="$1"; pred="$2"; pat="$3"; prof="$4"; shift 4
out="$(mktemp)"
log stream --style "$style" --predicate "$pred" >"$out" 2>&1 &
lp=$!
sleep 2
/usr/bin/sandbox-exec -p "$prof" "$@" >/dev/null 2>&1
sleep 3
kill "$lp" 2>/dev/null
wait "$lp" 2>/dev/null
n="$(grep -c -- "$pat" "$out")"
echo "matching_lines=$n"
if [ "$n" -gt 0 ]; then grep -- "$pat" "$out" | head -n 3; else head -n 2 "$out"; fi
rm -f "$out"
[ "$n" -gt 0 ]
SH
chmod 700 "$T/logprobe.sh"
VIOPROF="(version 1)(allow default)(deny file-read-data (subpath \"$T/denied\") (with message \"tag~X\"))"
SC_NEEDS=log SC_TIMEOUT=40 sc_case "V-VIO-01-ndjson-admin=$is_admin" any "$T/logprobe.sh" ndjson 'eventMessage ENDSWITH "~X"' 'tag~X' "$VIOPROF" cat "$T/denied/canary"
SC_NEEDS=log SC_TIMEOUT=40 sc_case "V-VIO-01-ndjson-contains-admin=$is_admin" any "$T/logprobe.sh" ndjson 'eventMessage CONTAINS "tag~X"' 'tag~X' "$VIOPROF" cat "$T/denied/canary"
SC_NEEDS=log SC_TIMEOUT=40 sc_case "V-VIO-01-compact-admin=$is_admin" any "$T/logprobe.sh" compact 'eventMessage ENDSWITH "~X"' 'tag~X' "$VIOPROF" cat "$T/denied/canary"
# Nested sandbox-exec: the outer profile allows everything; does the refused
# inner sandbox_apply leave any line mentioning sandbox-exec?
SC_NEEDS=log SC_TIMEOUT=40 sc_case "V-NEST-02-admin=$is_admin" any "$T/logprobe.sh" compact 'eventMessage CONTAINS[c] "sandbox"' 'sandbox-exec' '(version 1)(allow default)' "$SBX" -p '(version 1)(allow default)' /usr/bin/true

# ---------------------------------------------------------------- V-LOG-01 logd in sealed
# logshow.sh OUTFILE : run `log show`, print rc and a line count, never the content.
cat >"$T/logshow.sh" <<'SH'
#!/bin/sh
log show --last 1m --style compact >"$1" 2>&1
rc=$?
echo "rc=$rc lines=$(wc -l <"$1" | tr -d ' ')"
[ "$rc" -eq 0 ] || tail -n 1 "$1" | cut -c1-200
rm -f "$1"
exit "$rc"
SH
chmod 700 "$T/logshow.sh"
LOGD='(version 1)(allow default)(deny mach-lookup)(allow mach-lookup (global-name "com.apple.logd"))'
NOLOGD='(version 1)(allow default)(deny mach-lookup (global-name "com.apple.logd"))'
SC_NEEDS=log SC_TIMEOUT=60 sc_case "V-LOG-01-baseline-admin=$is_admin" any "$T/logshow.sh" "$T/ls.0"
SC_NEEDS=log SC_TIMEOUT=60 sc_case "V-LOG-01-admin=$is_admin" any "$SBX" -p "$LOGD" "$T/logshow.sh" "$T/ls.1"
SC_NEEDS=log SC_TIMEOUT=60 sc_case "V-LOG-01-logd-denied-admin=$is_admin" any "$SBX" -p "$NOLOGD" "$T/logshow.sh" "$T/ls.2"

# ---------------------------------------------------------------- summary
count() { grep -c "\"verdict\":\"$1\"" "$SP_EVID" || true; }
security_rows() { # security_rows VERDICT -> V-PTY-07*/V-UNIX-01* ids (not controls) with that verdict
  { grep -E "\"id\":\"V-(PTY-07|UNIX-01)[^\"]*\".*\"verdict\":\"$1\"" "$SP_EVID" || true; } |
    { grep -v '^{"id":"[^"]*-control"' || true; } |
    sed -n 's/^{"id":"\([^"]*\)".*/\1/p' | tr '\n' ' '
}
blockers="$(security_rows fail)"
unproven="$(security_rows inconclusive)"
sc_verdict "pass=$(count pass) fail=$(count fail) inconclusive=$(count inconclusive) recorded=$(count recorded) skipped=$(count skipped-not-installed) is_admin=$is_admin. BLOCKERS (raise to the lead now): ${blockers:-none}. Security rows not proven (fix the control and re-run): ${unproven:-none}. Rows with verdict recorded need a human read against the THE-2104 table; then fill the decision record."
