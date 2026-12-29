#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
launcher="$repo/scripts/devel-launch.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

contains() {
  local haystack=$1 needle=$2
  [[ $haystack == *"$needle"* ]] || fail "expected '$needle'"
}

home="$(getent passwd "$(id -u)" 2>/dev/null | cut -d: -f6 || true)"
[[ -n $home ]] || home=$HOME
root="$home/.thegn-devel"

root_before=0
[[ -e $root ]] && root_before=1
before_entries=''
if [[ $root_before -eq 1 ]]; then
  before_entries="$(find "$root" -mindepth 1 -maxdepth 1 -printf '%P\n' | sort)"
fi

env_output="$(XDG_RUNTIME_DIR="$tmp/run0" WAYLAND_DISPLAY=wayland-9 DBUS_SESSION_BUS_ADDRESS='' \
  "$launcher" --print-env)"
contains "$env_output" "export WAYLAND_DISPLAY='$tmp/run0/wayland-9'"
contains "$env_output" "export XDG_RUNTIME_DIR='$tmp/run0'"
contains "$env_output" "export THEGN_BIN='$root/bin/thegn'"

scrub_output="$(THEGN_SESSION_ID=x THEGN_ROUTE_TOKEN=y "$launcher" --print-env)"
scrub_first_line="${scrub_output%%$'\n'*}"
contains "$scrub_first_line" 'unset THEGN_SESSION_ID'
contains "$scrub_first_line" 'THEGN_ROUTE_TOKEN'
[[ $(grep -c '^unset ' <<<"$scrub_output") -eq 1 ]] || fail 'expected one unset line'
[[ $scrub_output != *'THEGN_SESSION_ID=x'* ]] || fail 'session id leaked from --print-env'
[[ $scrub_output != *'THEGN_ROUTE_TOKEN=y'* ]] || fail 'route token leaked from --print-env'

if [[ $root_before -eq 1 ]]; then
  after_entries="$(find "$root" -mindepth 1 -maxdepth 1 -printf '%P\n' | sort)"
  [[ $before_entries == "$after_entries" ]] || fail "--print-env changed $root"
else
  [[ ! -e $root ]] || fail "--print-env created $root"
fi

absolute_output="$(XDG_RUNTIME_DIR="$tmp/run0" WAYLAND_DISPLAY=/x/w DBUS_SESSION_BUS_ADDRESS='' \
  "$launcher" --print-env)"
[[ $absolute_output != *"$tmp/run0/x/w"* ]] || fail "absolute WAYLAND_DISPLAY was rewritten"
[[ $absolute_output != *"export WAYLAND_DISPLAY="* ]] || fail "absolute WAYLAND_DISPLAY was unexpectedly emitted"

dbus_output="$(XDG_RUNTIME_DIR="$tmp/run0" WAYLAND_DISPLAY='' DBUS_SESSION_BUS_ADDRESS=unix:path=/already-set \
  "$launcher" --print-env)"
[[ $dbus_output != *"export DBUS_SESSION_BUS_ADDRESS="* ]] || fail "existing DBUS address was emitted"

desktop_output="$("$launcher" --desktop-entry 2>"$tmp/desktop.err")"
contains "$desktop_output" "Exec=$repo/scripts/devel-launch.sh --standalone"
contains "$desktop_output" 'Terminal=false'
contains "$desktop_output" 'StartupWMClass=thegn-dev'
[[ $desktop_output != *'~'* && $desktop_output != *'$'* ]] || fail 'desktop entry contains shell shorthand'
contains "$(<"$tmp/desktop.err")" '# save with: just devel-desktop > ~/.local/share/applications/thegn-dev.desktop'

mkdir -p "$tmp/home/.config/thegn-dev" "$tmp/bin" "$tmp/stub"
cat >"$tmp/stub/thegn" <<'EOF'
#!/bin/sh
env >"$STUB_OUT"
if [ -n "${COMMAND_OUT:-}" ]; then command -v thegn >"$COMMAND_OUT" || :; fi
EOF
chmod +x "$tmp/stub/thegn"
cat >"$tmp/bin/getent" <<'EOF'
#!/bin/sh
exit 1
EOF
chmod +x "$tmp/bin/getent"

