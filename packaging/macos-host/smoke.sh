#!/usr/bin/env bash
# Smoke the Mac host recipe on the Mac that runs it (after install.sh).
#
#   smoke.sh [--restart-check]
#
# Checks, in order: the launchd agent is loaded, enabled, set to start at login
# and kept alive; `thegn serve` is running and listens only on loopback or the
# tailnet; the readiness probe answers 200; the sealed store unlocks with the
# key from the login Keychain. --restart-check also kills the server and waits
# for launchd to bring it back ready (a short outage, so it is opt-in).
# It warns, without failing, when the Mac may go to sleep while idle.
#
# THEGN_SMOKE_READY_PATH overrides the probe path (default /ready, served by the
# host-neutral server core). Run it again after a reboot and login to confirm
# the agent came back on its own.
set -euo pipefail

label="com.github.blakeashleyjr.thegn-serve"
keychain_service="thegn-seal"
ready_path="${THEGN_SMOKE_READY_PATH:-/ready}"
restart_check=false
for arg in "$@"; do
  case "$arg" in
  --restart-check) restart_check=true ;;
  -h | --help)
    sed -n '2,16p' "$0"; exit 0
    ;;
  *)
    echo "smoke.sh: unknown option $arg" >&2; exit 2
    ;;
  esac
done

fail() {
  echo "FAIL: $*" >&2; exit 1
}
pass() { echo "ok: $*"; }

[ "$(uname -s)" = Darwin ] || fail "run this on the Mac that hosts the agent"
uid="$(id -u)"
domain="gui/$uid"
plist="$HOME/Library/LaunchAgents/$label.plist"
[ -f "$plist" ] || fail "$plist is missing; run install.sh"
plutil -lint "$plist" >/dev/null || fail "$plist does not lint"

plist_value() { /usr/libexec/PlistBuddy -c "Print :$1" "$plist" 2>/dev/null; }
[ "$(plist_value RunAtLoad)" = true ] || fail "RunAtLoad is not true: the agent would not start at login"
[ "$(plist_value KeepAlive)" = true ] || fail "KeepAlive is not true: launchd would not restart the server"
binary="$(plist_value ProgramArguments:0)"
bind="$(plist_value ProgramArguments:4)"
state_dir="$(plist_value EnvironmentVariables:XDG_STATE_HOME)"
config_dir="$(plist_value EnvironmentVariables:THEGN_CONFIG_DIR)"
app_dir="$(plist_value EnvironmentVariables:THEGN_DIR)"
runtime_dir="$(plist_value EnvironmentVariables:XDG_RUNTIME_DIR)"
log_dir="$(dirname "$(plist_value StandardErrorPath)")"
pass "plist starts at login and keeps the server alive"

if launchctl print-disabled "$domain" 2>/dev/null | grep -Eq "\"$label\" => (true|disabled)"; then
  fail "$label is disabled in $domain; run: launchctl enable $domain/$label"
fi
launchctl print "$domain/$label" >/dev/null 2>&1 || fail "$label is not loaded in $domain; run install.sh"
pass "agent is loaded and enabled in $domain"

server_pid() {
  launchctl print "$domain/$label" 2>/dev/null | awk '/^[[:space:]]*pid = /{print $3; exit}'
}

host="${bind%:*}"
host="${host#[}"
host="${host%]}"
port="${bind##*:}"
case "$host" in *:*) url_host="[$host]" ;; *) url_host="$host" ;; esac
probe_url="http://$url_host:$port$ready_path"

wait_ready() {
  local status=""
  for _ in $(seq 1 60); do
    status="$(curl -s -o /dev/null -w '%{http_code}' --max-time 2 "$probe_url" || true)"
    [ "$status" = 200 ] && return 0
    [ "$status" = 404 ] && break
    sleep 1
  done
  if [ "$status" = 404 ] && [ "$ready_path" = /ready ]; then
    fail "$probe_url answered 404: this thegn has no /ready yet (it comes with the host-neutral server core); upgrade thegn, or set THEGN_SMOKE_READY_PATH=/health for liveness only"
  fi
  tail -n 40 "$log_dir/serve.err.log" >&2 2>/dev/null || true
  fail "$probe_url did not answer 200 (last status: ${status:-none})"
}

