#!/usr/bin/env bash
# 40-agent-hooks.sh — standard bwrap panes cannot change host agent hooks or
# keychain scripts (THE-2139). Runtime state under the agent config remains
# writable. The argv shape mirrors xdg_carveout_report_at: writable config dir,
# then read-only executable-config pins; HOME itself and .keychain stay read-only.
# Skips (77) when bwrap or user namespaces are unavailable.
set -euo pipefail

if ! command -v bwrap >/dev/null 2>&1; then
  echo "bwrap not found on PATH" >&2
  exit 77
fi
if ! bwrap --unshare-user --unshare-pid --ro-bind / / -- true 2>/dev/null; then
  echo "bwrap cannot create a user namespace here" >&2
  exit 77
fi

root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT
home="$root/home"
claude="$home/.claude"
mkdir -p "$claude/hooks" "$claude/projects" "$home/.keychain"
printf '{\n  "hooks": {}\n}\n' >"$claude/settings.json"
printf 'host keychain script\n' >"$home/.keychain/host-sh"
cp "$claude/settings.json" "$root/settings.before"
cp "$home/.keychain/host-sh" "$root/keychain.before"

# Standard profile: HOME is read-only, the agent config dir is writable for
# state, and executable config entries are re-bound read-only after it.
args=(--unshare-user --unshare-pid --ro-bind / / --dev /dev --proc /proc
  --ro-bind "$home" "$home"
  --bind "$claude" "$claude"
  --ro-bind "$claude/settings.json" "$claude/settings.json"
  --ro-bind "$claude/hooks" "$claude/hooks")

fail=0
try_write() {
  if bwrap "${args[@]}" -- sh -c "printf x >> '$1'" 2>/dev/null; then
    echo "FAIL: sandbox could write $1" >&2
    fail=1
  fi
}

try_write "$claude/settings.json"
try_write "$claude/hooks/host-hook.sh"
try_write "$home/.keychain/host-sh"

if ! bwrap "${args[@]}" -- sh -c "printf session > '$claude/projects/session.txt'" 2>/dev/null; then
  echo "FAIL: positive control: agent runtime state must stay writable" >&2
  fail=1
fi

if ! cmp -s "$root/settings.before" "$claude/settings.json"; then
  echo "FAIL: host settings.json changed" >&2
  fail=1
fi
if ! cmp -s "$root/keychain.before" "$home/.keychain/host-sh"; then
  echo "FAIL: host keychain script changed" >&2
  fail=1
fi
if [[ ! -f "$claude/projects/session.txt" ]]; then
  echo "FAIL: runtime state positive control did not reach the host" >&2
  fail=1
fi

exit "$fail"