dev_print_env="$(STUB_OUT="$tmp/print-env.stub.env" HOME="$tmp/home" PATH="$tmp/bin:$PATH" \
  THEGN_DEVEL_BIN="$tmp/stub/thegn" "$launcher" --print-env)"
# `thegn` on PATH stays stable (THE-4035): managed dev/debug entries are removed.
contains "$dev_print_env" "export PATH='$tmp/bin:$PATH'"
contains "$dev_print_env" "export XDG_STATE_HOME='$tmp/home/.thegn-devel/state'"
debug_print_env="$(HOME="$tmp/home" PATH="$tmp/bin:$PATH" "$launcher" --debug --print-env)"
contains "$debug_print_env" "export XDG_STATE_HOME='$tmp/home/.thegn-devel-debug/state'"
contains "$debug_print_env" "export THEGN_DIR='$tmp/home/.thegn-devel-debug/home'"

STUB_OUT="$tmp/stub.env" HOME="$tmp/home" PATH="$tmp/bin:$PATH" \
  THEGN_DEVEL_BIN="$tmp/stub/thegn" THEGN_SESSION_ID=x XDG_RUNTIME_DIR="$tmp/run0" \
  "$launcher"
if grep -q '^THEGN_SESSION_ID=' "$tmp/stub.env"; then
  fail 'launch leaked THEGN_SESSION_ID'
fi
stub_env="$(<"$tmp/stub.env")"
contains "$stub_env" "XDG_RUNTIME_DIR=$tmp/run0"
contains "$stub_env" 'THEGN_CHANNEL=dev'
grep -qxF "PATH=$tmp/bin:$PATH" "$tmp/stub.env" || fail 'launch changed PATH'

# The stable Home Manager entry point escapes managed dev roots while the dev
# launcher keeps them, even when both inherit the same pane environment.
sed "s|@THEGN_REAL_BIN@|$tmp/stub/thegn|" "$repo/scripts/stable-launch.sh" >"$tmp/stable-thegn"
chmod +x "$tmp/stable-thegn"
COMMAND_OUT="$tmp/stable-command" STUB_OUT="$tmp/stable.env" HOME="$tmp/home" \
  XDG_STATE_HOME="$tmp/home/.thegn-devel/state" THEGN_DIR="$tmp/home/.thegn-devel/home" \
  THEGN_CONFIG_DIR="$tmp/home/.config/thegn-dev" THEGN_NO_MIGRATE=1 THEGN_CHANNEL=dev \
  THEGN_CONTROL_ADDR=127.0.0.1:5 THEGN_CONTROL_TOKEN=secret THEGN_PROFILE=work \
  THEGN_DEFAULT_STATE_HOME="$tmp/home/.local/state" "$tmp/stable-thegn"
grep -qxF "XDG_STATE_HOME=$tmp/home/.local/state" "$tmp/stable.env" || fail 'stable launcher kept dev state'
grep -qxF "THEGN_CONFIG_DIR=$tmp/home/.config/thegn" "$tmp/stable.env" || fail 'stable launcher kept dev config'
for name in THEGN_CHANNEL THEGN_DIR THEGN_NO_MIGRATE THEGN_CONTROL_ADDR THEGN_CONTROL_TOKEN THEGN_PROFILE THEGN_DEFAULT_STATE_HOME; do
  if grep -q "^$name=" "$tmp/stable.env"; then fail "stable launcher leaked $name"; fi
done

# Intentional scratch roots pass through unchanged.
COMMAND_OUT="$tmp/scratch-command" STUB_OUT="$tmp/scratch.env" HOME="$tmp/home" \
  XDG_STATE_HOME="$tmp/scratch-state" THEGN_CHANNEL=dev "$tmp/stable-thegn"
grep -qxF "XDG_STATE_HOME=$tmp/scratch-state" "$tmp/scratch.env" || fail 'stable launcher replaced explicit scratch state'
COMMAND_OUT="$tmp/selected-command" STUB_OUT="$tmp/selected.env" HOME="$tmp/home" \
  XDG_STATE_HOME="$tmp/home/.thegn-devel/state" THEGN_CHANNEL=dev \
  THEGN_INSTANCE_SELECTED=1 "$tmp/stable-thegn" --instance dev
