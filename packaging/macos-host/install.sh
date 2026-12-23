#!/usr/bin/env bash
# Install, upgrade or remove `thegn serve` as a per-user launchd agent on a Mac.
#
#   install.sh [--binary PATH] [--bind HOST:PORT] [--keychain-account NAME] [--allow-tailnet-plaintext]
#   install.sh --upgrade [--binary PATH]
#   install.sh --uninstall
#
# See packaging/macos-host/README.md. The agent lives in the gui/<uid> domain so
# the login Keychain (which holds the seal key) is unlocked whenever it runs.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
label="com.github.blakeashleyjr.thegn-serve"
keychain_service="thegn-seal"
mode=install
binary=""
bind="127.0.0.1:5380"
account="${USER:-$(id -un)}"
tailnet_flag=()

while [ $# -gt 0 ]; do
  case "$1" in
    --binary) binary="$2"; shift 2 ;;
    --bind) bind="$2"; shift 2 ;;
    --keychain-account) account="$2"; shift 2 ;;
    --allow-tailnet-plaintext) tailnet_flag=(--allow-tailnet-plaintext); shift ;;
    --upgrade) mode=upgrade; shift ;;
    --uninstall) mode=uninstall; shift ;;
    -h|--help) sed -n '2,9p' "$0"; exit 0 ;;
    *) echo "install.sh: unknown option $1" >&2; exit 2 ;;
  esac
done

die() { echo "install.sh: $*" >&2; exit 1; }

[ "$(uname -s)" = Darwin ] || die "this recipe targets macOS (launchd + login Keychain)"
[ "$(id -u)" != 0 ] || die "run as the serving user, not root: the agent needs that user's login Keychain"
case "$account" in
  ''|*[!A-Za-z0-9._-]*) die "--keychain-account must match [A-Za-z0-9._-]+" ;;
esac

uid="$(id -u)"
domain="gui/$uid"
root="$HOME/.thegn-serve"
state_dir="$root/state"
config_dir="$root/config"
log_dir="$HOME/Library/Logs/thegn-serve"
plist="$HOME/Library/LaunchAgents/$label.plist"
login_keychain="$HOME/Library/Keychains/login.keychain-db"

if [ "$mode" = uninstall ]; then
  launchctl bootout "$domain/$label" 2>/dev/null || true
  rm -f -- "$plist"
  echo "removed $label; state in $root, logs in $log_dir and the Keychain item"
  echo "($keychain_service / $account) are kept. Delete them by hand if you no longer need them:"
  echo "  security delete-generic-password -s $keychain_service -a $account \"$login_keychain\""
  exit 0
fi

if [ -z "$binary" ]; then
  binary="$(command -v thegn || true)"
fi
[ -n "$binary" ] || die "no thegn on PATH; pass --binary /path/to/thegn"
case "$binary" in /*) ;; *) binary="$(cd "$(dirname "$binary")" && pwd)/$(basename "$binary")" ;; esac
[ -x "$binary" ] || die "$binary is not executable"
"$binary" --version >/dev/null || die "$binary --version failed"

mkdir -p "$state_dir" "$config_dir" "$log_dir" "$HOME/Library/LaunchAgents"
chmod 0700 "$root" "$state_dir" "$config_dir" "$log_dir"

have_key() {
  security find-generic-password -s "$keychain_service" -a "$account" "$login_keychain" >/dev/null 2>&1
}

if [ "$mode" = install ]; then
  if have_key; then
    echo "login Keychain already holds $keychain_service / $account; keeping it"
  else
    # The key reaches `security` on stdin only, never on a command line that
    # other local processes could read. -T trusts /usr/bin/security so the
    # headless agent can read the item without a Keychain prompt.
    key="$(openssl rand -hex 32)"
    printf 'add-generic-password -U -s %s -a %s -l "thegn seal key" -T /usr/bin/security -w %s "%s"\n' \
      "$keychain_service" "$account" "$key" "$login_keychain" | security -i >/dev/null
    unset key
    have_key || die "could not store the seal key in the login Keychain"
    echo "stored a new seal key in the login Keychain ($keychain_service / $account)"
  fi
  if [ ! -e "$config_dir/config.toml" ]; then
    (umask 077 && python3 "$here/render.py" config --keychain-account "$account" --bind "$bind" \
      >"$config_dir/config.toml")
    echo "wrote $config_dir/config.toml"
  elif ! grep -q "key_source = \"keychain:$account\"" "$config_dir/config.toml"; then
    echo "warning: $config_dir/config.toml exists and does not use keychain:$account; left unchanged" >&2
  fi
else
  have_key || die "no $keychain_service / $account item in the login Keychain; run install first"
  [ -e "$config_dir/config.toml" ] || die "no $config_dir/config.toml; run install first"
  if [ -e "$plist" ]; then
    # Keep the bind the agent already serves on unless --bind was given.
    current_bind="$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments:4' "$plist" 2>/dev/null || true)"
    if [ -n "$current_bind" ] && [ "$bind" = "127.0.0.1:5380" ]; then
      bind="$current_bind"
    fi
    if [ "$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments:5' "$plist" 2>/dev/null || true)" \
      = --unsafe-allow-plaintext-non-loopback ]; then
      tailnet_flag=(--allow-tailnet-plaintext)
    fi
  fi
fi

rendered="$(mktemp)"
trap 'rm -f -- "$rendered"' EXIT
python3 "$here/render.py" plist --binary "$binary" --home "$HOME" --bind "$bind" \
  --state-dir "$state_dir" --config-dir "$config_dir" --log-dir "$log_dir" \
  "${tailnet_flag[@]+"${tailnet_flag[@]}"}" >"$rendered"
plutil -lint "$rendered" >/dev/null
install -m 0644 "$rendered" "$plist"

# Re-bootstrap so launchd picks up a changed binary path, bind or environment.
# bootout waits for the running server to exit (SIGTERM, then ExitTimeOut).
launchctl bootout "$domain/$label" 2>/dev/null || true
launchctl enable "$domain/$label"
launchctl bootstrap "$domain" "$plist"
launchctl kickstart "$domain/$label" 2>/dev/null || true

echo "$mode complete: $label serving on $bind (logs: $log_dir)"
echo "verify with: bash $here/smoke.sh"