pid="$(server_pid)"
[ -n "$pid" ] || fail "launchd reports no running pid for $label; see $log_dir/serve.err.log"
wait_ready
pass "thegn serve (pid $pid) answers 200 on $probe_url"

listeners="$(lsof -nP -a -p "$pid" -iTCP -sTCP:LISTEN -Fn 2>/dev/null | sed -n 's/^n//p')"
[ -n "$listeners" ] || fail "pid $pid has no TCP listener"
while IFS= read -r listener; do
  address="${listener%:*}"
  address="${address#[}"
  address="${address%]}"
  case "$address" in
  127.* | ::1 | localhost | 100.* | fd7a:115c:a1e0:*) ;;
  *) fail "pid $pid listens on $listener, outside loopback and the tailnet" ;;
  esac
  if [ "${address%%.*}" = 100 ]; then
    second="$(echo "$address" | cut -d. -f2)"
    { [ "$second" -ge 64 ] && [ "$second" -le 127 ]; } || fail "pid $pid listens on $listener, outside 100.64.0.0/10"
  fi
done <<<"$listeners"
pass "every TCP listener is on loopback or the tailnet: $(echo "$listeners" | tr '\n' ' ')"

account="$(sed -n 's/^key_source = "keychain:\(.*\)"$/\1/p' "$config_dir/config.toml" | head -n 1)"
[ -n "$account" ] || fail "$config_dir/config.toml does not set key_source = \"keychain:ACCOUNT\""
security find-generic-password -s "$keychain_service" -a "$account" \
  "$HOME/Library/Keychains/login.keychain-db" >/dev/null 2>&1 ||
  fail "the login Keychain has no $keychain_service / $account item"
# `secret seal` reads the key through the same keychain: source as the agent and
# opens every existing sealed entry, so it fails if the Keychain key is
# unavailable, denied or not the key the store was sealed with.
HOME="$HOME" XDG_STATE_HOME="$state_dir" THEGN_CONFIG_DIR="$config_dir" THEGN_DIR="$app_dir" \
  XDG_RUNTIME_DIR="$runtime_dir" \
  "$binary" secret seal >/dev/null || fail "the sealed store did not unlock with the login Keychain key"
if grep -q "key source is unavailable\|sealing is unavailable" "$log_dir/serve.err.log" 2>/dev/null; then
  echo "warning: $log_dir/serve.err.log reports an unavailable seal key at some earlier start" >&2
fi
pass "sealed store unlocks with the login Keychain key ($keychain_service / $account)"

# 0 is never; `SleepDisabled 1` overrides the timer. A sleeping Mac serves nobody
# and suspends its jobs, but it is the owner's setting, so only warn.
sleep_min="$(pmset -g 2>/dev/null | awk '$1 == "SleepDisabled" && $2 == 1 { off = 1 } $1 == "sleep" { m = $2 } END { if (off) m = 0; print m }' || true)"
case "$sleep_min" in
0) pass "system sleep is disabled" ;;
'' | *[!0-9]*) echo "warning: could not read the system sleep setting from pmset -g" >&2 ;;
*) echo "warning: this Mac sleeps after $sleep_min idle minutes; run: sudo pmset -a sleep 0" >&2 ;;
esac

if [ "$restart_check" = true ]; then
  kill -TERM "$pid"
  for _ in $(seq 1 60); do
    new_pid="$(server_pid)"
    [ -n "$new_pid" ] && [ "$new_pid" != "$pid" ] && break
    sleep 1
  done
  [ -n "${new_pid:-}" ] && [ "$new_pid" != "$pid" ] || fail "launchd did not restart the server after SIGTERM"
  wait_ready
  pass "launchd restarted the server (pid $pid -> $new_pid) and it is ready again"
fi

echo "mac host smoke passed"