grep -qxF "XDG_STATE_HOME=$tmp/home/.thegn-devel/state" "$tmp/selected.env" || fail 'stable launcher rewrote an explicitly selected instance'

# thegn-debug runs the debug build with throwaway roots and no pane identity.
mkdir -p "$tmp/checkout/target/debug"
cp "$tmp/stub/thegn" "$tmp/checkout/target/debug/thegn"
STUB_OUT="$tmp/debug.stub.env" THEGN_SESSION_ID=x THEGN_CONTROL_ADDR=127.0.0.1:5 \
  THEGN_CONTROL_TOKEN=secret THEGN_PROFILE=work THEGN_DEFAULT_STATE_HOME="$tmp/home/.local/state" \
  XDG_STATE_HOME="$tmp/home/.local/state" \
  THEGN_DEBUG_BIN="$tmp/checkout/target/debug/thegn" "$repo/scripts/thegn-debug.sh"
debug_root="$(cd "$tmp/checkout/target" && pwd -P)/thegn-debug"
grep -qxF "XDG_STATE_HOME=$debug_root/state" "$tmp/debug.stub.env" || fail 'thegn-debug kept the inherited state root'
grep -qxF "THEGN_CONFIG_DIR=$debug_root/config" "$tmp/debug.stub.env" || fail 'thegn-debug kept the inherited config dir'
if grep -q '^THEGN_SESSION_ID=' "$tmp/debug.stub.env"; then
  fail 'thegn-debug leaked THEGN_SESSION_ID'
fi
for name in THEGN_CONTROL_ADDR THEGN_CONTROL_TOKEN THEGN_PROFILE THEGN_DEFAULT_STATE_HOME THEGN_CHANNEL; do
  if grep -q "^$name=" "$tmp/debug.stub.env"; then
    fail "thegn-debug leaked $name"
  fi
done

# Dev shells: `thegn` must not resolve under target/, so nothing there goes on PATH.
if grep -nE 'PATH=.*target/' "$repo/flake.nix"; then
  fail 'flake.nix puts a target/ directory on PATH'
fi
contains "$(<"$repo/flake.nix")" 'command -v thegn'
[[ $(grep -c 'thegnDebug' "$repo/flake.nix") -eq 4 ]] || fail 'a dev shell lost the thegn-debug shim'

mkdir -p "$tmp/a b/scripts"
cp "$launcher" "$tmp/a b/scripts/devel-launch.sh"
chmod +x "$tmp/a b/scripts/devel-launch.sh"
if "$tmp/a b/scripts/devel-launch.sh" --desktop-entry >"$tmp/spaced.out" 2>"$tmp/spaced.err"; then
  fail 'desktop entry accepted a checkout path containing a space'
else
  spaced_rc=$?
  [[ $spaced_rc -eq 2 ]] || fail "spaced checkout returned $spaced_rc, want 2"
fi
[[ -s $tmp/spaced.err ]] || fail 'spaced checkout did not explain the refusal'

mkdir -p "$tmp/co/scripts"
cp "$launcher" "$tmp/co/scripts/devel-launch.sh"
# The launcher reads instance-layout.txt from its checkout root (THE-3087 class: fixtures must carry it).
cp "$(dirname "$launcher")/../instance-layout.txt" "$tmp/co/instance-layout.txt"
# It also sources its pidfile lifecycle helper from there.
mkdir -p "$tmp/co/test/lib"
cp "$repo/test/lib/instance.sh" "$tmp/co/test/lib/instance.sh"
chmod +x "$tmp/co/scripts/devel-launch.sh"
# The stable `thegn` that must win once the managed debug entry is off PATH.
cp "$tmp/stub/thegn" "$tmp/bin/thegn"
mkdir -p "$tmp/co/target/debug"
cat >"$tmp/co/target/debug/thegn" <<'EOF'
#!/bin/sh
exit 99
EOF
chmod +x "$tmp/co/target/debug/thegn"
COMMAND_OUT="$tmp/resolved-thegn" STUB_OUT="$tmp/co.stub.env" HOME="$tmp/home" \
  PATH="$tmp/co/target/debug:$tmp/bin:$PATH" THEGN_DEVEL_BIN="$tmp/stub/thegn" \
  "$tmp/co/scripts/devel-launch.sh"
grep -qxF "$tmp/bin/thegn" "$tmp/resolved-thegn" || fail 'inherited stale target/debug thegn won command -v'
grep -qxF "PATH=$tmp/bin:$PATH" "$tmp/co.stub.env" || fail 'launcher kept managed debug PATH entry'
if HOME="$tmp/home" PATH="$tmp/bin:$PATH" THEGN_DEVEL_BIN="$tmp/missing" \
  "$tmp/co/scripts/devel-launch.sh" >"$tmp/missing.out" 2>"$tmp/missing.err"; then
  fail 'launch without a binary succeeded'
else
  missing_rc=$?
  [[ $missing_rc -eq 1 ]] || fail "missing binary returned $missing_rc, want 1"
fi
contains "$(<"$tmp/missing.err")" "just devel"
contains "$(<"$tmp/missing.err")" "just live"

if HOME="$tmp/home" PATH="$tmp/bin:$PATH" THEGN_DEVEL_BIN="$tmp/missing" \
  "$launcher" --daemon >"$tmp/daemon.out" 2>"$tmp/daemon.err"; then
  fail 'daemon launch without a binary succeeded'
else
  daemon_rc=$?
  [[ $daemon_rc -eq 1 ]] || fail "missing daemon binary returned $daemon_rc, want 1"
fi
contains "$(<"$tmp/daemon.err")" 'is missing'

mkdir -p "$tmp/h2/.config/thegn"
printf '%s\n' 'worktrees_dir = "~/.thegn/worktrees"' 'branch_prefix = "tg/"' 'picker = "auto"' \
  '[serve]' 'bind = "127.0.0.1:5380"' '[ui]' 'x = 1' >"$tmp/h2/.config/thegn/config.toml"
cp "$tmp/h2/.config/thegn/config.toml" "$tmp/h2-stable.copy"
STUB_OUT="$tmp/h2.stub.env" HOME="$tmp/h2" PATH="$tmp/bin:$PATH" \
  THEGN_DEVEL_BIN="$tmp/stub/thegn" XDG_RUNTIME_DIR="$tmp/h2-run" "$launcher"
h2_cfg="$tmp/h2/.config/thegn-dev/overlay.toml"
[[ -f $h2_cfg ]] || fail 'overlay was not written'
[[ ! -e $tmp/h2/.config/thegn-dev/config.toml ]] || fail 'a full dev config.toml was seeded'
[[ $(stat -c %a "$h2_cfg") == 600 ]] || fail 'overlay is not mode 600'
contains "$(<"$h2_cfg")" 'bind = "127.0.0.1:5381"'
contains "$(<"$h2_cfg")" '[model_proxy]'
contains "$(<"$h2_cfg")" 'listen = "127.0.0.1:8384"'
if [[ $(<"$h2_cfg") == *'x = 1'* ]]; then
  fail 'overlay copied a workspace key from the shared config'
fi
if [[ $(<"$h2_cfg") == *'picker = "auto"'* ]]; then
  fail 'overlay copied a workspace key from the shared config'
fi
if grep -Eq '^(worktrees_dir|branch_prefix)' "$h2_cfg"; then
  fail "seed carried over stable's worktree store or branch prefix"
fi
cmp "$tmp/h2/.config/thegn/config.toml" "$tmp/h2-stable.copy"

printf '%s\n' '# mine' >>"$h2_cfg"
STUB_OUT="$tmp/h2-second.stub.env" HOME="$tmp/h2" PATH="$tmp/bin:$PATH" \
  THEGN_DEVEL_BIN="$tmp/stub/thegn" XDG_RUNTIME_DIR="$tmp/h2-run" "$launcher"
contains "$(<"$h2_cfg")" '# mine'

mkdir -p "$tmp/h3/.config/thegn"
printf '%s\n' '[serve]' 'bind = "127.0.0.1:5380"' >"$tmp/h3/stable.toml"
chmod 0444 "$tmp/h3/stable.toml"
ln -s "$tmp/h3/stable.toml" "$tmp/h3/.config/thegn/config.toml"
STUB_OUT="$tmp/h3.stub.env" HOME="$tmp/h3" PATH="$tmp/bin:$PATH" \
  THEGN_DEVEL_BIN="$tmp/stub/thegn" XDG_RUNTIME_DIR="$tmp/h3-run" "$launcher"
h3_cfg="$tmp/h3/.config/thegn-dev/overlay.toml"
[[ -f $h3_cfg && ! -L $h3_cfg ]] || fail 'symlinked shared config did not produce a regular overlay'
[[ $(stat -c %a "$h3_cfg") == 600 ]] || fail 'overlay beside a symlinked shared config is not mode 600'

mkdir -p "$tmp/h4/.config"
STUB_OUT="$tmp/h4.stub.env" HOME="$tmp/h4" PATH="$tmp/bin:$PATH" \
  THEGN_DEVEL_BIN="$tmp/stub/thegn" XDG_RUNTIME_DIR="$tmp/h4-run" "$launcher"
h4_cfg="$tmp/h4/.config/thegn-dev/overlay.toml"
contains "$(<"$h4_cfg")" '[serve]'
contains "$(<"$h4_cfg")" 'bind = "127.0.0.1:5381"'
contains "$(<"$h4_cfg")" '[model_proxy]'
contains "$(<"$h4_cfg")" 'listen = "127.0.0.1:8384"'

# migration: an old full dev config becomes an overlay of its instance keys
mkdir -p "$tmp/h5/.config/thegn" "$tmp/h5/.config/thegn-dev"
printf '%s\n' '[ui]' 'x = 2' 'same = 1' >"$tmp/h5/.config/thegn/config.toml"
printf '%s\n' 'worktrees_dir = "/w/dev"' '[serve]' 'bind = "127.0.0.1:5399"' \
  '[ui]' 'x = 1' 'same = 1' '[other]' 'worktrees_dir = "/nested"' 'only = true' \
  >"$tmp/h5/.config/thegn-dev/config.toml"
STUB_OUT="$tmp/h5.stub.env" HOME="$tmp/h5" PATH="$tmp/bin:$PATH" \
  THEGN_DEVEL_BIN="$tmp/stub/thegn" XDG_RUNTIME_DIR="$tmp/h5-run" "$launcher" 2>"$tmp/h5.err"
h5_dir="$tmp/h5/.config/thegn-dev"
[[ ! -e $h5_dir/config.toml && -f $h5_dir/config.toml.pre-overlay ]] || fail 'old dev config was not set aside'
h5_cfg="$(<"$h5_dir/overlay.toml")"
contains "$h5_cfg" 'worktrees_dir = "/w/dev"'
contains "$h5_cfg" 'bind = "127.0.0.1:5399"'
contains "$h5_cfg" 'listen = "127.0.0.1:8384"'
[[ $h5_cfg != *'/nested'* ]] || fail 'a worktrees_dir inside a table was carried'
[[ $h5_cfg == *'worktrees_dir'*'[serve]'* ]] || fail 'worktrees_dir was not written before the first table'
h5_err="$(<"$tmp/h5.err")"
contains "$h5_err" 'dropped (only in the old dev config): other.worktrees_dir'
contains "$h5_err" 'dropped (only in the old dev config): other.only'
contains "$h5_err" 'dropped (shared value now applies): ui.x was 1, shared has 2'
contains "$h5_err" '1 other key(s) were identical to the shared config'

readonly_home="$tmp/readonly-home"
mkdir -p "$readonly_home"
PATH="$tmp/bin:$PATH" HOME="$readonly_home" THEGN_DEVEL_BIN="$tmp/stub/thegn" \
  "$launcher" --print-env >/dev/null
PATH="$tmp/bin:$PATH" HOME="$readonly_home" THEGN_DEVEL_BIN="$tmp/stub/thegn" \
  "$launcher" --desktop-entry >/dev/null
[[ ! -e $readonly_home/.config/thegn-dev ]] || fail 'read-only mode created dev config'

echo 'devel launch checks passed'
