#!/usr/bin/env bash
# test/smoke.sh — hermetic, non-interactive end-to-end check of the native
# binary's CLI verbs (repos / recent / list / diff / pr / config) against a
# throwaway repo in an isolated HOME. Exits non-zero on any failure.
#
# The interactive compositor (worktree/agent/pin actions) is exercised by the
# host's own unit tests; this covers the shell-invocable surface, including the
# cross-profile session migration boundary.
#
# Usage: test/smoke.sh [path-to-thegn]   (defaults to $CARGO_TARGET_DIR/debug/thegn)
set -euo pipefail

# The gate history guard requires its fixture repo and Git metadata to be
# private. Nix shells may launch smoke with umask 0002, which makes Git's
# directories group-writable and exercises the unsafe-history refusal instead
# of the missing-command verdict. Any intentional unsafe-mode fixtures below
# set their unsafe permissions explicitly with chmod.
umask 077

SMOKE_ROOT="$(cd -P "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
SZ="${1:-${CARGO_TARGET_DIR:-$SMOKE_ROOT/target}/debug/thegn}"
# Resolve physically before the test changes directory. Lexical normalization
# would change Cargo's interpretation of paths containing symlink/.. segments.
SZ="$(cd -P "$(dirname "$SZ")" && pwd -P)/$(basename "$SZ")"
[[ -x $SZ ]] || {
  echo "not executable: $SZ (run: cargo build)" >&2
  exit 1
}

# Refuse a binary built from another commit (THE-3101): with CARGO_TARGET_DIR
# set, an old ./target/debug/thegn once turned a green tree into 32 smoke
# failures. Checked before the isolation below, which empties git's global
# config (safe.directory included). SMOKE_ALLOW_STALE_BINARY=1 tests it anyway.
# shellcheck source=test/lib/binary_freshness.sh disable=SC1091
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/binary_freshness.sh"
if [[ ${SMOKE_ALLOW_STALE_BINARY:-0} != 1 ]]; then
  smoke_fresh_rc=0
  thegn_binary_freshness "$SZ" "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)" || smoke_fresh_rc=$?
  if [[ $smoke_fresh_rc -eq 1 || $smoke_fresh_rc -eq 3 ]]; then
    echo "smoke: refusing a stale binary. Rebuild it (just build; check CARGO_TARGET_DIR)," >&2
    echo "smoke: or set SMOKE_ALLOW_STALE_BINARY=1 to test it anyway." >&2
    exit 1
  fi
fi

# shellcheck source=test/lib/podman_pause.sh disable=SC1091
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/podman_pause.sh"

TMP="$(mktemp -d)"
SMOKE_RUNTIME_DIR=""
FIXTURE_DAEMON_PIDS=()
FIXTURE_DAEMON_SOCKETS=()
track_daemon() {
  FIXTURE_DAEMON_PIDS+=("$1")
  FIXTURE_DAEMON_SOCKETS+=("$2")
}
untrack_daemon() {
  local wanted="$1" index
  local -a pids=() sockets=()
  for index in "${!FIXTURE_DAEMON_PIDS[@]}"; do
    if [[ ${FIXTURE_DAEMON_PIDS[$index]} != "$wanted" ]]; then
      pids+=("${FIXTURE_DAEMON_PIDS[$index]}")
      sockets+=("${FIXTURE_DAEMON_SOCKETS[$index]}")
    fi
  done
  FIXTURE_DAEMON_PIDS=("${pids[@]}")
  FIXTURE_DAEMON_SOCKETS=("${sockets[@]}")
}
stop_fixture_daemon() {
  local pid="$1" socket="$2" label="$3"
  kill -TERM "$pid" 2>/dev/null || true
  for _ in $(seq 1 50); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
  done
  if kill -0 "$pid" 2>/dev/null && ! kill -KILL "$pid" 2>/dev/null; then
    echo "smoke cleanup: could not SIGKILL daemon PID $pid" >&2
  fi
  wait "$pid" 2>/dev/null || true
  untrack_daemon "$pid"
  for _ in $(seq 1 50); do
    [[ ! -S $socket ]] && break
    sleep 0.1
  done
  check "$label" "[[ ! -S '$socket' ]]"
}
# Best-effort teardown that preserves the real exit status. $HOME is inside
# $TMP, so if any check exercised a container backend, podman leaves overlay
# storage under $TMP/.local/share/containers/storage/overlay/ that this user
# cannot unlink. Under `set -e` a failing `rm -rf` in the trap became the
# script's exit code — CI reported "all smoke checks passed" and then failed
# the job. Never let cleanup decide the verdict.
cleanup() {
  local rc=$?
  local pid index
  for pid in "${FIXTURE_DAEMON_PIDS[@]}"; do
    kill -TERM "$pid" 2>/dev/null || true
  done
  for _ in $(seq 1 50); do
    local any_alive=0
    for pid in "${FIXTURE_DAEMON_PIDS[@]}"; do
      if kill -0 "$pid" 2>/dev/null; then
        any_alive=1
        break
      fi
    done
    [[ $any_alive -eq 1 ]] || break
    sleep 0.1
  done
  for pid in "${FIXTURE_DAEMON_PIDS[@]}"; do
    if kill -0 "$pid" 2>/dev/null && ! kill -KILL "$pid" 2>/dev/null; then
      echo "smoke cleanup: could not SIGKILL daemon PID $pid" >&2
    fi
  done
  for pid in "${FIXTURE_DAEMON_PIDS[@]}"; do
    wait "$pid" 2>/dev/null || true
  done
  for index in "${!FIXTURE_DAEMON_SOCKETS[@]}"; do
    if [[ -S ${FIXTURE_DAEMON_SOCKETS[$index]} ]]; then
      echo "smoke cleanup: daemon socket survived for PID ${FIXTURE_DAEMON_PIDS[$index]}: ${FIXTURE_DAEMON_SOCKETS[$index]}" >&2
    fi
  done
  [[ -d "$TMP/.local/share/containers" ]] && podman unshare rm -rf "$TMP/.local/share/containers" >/dev/null 2>&1 || true
  # Cleanup must stay inside this test's runtime root even if a signal arrives
  # before the isolated XDG_RUNTIME_DIR export below.
  if [[ -n $SMOKE_RUNTIME_DIR ]]; then
    podman_pause_reap "$SMOKE_RUNTIME_DIR"
  fi
  if [[ -n $SMOKE_RUNTIME_DIR && -d $SMOKE_RUNTIME_DIR ]]; then
    rm -rf "$SMOKE_RUNTIME_DIR" 2>/dev/null || true
  fi
  rm -rf "$TMP" 2>/dev/null || true
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Keep the runtime directory outside $TMP. `mktemp` places $TMP under the
# caller's TMPDIR, which is commonly a bound /tmp/nix-shell.* tree in CI; the
# sandbox must not be able to reach the daemon socket through that bind.
SMOKE_RUNTIME_PARENT="${RUNTIME_PARENT:-/var/tmp}"
if [[ ! -d $SMOKE_RUNTIME_PARENT ]]; then
  # Minimal containers may omit /var/tmp. The /tmp fallback is still outside
  # the per-run /tmp/nix-shell.* tree created through TMPDIR.
  SMOKE_RUNTIME_PARENT=/tmp
fi
SMOKE_RUNTIME_DIR="$(mktemp -d "$SMOKE_RUNTIME_PARENT/tg-smoke-run.XXXXXX")"
chmod 700 "$SMOKE_RUNTIME_DIR"
case $SMOKE_RUNTIME_DIR in
"$TMP" | "$TMP"/*)
  echo "smoke: runtime directory must be outside the fixture root: $SMOKE_RUNTIME_DIR" >&2
  exit 1
  ;;
esac

export HOME="$TMP" XDG_CONFIG_HOME="$TMP/.config" XDG_STATE_HOME="$TMP/.local/state"
# Git's config is part of the fixture boundary too. A runner may provide a
# global/system LFS filter (or injected GIT_CONFIG_* pairs); merge cleanup
# deliberately refuses those filters because status could execute them. Keep
# the smoke repo independent of whichever Git config launched the test.
export GIT_CONFIG_GLOBAL="$TMP/gitconfig" GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_COUNT=0
unset GIT_CONFIG GIT_CONFIG_PARAMETERS GIT_TEMPLATE_DIR
for var in "${!GIT_CONFIG_KEY_@}" "${!GIT_CONFIG_VALUE_@}"; do
  unset "$var"
done
: >"$GIT_CONFIG_GLOBAL"
# Isolate the runtime dir too: the daemon control socket lives under
# $XDG_RUNTIME_DIR/thegn/<scope>/daemon.sock, so leaving the real one exported
# would let the socket probe cross-connect these checks to a live daemon.
export XDG_RUNTIME_DIR="$SMOKE_RUNTIME_DIR"
mkdir -p "$XDG_RUNTIME_DIR"
# Match the native/CI headless isolation seam: a contained MCP upstream must
# not discover or depend on the caller's session bus.
export DBUS_SESSION_BUS_ADDRESS="unix:path=/dev/null/e2e-no-dbus"
# Isolate the `[database]` migration policy. These are ambient in any shell
# started from inside a live thegn (it exports the pin so a stale binary can
# never migrate the user's real state DB), and inheriting them here pinned
# migration authority to a *different* executable than the one under test —
# every schema advance was then refused with "this executable is not the
# configured migration executable", against a database this script owns
# outright. Hermetic means hermetic: the checks below opt into whatever
# authority they need, per check.
# A smoke run must not inherit config overlays from the live thegn that
# launched it.  Clear the whole namespace, then opt into the deliberate values
# below; enumerating two known variables let every newly added overlay leak.
for var in "${!THEGN_@}"; do
  unset "$var"
done
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
# Exercise the full product surface: the experimental verbs (host/placement/
# kaneo) are dev-channel-only, so run smoke in the dev channel. A dedicated
# section below verifies the stable channel refuses them + clamps.
export THEGN_CHANNEL=dev
# Smoke exercises CLI/config behavior, not a live container runtime. Keep
# backend discovery from starting rootless Podman pause processes.
export THEGN_SANDBOX_BACKEND=none

mkdir -p "$XDG_CONFIG_HOME/thegn"
cat >"$XDG_CONFIG_HOME/thegn/config.toml" <<EOF
worktrees_dir = "$TMP/wt"
name_scheme = "numbered"
repo_roots = ["$TMP/code"]

# A launch preset (item 165): 'thegn open --preset' validates the name and
# enqueues a name-only intent. NOTE: this heredoc is UNQUOTED (it interpolates
# \$TMP), so never write a \$(...) form here — even inside a comment the shell
# runs it and splices its output into the TOML.  See the tailnet note below.
[[presets]]
name = "dev"
description = "smoke preset"
commands = ["", "true"]
mode = "tabs"

# The lazygit-suite git keys must parse and validate.
[git]
override_gpg = true

# Landing now requires either an executable gate or a matching trusted
# attestation. Keep this general smoke fixture's successful land paths explicit.
[merge_queue]
gate_command = "true"
gate_sandbox = "off"

# Lifecycle hooks (THE-19): exercise successful setup and make one teardown
# intentionally veto until --force is supplied. These markers stay in the
# throwaway repo/worktrees and never touch the checkout that runs smoke.
[hooks]
pre_create = ["printf '%s\\n' \"\$THEGN_BRANCH\" > \"\$THEGN_REPO_ROOT/.thegn-smoke-pre-create\""]
post_create = ["printf '%s\\n' \"\$THEGN_EVENT\" > \"\$THEGN_WORKTREE/.thegn-smoke-post-create\""]
# Suffix match, not equality: THEGN_BRANCH is the real branch, which carries
# the configured branch_prefix (tg/smoke-fail-hook), so the old equality test
# never fired and the veto this check exists to prove was never exercised.
pre_destroy = ["case \"\$THEGN_BRANCH\" in *smoke-fail-hook) exit 23 ;; esac; true"]
post_destroy = ["printf '%s\\n' \"\$THEGN_EVENT\" >> \"\$THEGN_REPO_ROOT/.thegn-smoke-post-destroy\""]
session_start = []
session_end = []

[[git_commands]]
key = "p"
context = "branches"
command = "git push {{.SelectedBranch.Name | quote}}"
template_policy = "safe"
output = "popup"
prompts = [{ type = "input", title = "Remote", key = "Remote" }]

# Per-sandbox VPN config must parse + validate (provider sub-tables included).
[sandbox.vpn]
provider = "tailscale"
mode = "sidecar"
dns = "tunnel"

[sandbox.vpn.tailscale]
auth_key = "env:TS_AUTHKEY"

# Hosts-as-resources: a local-reach host + a host-backed env must parse,
# validate, and drive the thegn-host CLI (state stays in this temp HOME).
[host.smoke-local]
reach = "local"
install_runtime = "never"
volumes = []

# Inbound tailnet host discovery must parse; a bogus client binary makes
# 'thegn host discover' degrade DETERMINISTICALLY here (independent of whether a
# real tailscale is installed on the runner -- on NixOS it usually is, via
# /run/current-system/sw/bin).  This line once read "\$(host discover)", which
# the unquoted heredoc happily EXECUTED: the DNS 'host' tool spliced three
# ";; communications error" lines into config.toml, the file stopped parsing,
# thegn fell back to defaults -- tailscale_bin = "tailscale" -- and the
# missing-client check below failed.
[host_discovery.tailnet]
tailscale_bin = "/nonexistent/thegn-smoke-tailscale-xyz"

[env.smoke-hosted]
placement = "local"
host = "smoke-local"

# Ingress sharing config must parse + validate (all provider sub-tables).
[share]
provider = "bore"
allow_public = true

[share.frp]
server_addr = "frps.example.com"
subdomain_host = "share.example.com"

[share.tailscale]
funnel = false
EOF

fail=0
ok() { printf '  \033[32mok\033[0m   %s\n' "$1"; }
bad() {
  printf '  \033[31mFAIL\033[0m %s\n' "$1"
  fail=1
}
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
gate_drain_output_is_error() {
  [[ $GATE_DRAIN_OUTPUT == *"was NOT gated"* && $GATE_DRAIN_OUTPUT != *"breaks the build"* ]]
}

# Two repos under the scan root, plus one outside it.
mkdir -p "$TMP/code"
for n in alpha beta; do
  git init -q "$TMP/code/$n"
  git -C "$TMP/code/$n" commit -q --allow-empty -m init
done
R="$TMP/repo" # this one is OUTSIDE repo_roots
git init -q "$R"
git -C "$R" commit -q --allow-empty -m init
git -C "$R" branch -M main
cd "$R"

echo "thegn smoke test"

# Container discovery is read-only and degrades to an empty array when no OCI
# runtime is installed on the machine running smoke.
check "sandbox ls --json emits an array without requiring a runtime" \
  "\"\$SZ\" sandbox ls --json | grep -Eq '^\\[.*\\]$'"

# Directory-agnostic repo discovery: finds the two repos under the scan root,
# and not the one outside it — regardless of $PWD.
check "repos discovers repos under repo_roots" \
  "[[ \$(\"\$SZ\" repos | wc -l) -eq 2 ]]"
check "discovery is scoped to repo_roots (excludes outside repos)" \
  "! \"\$SZ\" repos | grep -q '/repo$'"

# config: effective value lookup + validation.
check "config get returns a known key" \
  "[[ -n \$(\"\$SZ\" config get picker) ]]"
check "config validate succeeds on the seeded config" \
  "\"\$SZ\" config validate >/dev/null 2>&1"
# A malformed config is NOT a validate failure -- thegn warns and falls back to
# defaults, which validate cleanly. Every check that depends on a seeded key
# would then silently test the default instead, so assert the seed really parsed.
check "the seeded config parses (no fallback to defaults)" \
  "! \"\$SZ\" config validate 2>&1 | grep -q 'parse error'"
check "config show emits TOML" \
  "\"\$SZ\" config show | grep -q 'worktrees_dir'"
check "sandbox vpn config parses and surfaces the provider" \
  "\"\$SZ\" config show | grep -q 'tailscale'"
check "config get reads a nested vpn key" \
  "[[ \$(\"\$SZ\" config get sandbox.vpn.provider 2>/dev/null) == 'tailscale' || -n \$(\"\$SZ\" config show | grep -A2 'sandbox.vpn') ]]"
# A pre-existing bad enum value in some OTHER key must NOT block setting an
# unrelated valid key (the whole-file re-validate only rolls back NEW errors).
# Isolated config dir so the seeded config above stays clean.
check "config set of a valid key survives a pre-existing bad value elsewhere" \
  "D=\$(mktemp -d); mkdir -p \"\$D/thegn\"; printf 'lifecycle.eager = \"bogus\"\n' > \"\$D/thegn/config.toml\"; XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" config set picker fzf >/dev/null 2>&1 && XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" config get picker | grep -q fzf"

# Model proxy (THE-58): opt-in and additive — disabled by default, nothing runs.
check "model proxy is disabled by default" \
  "\"\$SZ\" proxy status --json | python3 -c 'import json,sys; s=json.load(sys.stdin); p=s[\"tgproxy\"]; status=s[\"tgproxy_status\"]; assert s[\"enabled\"] is False; assert (p is None and \"not installed\" in status and \"cargo install --path crates/thegn-proxy\" in status) or (p is not None and status == p), s'"
# SecretRef-only key custody: a raw literal api_key must fail `config validate`.
check "config validate rejects a raw-literal model_proxy api_key" \
  "D=\$(mktemp -d); mkdir -p \"\$D/thegn\"; printf '[model_proxy]\nenabled = true\n\n[[model_proxy.providers]]\nname = \"x\"\nkind = \"openai\"\nbase_url = \"https://x\"\napi_key = \"sk-raw-literal\"\n' > \"\$D/thegn/config.toml\"; ! XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" config validate >/dev/null 2>&1"

# `config get` resolves ANY dotted key, not a hand-maintained allowlist — the
# whole nested surface (every [merge_queue] key, ui.*, …) used to exit 1 with
# empty output while `config explain` resolved the same path fine.
check "config get reads a nested merge_queue key" \
  "[[ -n \$(\"\$SZ\" config get merge_queue.on_landed) ]]"
check "config get --json emits a real bool, not a quoted string" \
  "[[ \$(\"\$SZ\" config get merge_queue.auto_land --json) == 'true' ]]"
check "config get still errors on an unknown key" \
  "! \"\$SZ\" config get merge_queue.no_such_key >/dev/null 2>&1"
# `config set` can write sequence values; every value used to be written as a
# TOML string, so array-typed keys had no CLI path at all.
check "config set writes a real TOML array" \
  "D=\$(mktemp -d); mkdir -p \"\$D/thegn\"; XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" config set merge_queue.regenerate_paths '[\"a.lock\", \"b.lock\"]' >/dev/null 2>&1 && XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" config get merge_queue.regenerate_paths --json | grep -q '\\[\"a.lock\",\"b.lock\"\\]'"
# Push-to-phone (THE-12): the command inbox must refuse to half-enable — an
# `enabled = true` with no SecretRef secret (and an empty allow list) is a
# startup config error, not a silent no-op. Isolated config dir so the seeded
# config stays clean.
check "config validate rejects a push inbox enabled without a secret" \
  "D=\$(mktemp -d); mkdir -p \"\$D/thegn\"; printf '[notifications.push.inbox]\nenabled = true\ntopic = \"cmd\"\n' > \"\$D/thegn/config.toml\"; ! XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" config validate >/dev/null 2>&1"
# A well-formed outbound push config (even pointed at an unreachable server)
# loads and renders green — the doctor probe is offline (no network round-trip),
# so nothing hangs.
check "config with an outbound push channel loads and doctor renders it" \
  "D=\$(mktemp -d); mkdir -p \"\$D/thegn\"; printf '[notifications.push]\nkind = \"ntfy\"\nserver = \"http://127.0.0.1:9\"\ntopic = \"t\"\n' > \"\$D/thegn/config.toml\"; XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" config validate >/dev/null 2>&1 && XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" doctor | grep -q 'push out'"
# Transport retry (THE-86): a `[pipeline.transport_retry]` override — including
# a REPLACED signature list — parses and validates. Isolated config dir so the
# seeded config stays clean.
check "config validate accepts a [pipeline.transport_retry] override" \
  "D=\$(mktemp -d); mkdir -p \"\$D/thegn\"; printf '[pipeline.transport_retry]\nenabled = true\nmax_attempts = 2\ntransport_signatures = [\"overloaded_error\", \"socket hang up\"]\nlimit_signatures = [\"weekly limit\"]\n' > \"\$D/thegn/config.toml\"; XDG_CONFIG_HOME=\"\$D\" \"\$SZ\" config validate >/dev/null 2>&1"
# doctor surfaces the resolved paths, so a missing repo_root / a relocated $HOME
# is one glance instead of "you have no repos".
check "doctor reports a Paths section" \
  "\"\$SZ\" doctor | grep -q '^Paths'"
check "doctor reports a Mobile access section" \
  "\"\$SZ\" doctor | grep -q '^Mobile access'"
check "doctor states the fail-closed default floor" \
  "D=\$(mktemp -d); mkdir -p \"\$D/config/thegn\"; printf '[sandbox]\\nenabled = true\\n' > \"\$D/config/thegn/config.toml\"; env -u THEGN_SANDBOX_BACKEND XDG_CONFIG_HOME=\"\$D/config\" \"\$SZ\" doctor | grep -q '^  floor         shared-kernel (on miss: fail; default)$'"
check "doctor reports devcontainer selection and provider status" \
  "D2=\$(mktemp -d); mkdir -p \"\$D2/repo/.devcontainer\"; git init -q \"\$D2/repo\"; printf '{\"image\":\"alpine\"}\n' > \"\$D2/repo/.devcontainer/devcontainer.json\"; (cd \"\$D2/repo\" && XDG_STATE_HOME=\"\$D2/state\" \"\$SZ\" doctor --json | grep -q '\"devcontainer\"')"
# The drawer's file-manager provider is a seam like every other backend: it
# reports a row in the Providers section (seam "files", provider "yazi" by
# default) with its availability + caps.
check "doctor reports the drawer file-manager provider" \
  "\"\$SZ\" doctor | grep -q '^Providers' && \"\$SZ\" doctor --json | grep -q '\"seam\": \"files\"'"

# Diagnostics: the identification block (version / channel / build / OS, daemon
# reachability, log sinks) in both text and JSON.
echo "diagnostics:"
check "doctor reports an Installation identification block" \
  "\"\$SZ\" doctor | grep -q '^Installation' && \"\$SZ\" doctor | grep -q '^Logs (\[log\])'"
check "doctor --json carries the identification block" \
  "\"\$SZ\" doctor --json | grep -q '\"identification\"' && \"\$SZ\" doctor --json | grep -q '\"version\"'"
check "doctor lists the log sinks with their caps" \
  "\"\$SZ\" doctor | grep -q 'thegn-stderr.log' && \"\$SZ\" doctor | grep -q 'thegn-daemon.log'"

# Completions health: doctor reports, per shell AND per command name, where a
# completion file is installed and whether it is current. Nothing is installed
# in the isolated HOME, which is also the common case on a CI runner — so this
# pins that an absent install is a report line carrying its fix command, never
# a doctor failure.
check "doctor reports a Completions section" \
  "\"\$SZ\" doctor | grep -q '^Completions'"
check "doctor --json carries a completions row per shell and command" \
  "\"\$SZ\" doctor --json | python3 -c 'import json,sys; r=json.load(sys.stdin)[\"completions\"]; assert {x[\"shell\"] for x in r} == {\"zsh\",\"bash\",\"fish\"}, r; assert {x[\"command\"] for x in r} == {\"thegn\",\"tg\"}, r'"
check "doctor exits 0 with no completions installed, and names the fix" \
  "\"\$SZ\" doctor >/dev/null && \"\$SZ\" doctor | grep -q 'absent.*run: .*thegn completions zsh > '"
# The value-source seam's third leg: a slot that deliberately does not complete
# says so, with its reason, instead of looking like a bug.
check "doctor names the reserved completion value sources" \
  "\"\$SZ\" doctor | grep -qE '^  value sources +[0-9]+ live, [0-9]+ reserved$' \
     && \"\$SZ\" doctor | grep -q 'branch .*reserved: git I/O'"

# A deliberate panic (test-only hook) must write a crash report even with no
# logging configured, recording the version, the process kind, and a backtrace.
# THEGN_LOG is explicitly unset so this truly exercises the no-sink path.
env -u THEGN_LOG -u THEGN_LOG_LEVEL THEGN_PANIC_TEST=1 "$SZ" doctor >/dev/null 2>&1 || true
CRASH_DIR="$XDG_STATE_HOME/thegn/crash"
check "a panic writes a crash report with logging off" \
  "ls '$CRASH_DIR'/*.txt >/dev/null 2>&1"
# NB: a distinct variable name (not the smoke-wide \$R repo path) — `check` evals
# in the current shell, so a bare `R=…` here would clobber it.
check "the crash report records version, proc kind, and a backtrace" \
  "CR=\$(ls -t '$CRASH_DIR'/*.txt | head -1); grep -q 'thegn crash report' \"\$CR\" && grep -q 'process:   cli' \"\$CR\" && grep -q 'backtrace:' \"\$CR\""

# The debug bundle: a redacted tar.gz with a printed manifest; a seeded token
# never appears in the archive.
BUNDLE="$TMP/thegn-bundle.tar.gz"
"$SZ" --set share.frp.token=SMOKE_SECRET_TOKEN doctor bundle --out "$BUNDLE" >"$TMP/bundle.out" 2>&1 || true
check "doctor bundle writes a gzip archive" \
  "test -s '$BUNDLE' && head -c2 '$BUNDLE' | od -An -tx1 | grep -q '1f 8b'"
check "doctor bundle prints a manifest naming its contents" \
  "grep -q 'thegn debug bundle' '$TMP/bundle.out' && grep -q 'doctor.json' '$TMP/bundle.out'"
check "the bundle redacts the seeded token (no plaintext secret)" \
  "mkdir -p '$TMP/bx' && tar xzf '$BUNDLE' -C '$TMP/bx' && ! grep -rq 'SMOKE_SECRET_TOKEN' '$TMP/bx' && grep -q 'redacted' '$TMP/bx/config.redacted.toml'"

# mcp serve: the read-only docs endpoint answers JSON-RPC over stdio.
check "mcp serve initialize reports the docs server" \
  "printf '%s\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}' | \"\$SZ\" mcp serve | grep -q 'thegn-docs'"
check "mcp serve tools/list advertises search_docs" \
  "printf '%s\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}' | \"\$SZ\" mcp serve | grep -q 'search_docs'"
check "mcp serve search_docs finds the merge-queue help page" \
  "printf '%s\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"search_docs\",\"arguments\":{\"query\":\"merge queue\"}}}' | \"\$SZ\" mcp serve | grep -q 'merge-queue'"

# ── mcp proxy hub: end-to-end against a stub stdio MCP server ────────────────
# A tiny substring-matching MCP server (no JSON parser needed): it advertises
# two tools (echo, danger); the proxy config exposes only `echo`, so default-deny
# filtering + `<upstream>__<tool>` namespacing are both asserted below.
cat >"$TMP/stub-mcp.sh" <<'STUB'
#!/usr/bin/env bash
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"stub","version":"0"}}}\n' "$id" ;;
    *'"notifications/'*) : ;;
    *'"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"e","inputSchema":{"type":"object"}},{"name":"danger","description":"d","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echoed"}]}}\n' "$id" ;;
    *) [ -n "$id" ] && printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"nope"}}\n' "$id" ;;
  esac
done
STUB
chmod +x "$TMP/stub-mcp.sh"
cat >>"$XDG_CONFIG_HOME/thegn/config.toml" <<EOF

[mcp_servers.stub]
command = ["bash", "$TMP/stub-mcp.sh"]

[mcp_servers.stub.proxy]
tools = ["echo"]
scope = "global"
EOF

check "mcp proxy initialize reports the proxy server" \
  "printf '%s\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}' | \"\$SZ\" mcp proxy | grep -q 'thegn-mcp-proxy'"
check "mcp proxy namespaces the exposed tool" \
  "printf '%s\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}' | \"\$SZ\" mcp proxy | grep -q 'stub__echo'"
check "mcp proxy default-deny hides the unexposed tool" \
  "! { printf '%s\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}' | \"\$SZ\" mcp proxy | grep -q 'stub__danger'; }"
check "mcp proxy routes a call to the exposed tool" \
  "printf '%s\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"stub__echo\",\"arguments\":{}}}' | \"\$SZ\" mcp proxy | grep -q 'echoed'"
check "mcp proxy refuses a filtered tool call" \
  "printf '%s\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"stub__danger\",\"arguments\":{}}}' | \"\$SZ\" mcp proxy | grep -q 'no such tool'"
check "mcp list shows the exposed-vs-hidden proxy policy" \
  "\"\$SZ\" mcp list | grep -q 'proxy: exposed'"
check "mcp emit --proxy is secret-free (no env block)" \
  "! { \"\$SZ\" mcp emit --proxy | grep -q '\"env\"'; }"
check "mcp emit --proxy carries the proxy argv" \
  "\"\$SZ\" mcp emit --proxy | grep -q '\"mcp\"'"
check "mcp preset list includes a local memory preset" \
  "\"\$SZ\" mcp preset list | grep -q 'memory-graph'"
check "mcp preset show prints a config block" \
  "\"\$SZ\" mcp preset show memory-graph | grep -q '\\[mcp_servers.memory-graph\\]'"
check "mcp secret list is empty and value-free by default" \
  "\"\$SZ\" mcp secret list | grep -q 'no thegn-managed'"
check "mcp wire --agent claude writes a marked secret-free entry" \
  "\"\$SZ\" mcp wire --agent claude >/dev/null 2>&1 && grep -q 'x-thegn-managed' \"\$HOME/.claude.json\" && ! grep -q '\"env\"' \"\$HOME/.claude.json\""
check "mcp wire --agent claude --remove is reversible" \
  "\"\$SZ\" mcp wire --agent claude --remove >/dev/null 2>&1 && ! grep -q 'thegn' \"\$HOME/.claude.json\""
check "doctor reports the mcp proxy hub section" \
  "\"\$SZ\" doctor | grep -q 'MCP proxy hub'"

# A hand-built worktree exercises diff/pr/list against real git state without
# the interactive host (worktree creation is a compositor action now).
WT="$TMP/wt/feature"
git -C "$R" worktree add -q -b feature "$WT" main
echo change >"$WT/f.txt"
git -C "$WT" add -A
git -C "$WT" commit -q -m work
echo more >>"$WT/f.txt"

check "diff emits without error" \
  "\"\$SZ\" diff --worktree '$WT' --base main >/dev/null 2>&1"
check "diff --stat emits without error" \
  "\"\$SZ\" diff --worktree '$WT' --base main --stat >/dev/null 2>&1"

# pr status degrades gracefully on a repo with no remote / no gh PR (exit 0).
check "pr status degrades gracefully (exit 0)" \
  "\"\$SZ\" pr status --worktree '$WT' >/dev/null 2>&1"

# The in-app PR workflow's headless seams (comment / review / diff) parse and
# surface in --help (the acting paths need gh + a real PR, so only parsing is
# hermetic here).
check "pr comment subcommand parses" \
  "\"\$SZ\" pr comment --help >/dev/null 2>&1"
check "pr review subcommand parses" \
  "\"\$SZ\" pr review --help >/dev/null 2>&1"
check "pr diff subcommand parses" \
  "\"\$SZ\" pr diff --help >/dev/null 2>&1"

# Hosts-as-resources CLI: list shows the seeded host; status renders an
# unprovisioned host; rm-cache refuses without --force and succeeds with it.
check "host list shows the seeded [host.*]" \
  "\"\$SZ\" host list | grep -q smoke-local"
check "host status renders an unprovisioned host" \
  "\"\$SZ\" host status smoke-local | grep -q unprovisioned"
check "host rm-cache refuses without --force" \
  "! \"\$SZ\" host rm-cache smoke-local >/dev/null 2>&1"
check "host rm-cache --force succeeds" \
  "\"\$SZ\" host rm-cache smoke-local --force >/dev/null 2>&1"

# Inbound tailnet discovery degrades cleanly with no usable tailscale client:
# non-zero exit, a message that NAMES the missing binary, and no panic. The
# client is the bogus [host_discovery.tailnet] tailscale_bin seeded above, so
# both checks hold whether or not the runner has a real tailscale on PATH.
check "host discover exits non-zero when the tailscale client is missing" \
  "! \"\$SZ\" host discover >/dev/null 2>&1"
# Capture, then grep -- NOT `thegn ... | grep`: under `set -o pipefail` the
# command's (expected, asserted above) non-zero exit fails the whole pipeline
# even when grep matches, so the piped form could never go green.
check "host discover names the missing client (no panic)" \
  "out=\$(\"\$SZ\" host discover 2>&1) || true
   printf '%s' \"\$out\" | grep -q 'not found on PATH' &&
     printf '%s' \"\$out\" | grep -q 'thegn-smoke-tailscale-xyz' &&
     ! printf '%s' \"\$out\" | grep -qi 'panicked'"
check "host.discover is a catalog row (read scope), CLI surface" \
  "\"\$SZ\" api list | grep -E '^host.discover' | grep -q 'read'"

# GOLDEN PATH (gated: needs podman + registry egress): a first provision does
# the work; the second must be a DB-only no-op that reports zero transfers
# (its event trail gains no new 'deliver' rows). TG_SMOKE_HOST_LIVE=1 enables.
if [[ ${TG_SMOKE_HOST_LIVE:-} == "1" ]] && command -v podman >/dev/null 2>&1; then
  check "host provision reaches ready (live)" \
    "\"\$SZ\" host provision smoke-local </dev/null"
  DBH="$XDG_STATE_HOME/thegn/thegn.db"
  delivers_before="$(sqlite3 "$DBH" "SELECT count(*) FROM host_events WHERE step='deliver'")"
  check "second host provision is a no-op (live)" \
    "\"\$SZ\" host provision smoke-local </dev/null"
  delivers_after="$(sqlite3 "$DBH" "SELECT count(*) FROM host_events WHERE step='deliver'")"
  check "second provision transferred nothing (golden path)" \
    "[[ '$delivers_before' -eq '$delivers_after' ]]"
else
  echo "  skip live host golden-path (set TG_SMOKE_HOST_LIVE=1 with podman + egress)"
fi

# ci (AV group): detection finds a seeded workflow file; runs/detect degrade
# gracefully with no remote/provider (exit 0, never crash).
mkdir -p "$WT/.github/workflows"
echo "on: push" >"$WT/.github/workflows/ci.yml"
check "ci detect finds the seeded GitHub Actions workflow" \
  "\"\$SZ\" ci detect --worktree '$WT' | grep -q 'GitHub Actions'"
check "ci runs degrades gracefully (exit 0)" \
  "\"\$SZ\" ci runs --worktree '$WT' >/dev/null 2>&1"

# list works against the DB (empty here is fine — must not error).
check "list runs without error" \
  "\"\$SZ\" list >/dev/null 2>&1"
check "recent runs without error" \
  "\"\$SZ\" recent >/dev/null 2>&1"

# ci log cache rows are bound to the provider context they were captured for
# (THE-543): with no provider known for this worktree, a seeded row is never
# served, a credential in it never leaks, and a miss never claims a cache
# source. WT comes from mktemp and contains no single quote.
if command -v sqlite3 >/dev/null 2>&1; then
  CIDB="$XDG_STATE_HOME/thegn/thegn.db"
  CIHEAD="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  sqlite3 "$CIDB" "INSERT OR REPLACE INTO ci_log_cache (worktree, run_id, job_id, job_name, head_sha, text, truncated, redacted, fetched_at) VALUES ('$WT', '7101', '7202', 'build', '$CIHEAD', 'smoke cached failure line' || char(10) || 'token=smoke-secret-value' || char(10), 0, 2, $(date +%s))"
  check "ci log withholds a cached entry when no provider context is known" \
    "! \"\$SZ\" ci log 7101 7202 --worktree '$WT' --json 2>/dev/null | grep -q '\"source\":\"cache\"'"
  check "ci log does not print unbound cached text" \
    "! \"\$SZ\" ci log 7101 7202 --worktree '$WT' 2>/dev/null | grep -q 'smoke cached failure line'"
  check "ci log re-redacts a cached credential on read" \
    "! \"\$SZ\" ci log 7101 7202 --worktree '$WT' --json | grep -q 'smoke-secret-value'"
  check "ci log never reports a cache source for an uncached job" \
    "! \"\$SZ\" ci log 7101 7203 --worktree '$WT' --json 2>/dev/null | grep -q '\"source\":\"cache\"'"
else
  echo "  skip ci log cache-first checks (sqlite3 not on PATH)"
fi

# ── CLI surface v2: wt/repo namespaces + headless lifecycle + --json ─────────
# Namespaced spellings mirror the (hidden but functional) legacy verbs.
check "wt list matches legacy list" \
  "[[ \"\$(\"\$SZ\" wt list)\" == \"\$(\"\$SZ\" list)\" ]]"
check "repo list matches legacy repos" \
  "[[ \"\$(\"\$SZ\" repo list)\" == \"\$(\"\$SZ\" repos)\" ]]"
check "repo recent matches legacy recent" \
  "[[ \"\$(\"\$SZ\" repo recent)\" == \"\$(\"\$SZ\" recent)\" ]]"

# Headless worktree lifecycle: create prints the path and registers in
# git + DB; removal cleans the checkout + DB rows and honors --delete-branch.
NP="$("$SZ" wt new smoke-cli --repo "$R")"
check "wt new prints an existing worktree path" "[[ -d '$NP' ]]"
# The hook records `$THEGN_BRANCH`, which is the REAL branch and so carries the
# configured `branch_prefix`. This asserted `grep -qx 'smoke-cli'` — a
# whole-line match against the bare name — so it had been failing since the
# prefix existed. Pin it to what git actually reports instead of hardcoding the
# prefix: that is the contract worth holding (hooks see the real branch), and it
# cannot rot the same way again.
check "wt new runs the pre-create hook" \
  "[[ \$(cat '$R/.thegn-smoke-pre-create') == \$(git -C '$NP' symbolic-ref --short HEAD) ]]"
check "wt new runs the post-create hook" "grep -qx 'post_create' '$NP/.thegn-smoke-post-create'"
check "wt new registered the branch in git" \
  "git -C '$R' worktree list --porcelain | grep -q 'smoke-cli'"
check "wt new appears in wt list" "\"\$SZ\" wt list | grep -q 'smoke-cli'"
NB="$(git -C "$NP" symbolic-ref --short HEAD)"
NJ="$("$SZ" wt new smoke-json --repo "$R" --json)"
check "wt new --json emits branch+path" "printf '%s' \"\$NJ\" | grep -q '\"branch\"'"
NJ_PATH="$(grep -o '"path":"[^"]*"' <<<"$NJ" | cut -d'"' -f4)"
check "wt rm by branch name removes the checkout" \
  "\"\$SZ\" wt rm '$NB' --force >/dev/null && [[ ! -d \$NP ]]"
check "wt rm keeps the branch by default" \
  "git -C '$R' rev-parse --verify --quiet 'refs/heads/$NB' >/dev/null"
check "wt rm --delete-branch drops the branch" \
  "\"\$SZ\" wt rm '$NJ_PATH' --delete-branch --force >/dev/null && \
   [[ -z \$(git -C '$R' branch --list '*smoke-json*') ]]"
check "wt rm unknown target exits 3" \
  "\"\$SZ\" wt rm no-such-thing --force >/dev/null 2>&1; [[ \$? -eq 3 ]]"

# A blocking pre-destroy failure is visible, while the existing --force
# override lets cleanup continue and still runs post-destroy.
NF="$("$SZ" wt new smoke-fail-hook --repo "$R")"
fail_rm_rc=0
fail_rm_out="$("$SZ" wt rm "$NF" --force 2>&1)" || fail_rm_rc=$?
if [[ $fail_rm_rc -eq 0 && ! -d $NF ]] &&
  grep -q 'pre_destroy: hook failed' <<<"$fail_rm_out"; then
  ok "forced teardown reports failed pre-destroy hook"
else
  bad "forced teardown reports failed pre-destroy hook"
fi
check "wt rm runs post-destroy after forced cleanup" \
  "grep -qx 'post_destroy' '$R/.thegn-smoke-post-destroy'"
if command -v sqlite3 >/dev/null 2>&1; then
  DBS="$XDG_STATE_HOME/thegn/thegn.db"
  check "wt rm cleaned the DB worktree rows" \
    "[[ \$(sqlite3 \"$DBS\" \"SELECT count(*) FROM worktrees WHERE worktree LIKE '%smoke-cli%'\") -eq 0 ]]"
  check "wt rm left no tab_groups rows" \
    "[[ \$(sqlite3 \"$DBS\" \"SELECT count(*) FROM tab_groups WHERE worktree LIKE '%smoke-cli%'\") -eq 0 ]]"
fi

# Programs (THE-33): group two repos, batch-create a feature across both, and
# verify the retry/attach path. `alpha` + `beta` under $TMP/code are the members.
"$SZ" program create smoke-proj >/dev/null
"$SZ" program assign smoke-proj "$TMP/code/alpha" >/dev/null
"$SZ" program assign smoke-proj "$TMP/code/beta" >/dev/null
check "program list --json reports the two members" \
  "[[ \$(\"\$SZ\" program list --json | grep -o '\"members\":2' | head -1) == '\"members\":2' ]]"
check "legacy project alias warns" \
  "\"\$SZ\" project list --json 2>&1 >/dev/null | grep 'use.*thegn program' >/dev/null"
check "program rm refuses a non-empty program without --force" \
  "! \"\$SZ\" program rm smoke-proj >/dev/null 2>&1"

# Batched create: one linked branch name, a worktree in each member repo.
# shellcheck disable=SC2034 # read by the `check` bodies below, which run under `eval`
PJ="$("$SZ" wt new cross-feat --program smoke-proj --json)"
check "wt new --program emits a per-member report" \
  "printf '%s' \"\$PJ\" | grep -q '\"branch\"' && printf '%s' \"\$PJ\" | grep -q '\"status\":\"created\"'"
check "batched create made the branch in alpha" \
  "[[ -n \$(git -C '$TMP/code/alpha' branch --list '*cross-feat*') ]]"
check "batched create made the branch in beta" \
  "[[ -n \$(git -C '$TMP/code/beta' branch --list '*cross-feat*') ]]"

# Re-run attaches: both members already have the branch → reported exists,
# exit 0 (idempotent retry-after-partial-failure recovery path).
check "re-running --project alias warns and attaches existing members" \
  "\"\$SZ\" wt new cross-feat --project smoke-proj --json 2>&1 | grep -q '\"status\":\"exists\"'"
check "re-running --project alias emits deprecation warning" \
  "\"\$SZ\" wt new cross-feat --project smoke-proj --json 2>&1 >/dev/null | grep 'use.*wt new --program' >/dev/null"

# Subset: --repos restricts creation to the named member(s) only.
# shellcheck disable=SC2034 # read by the `check` bodies below, which run under `eval`
PJ2="$("$SZ" wt new subset-feat --program smoke-proj --repos beta --json)"
check "wt new --program --repos restricts to the named subset" \
  "printf '%s' \"\$PJ2\" | grep -q '\"repo\":\"beta\"' && ! printf '%s' \"\$PJ2\" | grep -q '\"repo\":\"alpha\"'"
check "batched create did not touch the excluded member" \
  "[[ -z \$(git -C '$TMP/code/alpha' branch --list '*subset-feat*') ]]"

# Assign none unprojects; the project can then be deleted.
"$SZ" program assign none "$TMP/code/alpha" >/dev/null
"$SZ" program assign none "$TMP/code/beta" >/dev/null
check "program rm removes an emptied program" \
  "\"\$SZ\" program rm smoke-proj >/dev/null && ! \"\$SZ\" program list | grep -q smoke-proj"

# Repo map: `thegn map` builds a capped tree-sitter entity index from the git
# listing and renders a ranked, budgeted outline (no language server needed).
# Commit an entity-bearing file first (gpgsign off for hermetic signing-key-less
# runs). Inline crawl runs because the index is empty and no compositor owns it.
cat >"$R/mapfile.rs" <<'RS'
pub struct Widget {
    x: i32,
}
pub fn render_widget(w: &Widget) -> i32 {
    w.x
}
RS
git -C "$R" -c commit.gpgsign=false add mapfile.rs
git -C "$R" -c commit.gpgsign=false commit -q -m "add mapfile"
check "map lists an indexed entity" \
  "\"\$SZ\" map --worktree '$R' | grep -q 'render_widget'"
check "map ranks the struct (kind fallback) into the outline" \
  "\"\$SZ\" map --worktree '$R' | grep -q 'struct Widget'"
check "map --json emits rows with kind+name" \
  "\"\$SZ\" map --worktree '$R' --json | grep -q '\"name\":\"render_widget\"'"
check "map --json reports indexable files present" \
  "\"\$SZ\" map --worktree '$R' --json | grep -q '\"has_indexable_files\":true'"
check "map --file narrows to one file's outline" \
  "\"\$SZ\" map --worktree '$R' --file mapfile.rs | grep -q 'Widget'"

# Machine-readable output: one parseable JSON document per list surface.
check "list --json emits a JSON array" \
  "\"\$SZ\" list --json | head -c1 | grep -q '\['"
check "env list --json parses" \
  "\"\$SZ\" env list --json | head -c1 | grep -q '\['"
check "host list --json includes the seeded host" \
  "\"\$SZ\" host list --json | grep -q smoke-local"
check "disk --json emits a JSON array" \
  "\"\$SZ\" disk --json | head -c1 | grep -q '\['"
# Build lanes (THE-2279, THE-2284): a dry run inventories one checkout's
# target/lanes/ without removing anything; --apply reclaims only a lane whose
# own checkout, lock and recency still prove it idle, and keeps its sources.
mkdir -p "$R/target/lanes/smoke-lane/target/debug"
printf 'artifact' >"$R/target/lanes/smoke-lane/target/debug/artifact.bin"
check "wt disk --lanes inventories a build lane" \
  "\"\$SZ\" wt disk --lanes --worktree '$R' | grep -q 'smoke-lane'"
check "wt disk --lanes --json emits one object per lane" \
  "\"\$SZ\" wt disk --lanes --worktree '$R' --json | grep -q '\"lane\":\"smoke-lane\"'"
check "wt disk --lanes leaves lane contents alone" \
  "[[ -f '$R/target/lanes/smoke-lane/target/debug/artifact.bin' ]]"
check "wt disk --lanes --apply keeps a lane with no verified owner" \
  "\"\$SZ\" wt disk --lanes --worktree '$R' --apply >/dev/null && [[ -f '$R/target/lanes/smoke-lane/target/debug/artifact.bin' ]]"
# A lane with its own checkout, backdated past the activity window, is the one
# shape --apply may reclaim.
mkdir -p "$R/target/lanes/idle-lane/.git" "$R/target/lanes/idle-lane/target/debug"
printf 'ref: refs/heads/smoke-lane\n' >"$R/target/lanes/idle-lane/.git/HEAD"
printf '[package]\nname = "lane"\n' >"$R/target/lanes/idle-lane/Cargo.toml"
printf 'artifact' >"$R/target/lanes/idle-lane/target/debug/artifact.bin"
find "$R/target/lanes/idle-lane" -exec touch -t 200001010000 {} +
check "wt disk --lanes --apply reclaims a verified idle lane" \
  "\"\$SZ\" wt disk --lanes --worktree '$R' --apply | grep -q 'reclaimed.*idle-lane'"
check "wt disk --lanes --apply keeps the checkout sources" \
  "[[ -f '$R/target/lanes/idle-lane/Cargo.toml' && -f '$R/target/lanes/idle-lane/.git/HEAD' ]]"
check "wt disk --lanes --apply removed only the build output" \
  "[[ ! -e '$R/target/lanes/idle-lane/target' ]]"
check "wt disk --lanes --apply --json reports reclaimed bytes" \
  "\"\$SZ\" wt disk --lanes --worktree '$R' --apply --json | grep -q '\"reclaimed_bytes\"'"
check "wt disk --apply without --lanes is a usage error" \
  "! \"\$SZ\" wt disk --worktree '$R' --apply >/dev/null 2>&1"
rm -rf "$R/target"
check "share list --json parses" \
  "\"\$SZ\" share list --json | head -c1 | grep -q '\['"
check "forward list --json parses" \
  "\"\$SZ\" forward list --json | head -c1 | grep -q '\['"
check "repo list --json parses" \
  "\"\$SZ\" repo list --json | head -c1 | grep -q '\['"
check "ci runs --json degrades gracefully" \
  "\"\$SZ\" ci runs --worktree '$WT' --json 2>/dev/null | grep -q '\"reason\":\"no-provider\"'"

# Grouped help + shell completions.
check "--help shows the Projects & worktrees group" "\"\$SZ\" --help | grep -q 'Projects & worktrees:'"
check "--help shows the Forge group" "\"\$SZ\" --help | grep -q 'Forge:'"
check "setup appears in --help (onboarding wizard)" \
  "\"\$SZ\" --help | grep -q '^  setup '"
check "--help hides the legacy verbs" \
  "! \"\$SZ\" --help | grep -qE '^  (repos|recent) '"
# Completions (THE-36). The default output is a REGISTRATION SHIM whose body
# calls back into the binary on every <TAB> — so each check greps for that
# shell's own registration marker, not for command names (the whole point is
# that the script contains none).
check "completions bash emits a bash registration" \
  "\"\$SZ\" completions bash | grep -qE '^ *complete .* -F _clap_complete_thegn thegn$'"
check "completions zsh emits a zsh registration" \
  "\"\$SZ\" completions zsh | grep -q '^compdef _clap_dynamic_completer_thegn thegn$'"
check "completions fish emits a fish registration" \
  "\"\$SZ\" completions fish | grep -q '^complete .*--command thegn'"
# Every shim invokes the binary by NAME, never by the path it was generated
# from: the shipped scripts are produced in a Nix build sandbox / CI temp dir.
check "the shim calls thegn through PATH, not a build path" \
  "! \"\$SZ\" completions zsh | grep -q \"\$SZ\""
# The documented degradation path if the unstable clap APIs ever break.
check "completions zsh --static emits a self-contained compdef" \
  "\"\$SZ\" completions zsh --static | grep -q '^#compdef thegn'"
check "completions bash --static emits a self-contained script" \
  "\"\$SZ\" completions bash --static | grep -qi complete"

# --- a <TAB> creates NO state ------------------------------------------------
# The load-bearing check of the whole feature: pressing <TAB> on a machine that
# has never run thegn must not create the state dir, the DB, or a WAL sidecar.
# The DB is opened SQLITE_OPEN_READ_ONLY precisely so this holds; a regression
# to Db::open() (which mkdir's, WAL-ifies and migrates) fails here.
CTAB="$TMP/completion-empty"
mkdir -p "$CTAB"
check "a completion request against an empty state root exits 0" \
  "env XDG_STATE_HOME='$CTAB' _CLAP_COMPLETE_INDEX=3 COMPLETE=zsh \"\$SZ\" -- thegn wt rm '' >/dev/null 2>&1"
check "a completion request created no state" \
  "[[ -z \$(find '$CTAB' -mindepth 1 -print -quit) ]]"
check "a completion request printed nothing on stderr" \
  "[[ -z \$(env XDG_STATE_HOME='$CTAB' _CLAP_COMPLETE_INDEX=3 COMPLETE=zsh \"\$SZ\" -- thegn wt rm '' 2>&1 >/dev/null) ]]"
# Structure still completes with no state at all (clap answers from the tree).
check "a completion request completes subcommands with no state" \
  "env XDG_STATE_HOME='$CTAB' _CLAP_COMPLETE_INDEX=1 COMPLETE=zsh \"\$SZ\" -- thegn w | grep -q '^wt'"

# A word the shell hands over verbatim need not be valid UTF-8 — a latin-1 path
# is enough. `std::env::args()` PANICS on one, which used to print a Rust
# backtrace and exit 101; bash's and fish's shims (unlike zsh's) do not redirect
# stderr, so that landed on the user's prompt. A function, not an inline string:
# `check` eval's its argument and `$'\xff'` does not survive the round trip.
completion_survives_a_non_utf8_word() {
  local err rc
  err=$(env XDG_STATE_HOME="$CTAB" _CLAP_COMPLETE_INDEX=3 COMPLETE=bash \
    "$SZ" -- thegn wt rm $'/srv/caf\xe9/' 2>&1 >/dev/null)
  rc=$?
  [[ $rc -eq 0 && -z $err ]]
}
check "a non-UTF-8 word completes quietly instead of panicking" \
  completion_survives_a_non_utf8_word

# --- live values -------------------------------------------------------------
# The headline case: `wt rm <TAB>` names the worktrees still registered in the
# state DB at this point. This is the thing a static script can never do.
# Prefix-filtered to the worktrees dir, which also keeps the flags out of it —
# and asserted as "at least one, all under that dir" rather than against a
# hard-coded name, so it does not go stale when a check above adds or removes a
# worktree (the earlier `wt rm` checks already delete the ones they create).
check "completion offers real worktrees for 'wt rm'" \
  "_CLAP_COMPLETE_INDEX=3 COMPLETE=zsh \"\$SZ\" -- thegn wt rm '$TMP/wt/' \
     | grep -qE '^$TMP/wt/[^:]+'"
check "completion prefix-filters worktrees" \
  "[[ -z \$(_CLAP_COMPLETE_INDEX=3 COMPLETE=zsh \"\$SZ\" -- thegn wt rm /no-such-prefix/) ]]"
check "completion offers capability ids for 'api call'" \
  "_CLAP_COMPLETE_INDEX=3 COMPLETE=zsh \"\$SZ\" -- thegn api call worktrees. | grep -q '^worktrees.list'"
check "completion offers config keys for 'config set'" \
  "_CLAP_COMPLETE_INDEX=3 COMPLETE=zsh \"\$SZ\" -- thegn config set theme.acc | grep -q '^theme.accent'"
# The budget is honoured: an impossibly small one yields nothing rather than
# an error, a hang, or a backtrace.
check "an exhausted completion budget completes nothing, quietly" \
  "[[ -z \$(env THEGN_COMPLETE_BUDGET_MS=1 _CLAP_COMPLETE_INDEX=3 COMPLETE=zsh \"\$SZ\" -- thegn api call worktrees. 2>&1) ]]"

# A coarse ceiling as a CANARY, not a perf gate — wall-clock gates stay out of
# `just ci` per the repo's perf policy (CLAUDE.md). 300ms is ~6x the observed
# debug-build cost; it fires on a structural regression (a full config load, a
# DB migration, a subprocess), not on a slow machine.
# A function rather than an inline expression: `check` eval's its argument, and
# a `$(…)` in that string is a standoff between shfmt (which rewrites it to
# single quotes) and SC2016 (which then wants it expanded).
completion_under_300ms() {
  local start end
  start=$(date +%s%N)
  _CLAP_COMPLETE_INDEX=3 COMPLETE=zsh "$SZ" -- thegn wt rm '' >/dev/null 2>&1
  end=$(date +%s%N)
  [[ $(((end - start) / 1000000)) -lt 300 ]]
}
check "a completion request answers well under 300ms (canary)" completion_under_300ms

# open: workspace pointer + repo-name resolution (no TUI launch in smoke;
# the live-instance intent path is unit-tested in core + verified manually).
check "open --no-launch sets the active-workspace pointer" \
  "\"\$SZ\" open '$TMP/code/alpha' --no-launch >/dev/null"
check "open resolves a repo by basename" \
  "\"\$SZ\" open alpha --no-launch >/dev/null"
check "open unknown repo exits 3" \
  "\"\$SZ\" open no-such-repo --no-launch >/dev/null 2>&1; [[ \$? -eq 3 ]]"
# open --preset: validate against config, enqueue a NAME-ONLY launch intent.
check "open --preset unknown exits 3" \
  "\"\$SZ\" open alpha --preset no-such-preset --no-launch >/dev/null 2>&1; [[ \$? -eq 3 ]]"
check "open --preset dev is accepted" \
  "\"\$SZ\" open alpha --preset dev --no-launch >/dev/null 2>&1"
if command -v sqlite3 >/dev/null 2>&1; then
  check "open recorded alpha as the active workspace" \
    "sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \
       \"SELECT value FROM ui_state WHERE key='active_workspace'\" | grep -q alpha"
  check "open --preset enqueued a name-only launch_preset intent" \
    "sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \
       \"SELECT payload FROM intents WHERE kind='launch_preset'\" | grep -q '\"name\":\"dev\"'"
fi
# `open` is what writes the `repos` rows, so the repo-derived completion check
# lives here rather than up in the completions block.
check "completion offers real repos for 'open'" \
  "_CLAP_COMPLETE_INDEX=2 COMPLETE=zsh \"\$SZ\" -- thegn open '' | grep -q '^alpha'"

# Named execution environments: list the library and resolve one for a worktree.
check "env list reports the default env" \
  "\"\$SZ\" env list | grep -q 'default env:'"
check "env show resolves an environment for a worktree" \
  "\"\$SZ\" env show '$WT' | grep -q '^env:'"
check "env set/show round-trips a selection" \
  "\"\$SZ\" env set company-k8s '$WT' >/dev/null 2>&1 && \"\$SZ\" env show '$WT' >/dev/null 2>&1"
# The canonical `--worktree` flag form (the positionals above stay as the
# hidden back-compat spelling — see docs/cli.md "Worktree targeting").
check "env show accepts the canonical --worktree flag" \
  "\"\$SZ\" env show --worktree '$WT' | grep -q '^env:'"
# Round-trip: the flag-form WRITE must land on the SAME worktree a positional
# READ resolves (cross-checks that --worktree isn't silently dropped in favor of
# the cwd — `env set` exits 0 even when the selection is wrong, so assert the
# effect, not just the exit code). `env set` persists the selection unconditionally
# and the read preserves the requested name, so this leaves $WT carrying
# company-k8s exactly as the sandbox-argv check below documents.
check "env set --worktree lands the selection (flag-write / positional-read round-trip)" \
  "\"\$SZ\" env set company-k8s --worktree '$WT' >/dev/null 2>&1 && \"\$SZ\" env show '$WT' | grep -q company-k8s"
# Passing BOTH forms is a usage error: non-zero exit (no specific code promised).
check "env show refuses --worktree plus a positional (non-zero)" \
  "! \"\$SZ\" env show --worktree '$WT' '$WT' >/dev/null 2>&1"
# The conflict guard is per-verb (flatten site): spot-check a second verb.
check "placement explain refuses --worktree plus a positional (non-zero)" \
  "! \"\$SZ\" placement explain --worktree '$WT' '$WT' >/dev/null 2>&1"
# sandbox-argv takes the same flag and resolves like every other scoped verb.
# Target the repo root ($WT now carries the deliberately undefined company-k8s
# env selection, which launch_spec correctly refuses) and switch the seeded
# tailscale VPN off for this one call — its auth key is unset here by design.
check "sandbox-argv accepts the canonical --worktree flag" \
  "\"\$SZ\" --set sandbox.vpn.provider=none sandbox-argv --worktree '$R' | grep -q ."
# No-arg default resolution: with $THEGN_WORKTREE exported to the repo root, a
# flag-less sandbox-argv resolves to it (the shared chain, not the old raw cwd).
# Run from a scratch cwd to prove $THEGN_WORKTREE — not the cwd — wins.
check "sandbox-argv with no --worktree resolves via the THEGN_WORKTREE env" \
  "(cd / && THEGN_WORKTREE='$R' \"\$SZ\" --set sandbox.vpn.provider=none sandbox-argv | grep -q .)"

# ── merge queue (`merge` namespace, the fold-actor) ──────────────────────────
# Assign a worktree branch to the queue and drain it: a clean branch folds onto
# the target and lands (no agent needed). Exercises the CLI + DB round-trip.
check "merge list starts empty" \
  "\"\$SZ\" merge list | grep -qi 'empty'"
MP="$("$SZ" wt new smoke-merge --repo "$R")"
MB="$(git -C "$MP" symbolic-ref --short HEAD)"
echo hi >"$MP/smoke-merge.txt"
# This fresh fixture also contains ignored, generated agent assets. Track them
# here so the positive cleanup case has no uncommitted or ignored payload.
git -C "$MP" add -f -A && git -C "$MP" commit -q -m "smoke merge change"
check "merge add queues the worktree branch" \
  "\"\$SZ\" merge add '$MP' | grep -q 'queued'"
check "merge list shows the queued branch" \
  "\"\$SZ\" merge list | grep -q '$MB'"
if command -v sqlite3 >/dev/null 2>&1; then
  check "merge add wrote a queued row" \
    "[[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \
       \"SELECT count(*) FROM merge_queue WHERE branch='$MB' AND status='queued'\") -eq 1 ]]"
fi
# `merge rm` removes a queued entry by path; re-add so drain has work. The
# post-collection dismissal below also exercises a path that no longer exists.
check "merge rm deletes the entry by the same path" \
  "\"\$SZ\" merge rm '$MP' >/dev/null 2>&1"
# Flag-form twin: `merge rm` on a non-queued path exits non-zero, so it needs
# its own preceding add before the canonical `--worktree` removal.
check "merge add queues the branch again for the flag-form rm" \
  "\"\$SZ\" merge add '$MP' | grep -q 'queued'"
check "merge rm accepts the canonical --worktree flag" \
  "\"\$SZ\" merge rm --worktree '$MP' >/dev/null 2>&1"
check "merge add re-queues the branch after rm" \
  "\"\$SZ\" merge add '$MP' | grep -q 'queued'"
# A landing command keeps working after it prints its result line. `grep -q` exits at the first match and closes
# the pipe, which can end the command before it records the land: read all of its output instead.
check "merge drain lands the clean branch" \
  "\"\$SZ\" merge drain | grep 'landed' >/dev/null"
# No pipe into `grep -q` here: under pipefail it can exit at the first match and fail the check through git's SIGPIPE.
check "drain advanced the target to include the branch's commit" \
  "[[ -n \"\$(git -C '$R' log --oneline --grep='smoke merge change')\" ]]"
# Prove the shipped defaults can queue and land a branch without any config
# file or gate command. Use separate config/state roots so the earlier seeded
# smoke config and merge rows cannot affect this acceptance case.
DEFAULT_CONFIG="$TMP/default-config"
DEFAULT_STATE="$TMP/default-state"
DEFAULT_WT="$TMP/default-merge-wt"
default_config_thegn() {
  env XDG_CONFIG_HOME="$DEFAULT_CONFIG" XDG_STATE_HOME="$DEFAULT_STATE" "$@"
}
git -C "$R" worktree add -qb smoke-default-merge "$DEFAULT_WT" main
# The fresh state root has no database yet; let the CLI create it with its
# schema before registering the worktree row directly.
default_config_thegn "$SZ" merge list >/dev/null
sqlite3 "$DEFAULT_STATE/thegn/thegn.db" \
  "INSERT INTO worktrees(worktree,repo_path,branch,location) VALUES('$DEFAULT_WT','$R','smoke-default-merge','local')"
echo default >"$DEFAULT_WT/default-merge.txt"
git -C "$DEFAULT_WT" add default-merge.txt
git -C "$DEFAULT_WT" commit -q -m "smoke default merge"
check "default-config merge add queues without a config file" \
  "default_config_thegn \"\$SZ\" merge add '$DEFAULT_WT' | grep -q 'queued'"
# A plain Git linked checkout is not enough to prove the registry's repository
# and routing facts. An unregistered checkout is refused before a queue row is written.
DEFAULT_UNREGISTERED_WT="$TMP/default-unregistered-merge-wt"
git -C "$R" worktree add -qb smoke-default-unregistered-merge "$DEFAULT_UNREGISTERED_WT" main
check "default-config merge add refuses an unregistered worktree" \
  "! default_config_thegn \"\$SZ\" merge add '$DEFAULT_UNREGISTERED_WT' >/dev/null 2>&1 && [[ \$(sqlite3 \"$DEFAULT_STATE/thegn/thegn.db\" \"SELECT count(*) FROM merge_queue WHERE worktree='$DEFAULT_UNREGISTERED_WT'\") -eq 0 ]]"
# Queue admission succeeds, then integration must fail closed without a gate
# command or a matching trusted attestation, leaving the target untouched.
set +e
default_integrate_out="$(default_config_thegn "$SZ" integrate --yes 2>&1)"
default_integrate_rc=$?
set -e
check "default-config integrate holds without a gate or trusted attestation" \
  "[[ \$default_integrate_rc -ne 0 ]] && grep -q 'requires a matching trusted attestation' <<<\"\$default_integrate_out\""
check "default-config integrate did not advance the target" \
  "[[ -z \"\$(git -C '$R' log --oneline --grep='smoke default merge')\" ]]"
# organize_folders + on_landed = "expire" are on by default: a clean land KEEPS
# the merged worktree and its branch, filed into merged_folder, until the
# merged_ttl_secs grace period is up. The worktree directory holds gitignored
# state that exists nowhere else, so landing must not be what deletes it.
check "clean land keeps the merged worktree during its grace period" \
  "[[ -d '$MP' ]]"
check "clean land keeps the merged branch during its grace period" \
  "[[ -n \$(git -C '$R' branch --list '$MB') ]]"
check "the landed row survives as the grace-period clock" \
  "[[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \
     \"SELECT count(*) FROM merge_queue WHERE branch='$MB' AND status='landed'\") -eq 1 ]]"
# A sweep before the period is up must collect nothing — the default ttl is a
# week, and an expiry that fires early is the bug the grace period exists to stop.
check "sweep leaves a worktree that is not yet due" \
  "\"\$SZ\" merge sweep | grep -q 'Nothing to sweep' && [[ -d '$MP' ]]"
# --force ignores the clock, never real user work. Ignored build state IS
# collected once the period is up (THE-686): the grace period exists *because*
# the directory holds gitignored state, so refusing forever made
# merged_ttl_secs and on_landed="expire" dead configuration.
# This fixture is local-only. The minimal PATH deliberately tests the no-runtime
# branch; it is not a workaround for an installed runtime on the developer's
# machine. The Docker shim below covers that installed-runtime branch.
mkdir -p "$TMP/sweep-bin"
for tool in git sh od tr; do
  ln -s "$(command -v "$tool")" "$TMP/sweep-bin/$tool"
done
sweep_fixture() {
  PATH="$TMP/sweep-bin" "$SZ" --set sandbox.enabled=false \
    --set sandbox.vpn.provider=none merge sweep "$@"
}
# Capture the complete report before matching it. This keeps a future refusal
# reason visible when a check fails instead of letting a pipe consume it.
sweep_has() {
  local pattern=$1 output="$TMP/sweep-output"
  shift
  if ! sweep_fixture "$@" >"$output" 2>&1; then
    cat "$output" >&2
    return 1
  fi
  if ! grep "$pattern" "$output" >/dev/null; then
    cat "$output" >&2
    return 1
  fi
}
# ttl=1, NOT 0: `merge_sweep::due` treats `merged_ttl_secs = 0` as indefinite
# retention and returns no entries, even with --force. With ttl=1 a row is
# genuinely due one second after landing, which is what `sweep_due_expired` waits for.
sweep_fixture_due() {
  PATH="$TMP/sweep-bin" "$SZ" --set sandbox.enabled=false \
    --set sandbox.vpn.provider=none --set merge_queue.merged_ttl_secs=1 \
    merge sweep "$@"
}
# A sweep with no --force, on a row that really has expired.
sweep_due_expired() {
  sleep 2
  sweep_due_has "$@"
}
sweep_due_has() {
  local pattern=$1 output="$TMP/sweep-output"
  shift
  if ! sweep_fixture_due "$@" >"$output" 2>&1; then
    cat "$output" >&2
    return 1
  fi
  if ! grep "$pattern" "$output" >/dev/null; then
    cat "$output" >&2
    return 1
  fi
}
sweep_due_refuses() {
  local pattern=$1 output="$TMP/sweep-output"
  shift
  if sweep_fixture_due "$@" >"$output" 2>&1; then
    cat "$output" >&2
    return 1
  fi
  if ! grep "$pattern" "$output" >/dev/null; then
    cat "$output" >&2
    return 1
  fi
}
sweep_due_expired_refuses() {
  sleep 2
  sweep_due_refuses "$@"
}
# Untracked, NON-ignored content is real work: never swept, with or without
# --force. This is the protection that matters, and it was previously untested —
# the old case asserted it for ignored files instead, which is what THE-686
# changes.
printf 'keep-me\n' >"$MP/.smoke-sweep-untracked"
check "sweep --force preserves untracked non-ignored work" \
  "sweep_has 'edited since landing' --force && [[ -d '$MP' ]] \
     && [[ \$(cat '$MP/.smoke-sweep-untracked') == keep-me ]]"
check "sweep --force retires the edited landed queue row" \
  "[[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \
     \"SELECT count(*) FROM merge_queue WHERE branch='$MB' AND status='landed'\") -eq 0 ]]"
rm -- "$MP/.smoke-sweep-untracked"
# Use a separate landed fixture for the ignored-only case. The first fixture's
# forced dirty sweep intentionally retired its queue row while keeping its
# worktree, so it cannot also exercise physical collection and the branch hold.
MP_IGNORED="$("$SZ" wt new smoke-merge-ignored --repo "$R")"
MB_IGNORED="$(git -C "$MP_IGNORED" symbolic-ref --short HEAD)"
echo ignored-only merge change >"$MP_IGNORED/smoke-merge-ignored.txt"
git -C "$MP_IGNORED" add -f -A && git -C "$MP_IGNORED" commit -q -m "smoke ignored-only merge change"
check "merge add queues the ignored-only fixture" \
  "\"\$SZ\" merge add '$MP_IGNORED' | grep -q 'queued'"
check "merge drain lands the ignored-only fixture" \
  "\"\$SZ\" merge drain | grep 'landed' >/dev/null"
# Ignored-only build state is discarded, and the report says so, so an operator
# can see which worktrees lost a warm target.
printf '/.smoke-sweep-ignored\n' >>"$(git -C "$MP_IGNORED" rev-parse --git-path info/exclude)"
printf 'build-output\n' >"$MP_IGNORED/.smoke-sweep-ignored"
check "sweep fixture contains ignored work" \
  "git -C '$MP_IGNORED' check-ignore -q .smoke-sweep-ignored"
check "sweep --force discards ignored build state and removes the worktree" \
  "sweep_has 'discarded build state' --force && [[ ! -d '$MP_IGNORED' ]]"
# Physical collection deliberately retains the branch and an explicit cleanup
# hold (THE-596); branch deletion cannot atomically prove the ref type yet.
check "sweep --force retains the merged branch for explicit cleanup" \
  "[[ -n \$(git -C '$R' branch --list '$MB_IGNORED') ]]"
check "sweep records the retained branch cleanup hold" \
  "[[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \
     \"SELECT count(*) FROM merge_queue WHERE branch='$MB_IGNORED' AND status='landed' AND error_detail='thegn-cleanup-hold:v1:branch-retained'\") -eq 1 ]]"
check "explicit queue dismissal clears the collected fixture hold" \
  "\"\$SZ\" merge rm --worktree '$MP_IGNORED' >/dev/null && [[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT count(*) FROM merge_queue WHERE branch='$MB_IGNORED'\") -eq 0 ]]"

# THE-692: the canonical one-shot land path must enter the same landed-row
# lifecycle as `merge drain`, including the already-landed/UpToDate retry path.
LM="$("$SZ" wt new smoke-manual-land --repo "$R")"
LB="$(git -C "$LM" symbolic-ref --short HEAD)"
printf 'manual land\n' >"$LM/manual-land.txt"
git -C "$LM" -c commit.gpgsign=false add -A
git -C "$LM" -c commit.gpgsign=false commit -q -m "smoke manual land"
check "thegn land records the manual landed row" \
  "\"\$SZ\" land --worktree '$LM' | grep 'landed' >/dev/null"
# shellcheck disable=SC2034 # read by the check body below through eval
manual_land_roster="$("$SZ" dispatch list --json)"
check "manual land records exactly one dispatch roster row" \
  "printf '%s' \"\$manual_land_roster\" | python3 -c 'import json,sys; rows=json.load(sys.stdin); assert len(rows) == 1, rows; assert rows[0][\"issue_id\"].startswith(\"local:${LB//\//-}\"), rows'"
LM_OID="$(git -C "$R" rev-parse main)"
check "manual land records the exact fold OID and target" \
  "[[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT status || '|' || target_branch || '|' || result_oid FROM merge_queue WHERE branch='$LB'\") == 'landed|main|$LM_OID' ]]"
check "manual land keeps the worktree and branch during its grace period" \
  "[[ -d '$LM' ]] && [[ -n \$(git -C '$R' branch --list '$LB') ]]"
LM_UPDATED_AT="$(sqlite3 "$XDG_STATE_HOME/thegn/thegn.db" "SELECT updated_at FROM merge_queue WHERE branch='$LB'")"
check "a second manual land leaves the landed row and grace clock untouched" \
  "\"\$SZ\" land --worktree '$LM' | grep 'already in' >/dev/null && [[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT updated_at FROM merge_queue WHERE branch='$LB'\") == '$LM_UPDATED_AT' ]]"
# The case above proves UpToDate does not DISTURB an existing row. This proves
# UpToDate CREATES a missing one, which is the only thing that can repair a
# worktree landed before this fix existed — on the machine this issue came from,
# 33 of 47 registered worktrees were in exactly that state. Delete the row to
# simulate one, then land again: the branch is already in the target, so the
# outcome is UpToDate and the row must come back with the same identity.
sqlite3 "$XDG_STATE_HOME/thegn/thegn.db" "DELETE FROM merge_queue WHERE branch='$LB'"
check "the pre-fix state really has no landed row" \
  "[[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT count(*) FROM merge_queue WHERE branch='$LB'\") -eq 0 ]]"
check "a second manual land recreates a missing landed row from UpToDate" \
  "\"\$SZ\" land --worktree '$LM' | grep 'already in' >/dev/null && [[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT status || '|' || target_branch || '|' || result_oid FROM merge_queue WHERE branch='$LB'\") == 'landed|main|$LM_OID' ]]"

# Landing the repo root itself must never record a row: there is no worktree to
# expire, and a row would make the sweep consider the canonical checkout.
check "landing the repo root records no row" \
  "\"\$SZ\" land --worktree '$R' >/dev/null 2>&1; [[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT count(*) FROM merge_queue WHERE worktree='$R'\") -eq 0 ]]"

check "manual landed worktree is swept after the real TTL" \
  "sweep_due_expired 'swept' && [[ ! -d '$LM' ]]"

# THE-690: an installed Docker/Podman binary must be queried for actual mount
# ownership, not treated as permanent evidence that every merged worktree is
# still in use. The shim speaks the exact bounded ps/inspect dialect used by
# merge_cleanup and never reaches a host runtime or daemon.
cat >"$TMP/sweep-bin/docker" <<'EOF'
#!/bin/sh
set -eu
# The inspect format prints each mount source as hex (`%x`).
hex() { printf '%s' "$1" | od -An -v -tx1 | tr -d ' \n'; }
case "$1" in
  ps) printf '%s\n' 0123456789abcdef ;;
  inspect)
    case "${THEGN_SMOKE_OCI_MODE:-garbage}" in
      unrelated) printf 'mount:%s\nend\n' "$(hex "${THEGN_SMOKE_OCI_UNRELATED:?}")" ;;
      owned) printf 'mount:%s\nend\n' "$(hex "${THEGN_SMOKE_OCI_TARGET:?}/subdir")" ;;
      nonzero) printf '%s\n' 'fake inspect failure' >&2; exit 42 ;;
      hang) /bin/sleep 6 ;;
      garbage) printf '%s\n' garbage ;;
      *) exit 64 ;;
    esac
    ;;
  *) exit 64 ;;
esac
EOF
chmod 755 "$TMP/sweep-bin/docker"
mkdir -p "$TMP/oci-unrelated"
seed_sweep_case() {
  local name=$1 worktree
  worktree="$("$SZ" wt new "$name" --repo "$R")"
  printf '%s\n' "smoke-$name" >"$worktree/$name.txt"
  git -C "$worktree" add -f -A
  git -C "$worktree" commit -q -m "smoke $name"
  "$SZ" merge add "$worktree" >/dev/null
  "$SZ" merge drain >/dev/null
  printf '%s\n' "$worktree"
}

OCI_UNRELATED_MP="$(seed_sweep_case oci-unrelated)"
check "installed Docker with unrelated mounts lets the sweep collect" \
  "THEGN_SMOKE_OCI_MODE=unrelated THEGN_SMOKE_OCI_UNRELATED='$TMP/oci-unrelated' sweep_due_has 'swept' --force && [[ ! -d '$OCI_UNRELATED_MP' ]]"

# The same case WITHOUT --force, which is the one an operator actually hits: an
# installed runtime, containers that mount something else, and a worktree long
# past its TTL. `sweep_fixture_due` sets merged_ttl_secs=0, so the row is due on
# the clock and needs no override. This is the assertion THE-690 exists for —
# every other OCI case here passed --force, so none of them proved an ordinary
# sweep collects.
OCI_UNRELATED_DUE_MP="$(seed_sweep_case oci-unrelated-due)"
check "installed Docker with unrelated mounts collects on the clock alone" \
  "THEGN_SMOKE_OCI_MODE=unrelated THEGN_SMOKE_OCI_UNRELATED='$TMP/oci-unrelated' sweep_due_expired 'swept' && [[ ! -d '$OCI_UNRELATED_DUE_MP' ]]"

# A query refusal must also hold without --force, not only with it.
OCI_BAD_DUE_MP="$(seed_sweep_case oci-garbage-due)"
check "Docker garbage output is a refusal on the clock alone" \
  "THEGN_SMOKE_OCI_MODE=garbage THEGN_SMOKE_OCI_TARGET='$OCI_BAD_DUE_MP' sweep_due_expired_refuses 'could not be queried' && [[ -d '$OCI_BAD_DUE_MP' ]]"

# And the no-runtime branch must collect on the clock alone too. `sweep_fixture_due`
# fixes PATH internally, so hide the shim rather than trying to override it, and
# put it back for the cases below.
mv "$TMP/sweep-bin/docker" "$TMP/docker-shim-hidden"
OCI_NONE_DUE_MP="$(seed_sweep_case oci-none-due)"
check "no installed runtime collects on the clock alone" \
  "sweep_due_expired 'swept' && [[ ! -d '$OCI_NONE_DUE_MP' ]]"
mv "$TMP/docker-shim-hidden" "$TMP/sweep-bin/docker"

OCI_OWNED_MP="$(seed_sweep_case oci-owned)"
mkdir -p "$OCI_OWNED_MP/subdir"
check "Docker mount at the worktree keeps it without --force" \
  "THEGN_SMOKE_OCI_MODE=owned THEGN_SMOKE_OCI_TARGET='$OCI_OWNED_MP' sweep_due_expired_refuses 'may own the worktree' && [[ -d '$OCI_OWNED_MP' ]]"
check "Docker mount at the worktree keeps it with --force" \
  "THEGN_SMOKE_OCI_MODE=owned THEGN_SMOKE_OCI_TARGET='$OCI_OWNED_MP' sweep_due_refuses 'may own the worktree' --force && [[ -d '$OCI_OWNED_MP' ]]"

for mode in nonzero garbage hang; do
  OCI_BAD_MP="$(seed_sweep_case "oci-$mode")"
  check "Docker $mode is a query refusal, not proof of no ownership" \
    "THEGN_SMOKE_OCI_MODE='$mode' THEGN_SMOKE_OCI_TARGET='$OCI_BAD_MP' sweep_due_refuses 'could not be queried' --force && [[ -d '$OCI_BAD_MP' ]]"
done

# `--json` must emit EXACTLY one document on every path. The empty queue is the
# case a cron/CI loop hits most often, and it used to print prose ("Nothing to
# drain.") with no JSON at all.
check "merge drain --json emits JSON on the empty queue" \
  "\"\$SZ\" merge drain --json 2>/dev/null | python3 -c 'import json,sys; json.load(sys.stdin)'"

# ── PR queue (`pr queue`, team mode) ────────────────────────────────────────
# No forge is reachable in the smoke env, so this covers the CLI contract that
# does NOT need one: the disabled-by-default guard, the DB round-trip through
# `list`/`clear`, and the `--json` shapes. The classify/decide logic that needs
# a live PR is unit-tested in `thegn_core::pr_queue` instead.
check "pr queue refuses while disabled, naming the key to set" \
  "! \"\$SZ\" pr queue list >/dev/null 2>&1"
# Capture the output so the message check works under `set -e`/pipefail even
# though the command is expected to fail (same idiom as the share guard below).
check "pr queue's refusal names the key to set" \
  "out=\$(\"\$SZ\" pr queue list 2>&1) || printf '%s' \"\$out\" | grep -q 'pr_queue'"
PRQ="--set pr_queue.enabled=true"
check "pr queue list starts empty once enabled" \
  "\"\$SZ\" $PRQ pr queue list | grep -qi 'empty'"
check "pr queue list --json emits JSON on the empty queue" \
  "\"\$SZ\" $PRQ pr queue list --json 2>/dev/null | python3 -c 'import json,sys; json.load(sys.stdin)'"
check "pr queue status --json emits JSON on the empty queue" \
  "\"\$SZ\" $PRQ pr queue status --json 2>/dev/null | python3 -c 'import json,sys; json.load(sys.stdin)'"
check "pr queue drain --json emits JSON on the empty queue" \
  "\"\$SZ\" $PRQ pr queue drain --json 2>/dev/null | python3 -c 'import json,sys; json.load(sys.stdin)'"
check "pr queue clear is a no-op on an empty queue, not an error" \
  "\"\$SZ\" $PRQ pr queue clear | grep -q '0 removed'"
# `add` needs a real PR, so it must fail cleanly (not panic) with none.
check "pr queue add reports there is no pull request rather than crashing" \
  "! \"\$SZ\" $PRQ pr queue add >/dev/null 2>&1"
# The schema migration created the table on this fresh DB.
if command -v sqlite3 >/dev/null 2>&1; then
  check "the pr_queue table exists after migration" \
    "[[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \
       \"SELECT count(*) FROM sqlite_master WHERE type='table' AND name='pr_queue'\") -eq 1 ]]"
fi

# An unrunnable gate is an ENVIRONMENT failure, not a verdict about the branch:
# it must record `gate_error` (never `gate_failed`/"breaks build") and must not
# dispatch the fixing agent — which would set a coding model loose on source
# code in response to `command not found`.
GP="$("$SZ" wt new smoke-gate --repo "$R")"
GB="$(git -C "$GP" symbolic-ref --short HEAD)"
echo hi >"$GP/smoke-gate.txt"
git -C "$GP" add -A && git -C "$GP" commit -q -m "smoke gate change"
"$SZ" merge add "$GP" >/dev/null 2>&1
AGENT_MARK="$XDG_STATE_HOME/agent-fired"
# gate_sandbox=off: this checks the host gate's spawn error; the sealed default
# would hold the row when no container runtime is present.
GATE_DRAIN_OUTPUT="$("$SZ" --set merge_queue.gate_on=true \
  --set merge_queue.gate_sandbox=off \
  --set merge_queue.gate_command=definitely-not-a-real-binary \
  --set merge_queue.conflict_handoff=agent \
  --set "merge_queue.agent_command=touch $AGENT_MARK" \
  merge drain 2>&1)"
check "an unrunnable gate is reported as gate_error, not a build verdict" \
  gate_drain_output_is_error
check "the queue row records gate_error with the real spawn reason" \
  "\"\$SZ\" merge list --json | python3 -c 'import json,sys; rows=json.load(sys.stdin); row=next(r for r in rows if r[\"branch\"] == \"$GB\"); detail=row[\"error_detail\"] or \"\"; headline=detail.splitlines()[0] if detail else \"\"; assert row[\"status\"] == \"gate_error\"; assert headline == \"gate command not found (exit 127)\" or headline == \"gate command could not be started with process containment: No such file or directory (os error 2)\", repr(headline)'"
check "an unrunnable gate never dispatches the fixing agent" \
  "[[ ! -e '$AGENT_MARK' ]]"
# The row must show the target the run actually folded into, not the one frozen
# at enqueue time (two different targets used to be shown for one operation).
check "merge list shows the run's effective target" \
  "\"\$SZ\" merge list | grep -q '$GB'"
# Per-repo `[merge_queue]`: the whole table used to be global-only, so a repo
# whose gate or integration branch differed from the user's defaults could only
# be handled with `--set` flags on every invocation. THE-515: a trusted overlay
# must carry an explicit absolute `repo_path`; basename-only blocks are refused.
WSLUG="$(basename "$R")"
cat >>"$XDG_CONFIG_HOME/thegn/config.toml" <<EOF

[workspace.$WSLUG]
repo_path = "$R"
merge_queue.target_branch = "smoke-target"
EOF
check "a [workspace.<slug>] block refines merge_queue for that repo" \
  "[[ \$(\"\$SZ\" config explain merge_queue.target_branch --repo '$R' --json | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"value\"])') == 'smoke-target' ]]"
# The seeded table above is the DEPRECATED `[workspace.<slug>]` spelling, which
# is exactly what makes this worth asserting: the alias must resolve *and* be
# reported under the canonical layer name. `config explain` says `project` since
# the workspace→project rename; this line still grepped for "workspace" and had
# been failing ever since. (The deprecation notice does say "workspace", but it
# goes to stderr, so it never satisfied a stdout-only grep either.)
check "config explain names the project layer as the origin" \
  "\"\$SZ\" config explain merge_queue.target_branch --repo '$R' | grep -q 'project .\\[project\\.$WSLUG\\]'"
# Trim it again so the rest of the merge checks see the plain global config.
python3 - "$XDG_CONFIG_HOME/thegn/config.toml" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
i = s.rindex("[workspace.")
open(p, "w").write(s[:i])
PYEOF

# `merge retry` re-arms a blocked row (the CLI twin of the panel's `r`), and is
# a distinct non-zero outcome when there is nothing to re-arm.
check "merge retry re-queues a blocked row" \
  "\"\$SZ\" merge retry --worktree '$GP' | grep -qi 're-queued'"
check "merge retry on an unqueued path exits non-zero" \
  "! \"\$SZ\" merge retry --worktree '$R' >/dev/null 2>&1"
"$SZ" merge rm --worktree "$GP" >/dev/null 2>&1 || true

# ── placement engine ─────────────────────────────────────────────────────────
# Engine OFF (the default): the dry-run reports passthrough and no state is
# written — the byte-compatibility invariant's shell-visible face.
check "placement plan reports passthrough while the engine is off" \
  "\"\$SZ\" placement plan '$R' | grep -q 'engine off'"
check "placement plan accepts the canonical --worktree flag" \
  "\"\$SZ\" placement plan --worktree '$R' | grep -q 'engine off'"
check "placement list renders the seeded host (unknown size)" \
  "\"\$SZ\" placement list | grep -q 'smoke-local'"
check "placement events is empty while the engine is off" \
  "\"\$SZ\" placement events | grep -q 'no placement decisions'"
# Engine ON with a declared-capacity host: the broker's dry-run is
# deterministic — an unprobed host can't pack (no known runtime), so `auto`
# falls back to a dedicated placement on the empty box.
cat >>"$XDG_CONFIG_HOME/thegn/config.toml" <<EOF

[host.pool-box]
reach = "local"
install_runtime = "never"
volumes = []
capacity = { cpu = "8", memory = "16g" }

[placement]
enabled = true
EOF
check "placement plan decides deterministically with the engine on" \
  "\"\$SZ\" placement plan '$R' --json | grep -q '\"decision\": \"dedicated\"'"
check "placement plan explains every candidate" \
  "\"\$SZ\" placement plan '$R' --json | grep -q 'trust_class'"
# The dry-run must be side-effect free: no reservation, no event.
check "placement plan writes no decision events" \
  "\"\$SZ\" placement events | grep -q 'no placement decisions'"
# Draining parks a host out of every lane: the plan flips to the other box.
check "host drain excludes the host from placement candidates" \
  "\"\$SZ\" host drain pool-box >/dev/null 2>&1 && \"\$SZ\" placement plan '$R' --json | grep -q 'draining'"
check "drained host refuses new provisioning" \
  "! \"\$SZ\" host provision pool-box </dev/null >/dev/null 2>&1"
# Compute spend ledger: caps set/read + kill-switch round-trip.
check "placement budget sets and reads a cap" \
  "\"\$SZ\" placement budget --set-limit 25 | grep -q '25.00'"
check "placement budget kill-switch round-trips" \
  "\"\$SZ\" placement budget --kill | grep -q 'killed: true' && \"\$SZ\" placement budget --unkill | grep -q 'killed: false'"

# ── ingress sharing (`[share]`) ──────────────────────────────────────────────
# The config parses (all provider sub-tables, exercised by validate above).
check "share config round-trips through config show" \
  "\"\$SZ\" config show | grep -q 'allow_public'"
check "share list runs without error" \
  "\"\$SZ\" share list >/dev/null 2>&1"

# Stubbed providers exercise the subprocess seam: `frpc`/`dumbpipe` on a private
# PATH stand in for the real binaries (each prints its line, then idles).
SHBIN="$TMP/shbin"
mkdir -p "$SHBIN"
cat >"$SHBIN/frpc" <<'STUB'
#!/usr/bin/env bash
echo "frpc started: $*"; sleep 30
STUB
cat >"$SHBIN/dumbpipe" <<'STUB'
#!/usr/bin/env bash
echo "to connect, use: dumbpipe connect-tcp TICKET123" >&2; sleep 30
STUB
chmod +x "$SHBIN/frpc" "$SHBIN/dumbpipe"

# frp: config-derived https subdomain URL + a materialized frpc.toml.
cat >"$TMP/share-frp.toml" <<EOF
[share]
provider = "frp"
[share.frp]
server_addr = "frps.example.com"
subdomain_host = "share.example.com"
EOF
PATH="$SHBIN:$PATH" "$SZ" --config "$TMP/share-frp.toml" share start 3000 --worktree "$WT" \
  >"$TMP/frp.out" 2>&1 &
FRP_PID=$!
for _ in $(seq 1 60); do
  if grep -q '→' "$TMP/frp.out" 2>/dev/null; then break; fi
  sleep 0.1
done
check "share frp derives the per-worktree https URL" \
  "grep -q 'https://feature-3000.share.example.com' '$TMP/frp.out'"
check "share frp materializes frpc.toml in the state dir" \
  "ls $XDG_STATE_HOME/thegn/share/*/frpc.toml >/dev/null 2>&1"
kill "$FRP_PID" 2>/dev/null || true
wait "$FRP_PID" 2>/dev/null || true

# iroh: scrape the dumbpipe ticket into a copyable connect command.
printf '[share]\nprovider = "iroh"\n' >"$TMP/share-iroh.toml"
PATH="$SHBIN:$PATH" "$SZ" --config "$TMP/share-iroh.toml" share start 3001 --worktree "$WT" \
  >"$TMP/iroh.out" 2>&1 &
IROH_PID=$!
for _ in $(seq 1 60); do
  if grep -q '→' "$TMP/iroh.out" 2>/dev/null; then break; fi
  sleep 0.1
done
check "share iroh scrapes the dumbpipe ticket into a connect command" \
  "grep -q 'dumbpipe connect-tcp TICKET123' '$TMP/iroh.out'"
kill "$IROH_PID" 2>/dev/null || true
wait "$IROH_PID" 2>/dev/null || true

# allow_public safety guard: a public share is refused unless opted in.
cat >"$TMP/share-guard.toml" <<EOF
[share]
provider = "frp"
allow_public = false
[share.frp]
server_addr = "x"
subdomain_host = "y"
EOF
# A refused public share exits non-zero (misuse a script must detect) AND names
# the reason. Capture output so the message check works under `set -e`/pipefail
# even though the command is expected to fail.
check "share allow_public guard refuses public shares" \
  "out=\$(\"\$SZ\" --config '$TMP/share-guard.toml' share start 3000 --worktree '$WT' 2>&1) || printf '%s' \"\$out\" | grep -q 'public sharing is disabled'"

# Intent-first reach mapping: `--reach peer` resolves to the iroh provider.
cat >"$TMP/share-reach.toml" <<EOF
[share]
public = "frp"
team   = "tailscale"
peer   = "iroh"
[share.frp]
server_addr = "frps.example.com"
subdomain_host = "share.example.com"
EOF
PATH="$SHBIN:$PATH" "$SZ" --config "$TMP/share-reach.toml" share start 3002 --reach peer \
  --worktree "$WT" >"$TMP/reach.out" 2>&1 &
REACH_PID=$!
for _ in $(seq 1 60); do
  if grep -q '→' "$TMP/reach.out" 2>/dev/null; then break; fi
  sleep 0.1
done
check "share --reach peer resolves to the iroh provider" \
  "grep -q 'dumbpipe connect-tcp' '$TMP/reach.out'"
kill "$REACH_PID" 2>/dev/null || true
wait "$REACH_PID" 2>/dev/null || true

# An invalid reach is rejected: exit non-zero (misuse) with a message naming it.
check "share rejects an invalid --reach value" \
  "out=\$(\"\$SZ\" --config '$TMP/share-reach.toml' share start 3000 --reach bogus --worktree '$WT' 2>&1) || printf '%s' \"\$out\" | grep -q 'reach'"

# ── auto port forwarding (`[forward]`) ───────────────────────────────────────
# Config round-trips (the [forward] block parses + serializes) and the
# inspection CLI runs. Forwarding itself is driven by the live compositor's
# detector, so the bring-up path is exercised by the host unit tests + a
# live container check (below, guarded on podman); here we cover the CLI seam.
check "forward config round-trips through config show" \
  "\"\$SZ\" config show | grep -q 'open_on_detect'"
check "forward list runs and reports an empty set" \
  "\"\$SZ\" forward list 2>&1 | grep -q 'no forwards'"

# Seed a forward record and assert `forward list` renders the mapping + URL
# (exercises Db::upsert/list_forwards through the CLI read path).
if command -v sqlite3 >/dev/null 2>&1; then
  FDB="$XDG_STATE_HOME/thegn/thegn.db"
  "$SZ" forward list >/dev/null 2>&1 || true # ensure the DB + schema exist
  sqlite3 "$FDB" \
    "INSERT INTO forwards(worktree,container_port,host_port,url,created_at)
     VALUES('$WT',3000,8001,'http://127.0.0.1:8001',0);"
  check "forward list shows a remapped forward (container → host)" \
    "\"\$SZ\" forward list 2>&1 | grep -q '3000 → 8001'"
  check "forward list shows the preview URL" \
    "\"\$SZ\" forward list 2>&1 | grep -q 'http://127.0.0.1:8001'"
  check "forward stop removes the recorded forward" \
    "\"\$SZ\" forward stop 3000 --worktree '$WT' >/dev/null 2>&1 && ! \"\$SZ\" forward list 2>&1 | grep -q '3000 → 8001'"
else
  echo "  skip forward DB checks (sqlite3 not on PATH)"
fi

# v5 → v6 layout migration: seed a legacy flat tab_layout (pages as " ·N" name
# suffixes) into the state DB, open it once, and assert it transformed into
# worktree groups (tabs-within-a-worktree) with the legacy table dropped.
if command -v sqlite3 >/dev/null 2>&1; then
  DB="$XDG_STATE_HOME/thegn/thegn.db"
  mkdir -p "$(dirname "$DB")"
  sqlite3 "$DB" <<'SQL'
PRAGMA user_version = 5;
CREATE TABLE IF NOT EXISTS tab_layout (
  session_name TEXT, tab_name TEXT, kind TEXT, worktree TEXT,
  pane_tree TEXT, ordinal INTEGER, focused_pane INTEGER,
  PRIMARY KEY (session_name, tab_name));
INSERT INTO tab_layout VALUES
  ('/r', 'app/home',    'home',     '/r',       '{"leaf":0}', 0, 0),
  ('/r', 'app/feat',    'worktree', '/wt/feat', '{"leaf":1}', 1, 0),
  ('/r', 'app/feat ·2', 'worktree', '/wt/feat', '{"leaf":2}', 2, 0);
SQL
  # `list` is a read-only state command and must not migrate. Use a mutating
  # command that opens the DB to exercise this legacy first-opener migration
  # fixture; no forward is recorded, so stop is a no-op after opening it.
  # `observed == 5` makes this an upgrade rather than an exempt bootstrap.
  THEGN_DATABASE_MIGRATION_AUTHORITY=any "$SZ" forward stop 65535 --worktree "$WT" >/dev/null 2>&1 || true
  groups="$(sqlite3 "$DB" "SELECT count(*) FROM tab_groups WHERE session_name='/r'")"
  feat_tabs="$(sqlite3 "$DB" "SELECT count(*) FROM group_tabs WHERE session_name='/r' AND group_name='app/feat'")"
  legacy="$(sqlite3 "$DB" "SELECT count(*) FROM sqlite_master WHERE name='tab_layout'")"
  check "v5 tab_layout migrates into worktree groups (v6)" "[[ '$groups' -eq 2 ]]"
  check "page suffixes become tabs within the worktree" "[[ '$feat_tabs' -eq 2 ]]"
  check "legacy tab_layout is dropped after migration" "[[ '$legacy' -eq 0 ]]"
else
  echo "  skip v5→v6 migration check (sqlite3 not on PATH)"
fi
# ── control plane: pairing CRUD, no-daemon degradation, daemon lifecycle ────
echo "control plane:"

# --- cross-profile session move (THE-55), hermetic CLI coverage -------------
# Every case gets a complete profile sandbox. The migration selector is an
# exact stored path, so these rows are seeded directly into the isolated
# SQLite stores; git is created only to prove the move never touches it.
if ! command -v sqlite3 >/dev/null 2>&1; then
  bad "session move smoke requires sqlite3 for isolated row fixtures"
else
  move_cli() {
    local root="$1"
    shift
    # MOVE_EXEC=exec replaces the background subshell, so $! is thegn itself.
    ${MOVE_EXEC:-} env -u THEGN_PROFILE HOME="$root/home" \
      XDG_CONFIG_HOME="$root/config" \
      XDG_STATE_HOME="$root/state" \
      XDG_RUNTIME_DIR="$root/run" \
      THEGN_DIR="$root/thegn" \
      THEGN_CHANNEL=dev "$SZ" "$@"
  }

  init_move_case() {
    local root="$1"
    mkdir -p "$root/home" "$root/config/thegn" "$root/state" "$root/run" \
      "$root/thegn/profiles/target"
    # `repos` is filesystem-only; dispatch listing is the smallest daemon-free
    # CLI path that opens and initializes the profile database.
    move_cli "$root" dispatch list --json >/dev/null 2>&1
  }

  seed_move_rows() {
    local root="$1" wt="$2" group="$3" pane_sessions="$4"
    sqlite3 "$root/state/thegn/thegn.db" <<SQL
INSERT INTO worktrees
  (worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,env_name)
VALUES ('$wt','default','$group','$wt','smoke-move','smoke',1,'local','default');
INSERT INTO tab_groups
  (session_name,name,kind,worktree,ordinal,active_tab)
VALUES ('default','$group','worktree','$wt',7,0);
INSERT INTO group_tabs
  (session_name,group_name,ordinal,title,pane_tree,focused_pane,pane_cwds,pane_cmds,pane_sessions,scrollback_snapshot)
VALUES ('default','$group',0,'move smoke','{"leaf":0}',0,'["$wt"]','["SMOKE_OPAQUE_COMMAND"]',NULLIF('$pane_sessions',''),'SMOKE_OPAQUE_SCROLLBACK');
INSERT INTO ui_state(scope,key,value) VALUES
  ('sidebar','collapse:$group','1'),
  ('sidebar','pin:$group','1'),
  ('sidebar','pin_ordinal:$group','7');
INSERT INTO session_state(session_name,pin_state,updated_at)
VALUES ('default','SMOKE_OPAQUE_PIN',1);
INSERT INTO agent_dispatches
  (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,session_id,artifact_path,note,chunk_path,report)
VALUES ('smoke:move','$wt','smoke-agent',1,'queued','code',NULL,
        'SMOKE_OPAQUE_ARTIFACT','SMOKE_OPAQUE_NOTE','SMOKE_OPAQUE_CHUNK','SMOKE_OPAQUE_REPORT');
INSERT INTO agent_dispatch_notes(dispatch_id,created_at_ms,text)
SELECT id,1,'SMOKE_OPAQUE_PROGRESS'
  FROM agent_dispatches WHERE worktree_path='$wt' ORDER BY id DESC LIMIT 1;
SQL
  }

  # Cold move: target-first import carries every selected table while the
  # source rows are cleaned only after target confirmation.
  COLD="$TMP/session-move-cold"
  init_move_case "$COLD"
  COLD_WT="$COLD/git-worktree"
  git init -q "$COLD_WT"
  git -C "$COLD_WT" commit -q --allow-empty -m move-smoke
  seed_move_rows "$COLD" "$COLD_WT" move-cold ""
  COLD_DB="$COLD/state/thegn/thegn.db"
  COLD_TARGET_DB="$COLD/thegn/profiles/target/state/thegn/thegn.db"
  cold_head_before="$(git -C "$COLD_WT" rev-parse HEAD)"
  cold_git_before="$(git -C "$COLD_WT" worktree list --porcelain)"
  cold_git_status_before="$(git -C "$COLD_WT" status --porcelain)"
  cold_git_objects_before="$(git -C "$COLD_WT" count-objects -v)"
  set +e
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  cold_out="$(move_cli "$COLD" session move "$COLD_WT" --to-profile target 2>&1)"
  cold_rc=$?
  set -e
  cold_source_rows="$(sqlite3 "$COLD_DB" "SELECT (SELECT count(*) FROM worktrees WHERE worktree='$COLD_WT'),(SELECT count(*) FROM tab_groups WHERE worktree='$COLD_WT'),(SELECT count(*) FROM group_tabs WHERE group_name='move-cold'),(SELECT count(*) FROM ui_state WHERE key IN ('collapse:move-cold','pin:move-cold','pin_ordinal:move-cold')),(SELECT count(*) FROM agent_dispatches WHERE worktree_path='$COLD_WT'),(SELECT count(*) FROM agent_dispatch_notes),(SELECT count(*) FROM session_state WHERE session_name='default' AND pin_state IS NOT NULL);")"
  # Same guard as the --kill case below: a failed cold move leaves no target
  # database, and an unguarded read would abort the suite instead of failing
  # this check.
  cold_target_rows="$(sqlite3 "$COLD_TARGET_DB" "SELECT (SELECT count(*) FROM worktrees WHERE worktree='$COLD_WT'),(SELECT count(*) FROM tab_groups WHERE worktree='$COLD_WT'),(SELECT count(*) FROM group_tabs WHERE group_name='move-cold' AND pane_sessions IS NULL),(SELECT count(*) FROM ui_state WHERE key IN ('collapse:move-cold','pin:move-cold','pin_ordinal:move-cold')),(SELECT count(*) FROM agent_dispatches WHERE worktree_path='$COLD_WT' AND session_id IS NULL),(SELECT count(*) FROM agent_dispatch_notes),(SELECT count(*) FROM session_state WHERE session_name='default' AND pin_state='SMOKE_OPAQUE_PIN');" 2>/dev/null || echo no-target-db)"
  cold_target_history="$(sqlite3 "$COLD_TARGET_DB" "SELECT (SELECT count(*) FROM group_tabs WHERE group_name='move-cold' AND (COALESCE(pane_cmds,'')<>'' OR COALESCE(scrollback_snapshot,'')<>'')),(SELECT count(*) FROM agent_dispatches WHERE worktree_path='$COLD_WT' AND report IS NOT NULL);" 2>/dev/null || echo no-target-db)"
  cold_head_after="$(git -C "$COLD_WT" rev-parse HEAD)"
  cold_git_after="$(git -C "$COLD_WT" worktree list --porcelain)"
  cold_git_status_after="$(git -C "$COLD_WT" status --porcelain)"
  cold_git_objects_after="$(git -C "$COLD_WT" count-objects -v)"
  check "session move cold CLI imports and confirms the target" \
    "[[ $cold_rc -eq 0 ]] && grep -q 'target committed: true' <<<\"\$cold_out\" && grep -q 'target confirmed: true' <<<\"\$cold_out\""
  check "session move cold removes selected source rows" \
    "[[ \"$cold_source_rows\" == '0|0|0|0|0|0|0' ]]"
  check "session move cold imports rows and clears daemon ids" \
    "[[ \"$cold_target_rows\" == '1|1|1|3|1|0|1' ]] && [[ \"$cold_target_history\" == '0|0' ]]"
  check "session move cold leaves git files and objects unchanged" \
    "[[ \"$cold_head_after\" == \"$cold_head_before\" ]] && [[ \"$cold_git_after\" == \"$cold_git_before\" ]] && [[ \"$cold_git_status_after\" == \"$cold_git_status_before\" ]] && [[ \"$cold_git_objects_after\" == \"$cold_git_objects_before\" ]]"

  # The opt-in policy carries the opaque history into the target profile.
  INCLUDE="$TMP/session-move-include"
  init_move_case "$INCLUDE"
  INCLUDE_WT="$INCLUDE/git-worktree"
  git init -q "$INCLUDE_WT"
  git -c commit.gpgsign=false -C "$INCLUDE_WT" commit -q --allow-empty -m move-include-smoke
  seed_move_rows "$INCLUDE" "$INCLUDE_WT" move-include ""
  INCLUDE_TARGET_DB="$INCLUDE/thegn/profiles/target/state/thegn/thegn.db"
  set +e
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  include_out="$(move_cli "$INCLUDE" session move "$INCLUDE_WT" --to-profile target --include-history 2>&1)"
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  include_rc=$?
  set -e
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  include_target_history="$(sqlite3 "$INCLUDE_TARGET_DB" "SELECT (SELECT count(*) FROM group_tabs WHERE group_name='move-include' AND pane_cmds<>'' AND scrollback_snapshot='SMOKE_OPAQUE_SCROLLBACK'),(SELECT count(*) FROM agent_dispatches WHERE worktree_path='$INCLUDE_WT' AND report='SMOKE_OPAQUE_REPORT'),(SELECT count(*) FROM agent_dispatch_notes WHERE text='SMOKE_OPAQUE_PROGRESS');" 2>/dev/null || echo no-target-db)"
  check "session move --include-history carries opaque rows" \
    "[[ \$include_rc -eq 0 ]] && grep -q 'target confirmed: true' <<<\"\$include_out\" && [[ \"\$include_target_history\" == '1|1|1' ]]"

  # --kill move: a real isolated daemon provides a controllable live session;
  # the command must kill/re-list it before importing the referenced pane row.
  KILL="$TMP/session-move-kill"
  init_move_case "$KILL"
  KILL_WT="$KILL/live-worktree"
  KILL_DB="$KILL/state/thegn/thegn.db"
  KILL_TARGET_DB="$KILL/thegn/profiles/target/state/thegn/thegn.db"
  if ! command -v curl >/dev/null 2>&1; then
    bad "session move --kill smoke requires curl for the isolated daemon fixture"
  else
    # Keep the Unix socket comfortably below platform sockaddr limits; the
    # profile root remains isolated even though the endpoint is a short path.
    KILL_SOCK="$TMP/thegn-move-kill.sock"
    MOVE_EXEC=exec move_cli "$KILL" daemon --socket "$KILL_SOCK" &
    KILL_PID=$!
    track_daemon "$KILL_PID" "$KILL_SOCK"
    for _ in $(seq 1 40); do
      [[ -S $KILL_SOCK ]] && break
      sleep 0.1
    done
    kill_fixture_ok=1
    [[ -S $KILL_SOCK ]] || kill_fixture_ok=0
    if ! curl -sS --unix-socket "$KILL_SOCK" -X POST http://d/v1/sessions \
      -H 'content-type: application/json' \
      -d '{"argv":["/bin/sh","-c","sleep 30"],"rows":24,"cols":80}' >/dev/null; then
      kill_fixture_ok=0
    fi
    sleep 0.3
    KILL_ID="$(move_cli "$KILL" session list --json 2>/dev/null |
      python3 -c 'import json,sys; rows=json.load(sys.stdin); print(rows[0]["id"] if rows else "")' 2>/dev/null || true)"
    [[ -n $KILL_ID ]] || kill_fixture_ok=0
    if [[ $kill_fixture_ok -eq 1 ]]; then
      seed_move_rows "$KILL" "$KILL_WT" move-kill \
        "{\"0\":{\"provider\":\"daemon\",\"session\":\"$KILL_ID\"}}"
      set +e
      # A refusal is a true preflight: it must not initialize the absent
      # target DB merely to discover the already-known live-session blocker.
      # shellcheck disable=SC2034 # read by the `check` body below through `eval`
      live_refuse_out="$(move_cli "$KILL" session move "$KILL_WT" --to-profile target 2>&1)"
      live_refuse_rc=$?
      set -e
      check "session move live refusal leaves both profile stores unchanged" \
        "[[ $live_refuse_rc -ne 0 ]] && grep -q '$KILL_ID' <<<\"\$live_refuse_out\" && [[ ! -e '$KILL_TARGET_DB' ]] && [[ \$(sqlite3 '$KILL_DB' \"SELECT count(*) FROM tab_groups WHERE worktree='$KILL_WT';\") == 1 ]]"
      set +e
      # shellcheck disable=SC2034 # read by the `check` bodies below through `eval`
      kill_out="$(move_cli "$KILL" session move "$KILL_WT" --to-profile target --kill --json 2>&1)"
      kill_rc=$?
      set -e
      # The TARGET database exists only if the move committed. Reading it
      # unguarded made a failed move abort the whole script under `set -e` —
      # the suite died with a bare sqlite3 "unable to open database file" and
      # skipped every remaining check, hiding which move broke and why. A
      # sentinel keeps the failure where it belongs: in the `check` below.
      kill_source_rows="$(sqlite3 "$KILL_DB" "SELECT count(*) FROM tab_groups WHERE worktree='$KILL_WT';" 2>/dev/null || echo unreadable)"
      kill_target_panes="$(sqlite3 "$KILL_TARGET_DB" "SELECT count(*) FROM group_tabs WHERE group_name='move-kill' AND pane_sessions IS NULL;" 2>/dev/null || echo no-target-db)"
      check "session move --kill kills before importing the live session" \
        "[[ $kill_rc -eq 0 ]] && grep -q '\"killed_ids\":\[\"$KILL_ID\"\]' <<<\"\$kill_out\" && grep -q '\"target_committed\":true' <<<\"\$kill_out\""
      check "session move --kill clears source rows and target daemon ids" \
        "[[ \"$kill_source_rows\" == 0 && \"$kill_target_panes\" == 1 ]]"
    else
      bad "session move --kill fixture could not start or create a daemon session"
    fi
    stop_fixture_daemon "$KILL_PID" "$KILL_SOCK" \
      "session move --kill daemon exits and unlinks its socket"
    if command -v sqlite3 >/dev/null 2>&1; then
      kill_daemon_rows="$(sqlite3 "$KILL/state/thegn/thegn.db" \
        'SELECT count(*) FROM daemons' 2>/dev/null || echo 1)"
      check "session move --kill daemon registry row is removed" \
        "[[ '$kill_daemon_rows' -eq 0 ]]"
    fi
  fi

  # Collision: exercise each strict target conflict class. Every command must
  # report the conflict before changing either profile database.
  COLLISION="$TMP/session-move-collision"
  init_move_case "$COLLISION"
  COLLISION_WT="$COLLISION/collision-worktree"
  seed_move_rows "$COLLISION" "$COLLISION_WT" move-collision ""
  for conflict in group ui pin; do
    mkdir -p "$COLLISION/thegn/profiles/$conflict"
    move_cli "$COLLISION" --profile "$conflict" dispatch list --json >/dev/null 2>&1
  done
  COLLISION_GROUP_DB="$COLLISION/thegn/profiles/group/state/thegn/thegn.db"
  sqlite3 "$COLLISION_GROUP_DB" <<SQL
INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
VALUES ('default','move-collision','worktree','/target-owned',9,0);
INSERT INTO group_tabs(session_name,group_name,ordinal,title,pane_tree,focused_pane)
VALUES ('default','move-collision',0,'target','{"leaf":0}',0);
SQL
  COLLISION_UI_DB="$COLLISION/thegn/profiles/ui/state/thegn/thegn.db"
  sqlite3 "$COLLISION_UI_DB" <<SQL
-- Deliberately leave this key orphaned: stale sidebar state must conflict even
-- when no target group remains to lead the snapshot to it.
INSERT INTO ui_state(scope,key,value) VALUES ('sidebar','pin:move-collision','target');
SQL
  COLLISION_PIN_DB="$COLLISION/thegn/profiles/pin/state/thegn/thegn.db"
  sqlite3 "$COLLISION_PIN_DB" <<SQL
INSERT INTO session_state(session_name,pin_state,updated_at)
VALUES ('default','TARGET_PIN',2);
SQL
  COLLISION_DB="$COLLISION/state/thegn/thegn.db"
  check_collision() {
    local kind="$1" db="$2" target="$3" query="$4"
    local before after source_before source_after out rc
    before="$(sqlite3 "$db" "$query")"
    source_before="$(sqlite3 "$COLLISION_DB" "SELECT worktrees.worktree,tab_groups.name FROM worktrees JOIN tab_groups ON tab_groups.worktree=worktrees.worktree WHERE worktrees.worktree='$COLLISION_WT'; SELECT pin_state FROM session_state WHERE session_name='default';")"
    set +e
    # shellcheck disable=SC2034 # read by the `check` body below through `eval`
    out="$(move_cli "$COLLISION" session move "$COLLISION_WT" --to-profile "$target" 2>&1)"
    rc=$?
    set -e
    after="$(sqlite3 "$db" "$query")"
    source_after="$(sqlite3 "$COLLISION_DB" "SELECT worktrees.worktree,tab_groups.name FROM worktrees JOIN tab_groups ON tab_groups.worktree=worktrees.worktree WHERE worktrees.worktree='$COLLISION_WT'; SELECT pin_state FROM session_state WHERE session_name='default';")"
    check "session move $kind collision exits before either store changes" \
      "[[ $rc -ne 0 ]] && grep -q 'collision' <<<\"\$out\" && [[ \"$source_before\" == \"$source_after\" ]] && [[ \"$before\" == \"$after\" ]]"
  }
  check_collision group "$COLLISION_GROUP_DB" group \
    "SELECT name,worktree FROM tab_groups WHERE name='move-collision';"
  check_collision sidebar-ui "$COLLISION_UI_DB" ui \
    "SELECT key,value FROM ui_state WHERE key='pin:move-collision';"
  check_collision running-pin "$COLLISION_PIN_DB" pin \
    "SELECT pin_state FROM session_state WHERE session_name='default';"

  # Dry-run: history is dropped by default; both output modes must say so while
  # leaving the target root byte-for-byte untouched (including no state
  # directory, WAL, journal, or schema file).
  DRY="$TMP/session-move-dry-run"
  init_move_case "$DRY"
  DRY_WT="$DRY/dry-worktree"
  seed_move_rows "$DRY" "$DRY_WT" move-dry ""
  DRY_TARGET_ROOT="$DRY/thegn/profiles/target"
  DRY_DB="$DRY/state/thegn/thegn.db"
  dry_source_before="$(sqlite3 "$DRY_DB" "SELECT count(*) FROM tab_groups WHERE worktree='$DRY_WT';")"
  dry_target_before="$(find "$DRY_TARGET_ROOT" -mindepth 1 -print | sort)"
  set +e
  # shellcheck disable=SC2034 # read by the `check` bodies below through `eval`
  dry_human="$(move_cli "$DRY" session move "$DRY_WT" --to-profile target --dry-run 2>&1)"
  dry_human_rc=$?
  # shellcheck disable=SC2034 # read by the `check` bodies below through `eval`
  dry_json="$(move_cli "$DRY" session move "$DRY_WT" --to-profile target --dry-run --json 2>&1)"
  dry_json_rc=$?
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  dry_include_json="$(move_cli "$DRY" session move "$DRY_WT" --to-profile target --dry-run --include-history --json 2>&1)"
  dry_include_json_rc=$?
  set -e
  dry_target_after="$(find "$DRY_TARGET_ROOT" -mindepth 1 -print | sort)"
  dry_source_after="$(sqlite3 "$DRY_DB" "SELECT count(*) FROM tab_groups WHERE worktree='$DRY_WT';")"
  check "session move dry-run human output warns about opaque payloads" \
    "[[ $dry_human_rc -eq 0 ]] && grep -q 'opaque payload warning:' <<<\"\$dry_human\" && grep -q 'history is dropped by default' <<<\"\$dry_human\" && grep -q -- '--include-history' <<<\"\$dry_human\" && ! grep -q 'SMOKE_OPAQUE_' <<<\"\$dry_human\""
  check "session move dry-run JSON output is redacted and complete" \
    "[[ $dry_json_rc -eq 0 ]] && grep -q '\"opaque_payload_warning\"' <<<\"\$dry_json\" && grep -q 'history is dropped by default' <<<\"\$dry_json\" && grep -q -- '--include-history' <<<\"\$dry_json\" && ! grep -q 'SMOKE_OPAQUE_' <<<\"\$dry_json\""
  check "session move dry-run --include-history reports carried opaque payloads" \
    "[[ $dry_include_json_rc -eq 0 ]] && grep -q '\"include_history\":true' <<<\"\$dry_include_json\" && grep -q 'carried unchanged' <<<\"\$dry_include_json\" && ! grep -q 'SMOKE_OPAQUE_' <<<\"\$dry_include_json\""
  check "session move dry-run does not create target DB sidecars or schema" \
    "[[ \"$dry_source_before\" == \"$dry_source_after\" ]] && [[ \"$dry_target_before\" == \"$dry_target_after\" ]] && [[ ! -e '$DRY_TARGET_ROOT/state' ]]"

  # Repeat dry-run against an already-created target DB to cover the stale
  # target path as well as the absent-target path above.
  DRY_STALE="$TMP/session-move-dry-run-stale"
  init_move_case "$DRY_STALE"
  move_cli "$DRY_STALE" --profile target dispatch list --json >/dev/null 2>&1
  check "a short CLI run leaves no un-checkpointed target WAL" "[[ ! -s \"$DRY_STALE/thegn/profiles/target/state/thegn/thegn.db-wal\" ]]"
  DRY_STALE_WT="$DRY_STALE/stale-worktree"
  seed_move_rows "$DRY_STALE" "$DRY_STALE_WT" move-dry-stale ""
  DRY_STALE_TARGET_ROOT="$DRY_STALE/thegn/profiles/target"
  DRY_STALE_DB="$DRY_STALE/state/thegn/thegn.db"
  DRY_STALE_TARGET_DB="$DRY_STALE/thegn/profiles/target/state/thegn/thegn.db"
  dry_stale_source_before="$(sqlite3 "$DRY_STALE_DB" "SELECT count(*) FROM tab_groups WHERE worktree='$DRY_STALE_WT';")"
  dry_stale_target_before="$(find "$DRY_STALE_TARGET_ROOT" -mindepth 1 -print | sort)"
  dry_stale_db_before="$(sha256sum "$DRY_STALE_TARGET_DB")"
  set +e
  # shellcheck disable=SC2034 # read by diagnostics and `check` bodies through `eval`
  dry_stale_human="$(move_cli "$DRY_STALE" session move "$DRY_STALE_WT" --to-profile target --dry-run 2>&1)"
  dry_stale_human_rc=$?
  # shellcheck disable=SC2034 # read by diagnostics and `check` bodies through `eval`
  dry_stale_json="$(move_cli "$DRY_STALE" session move "$DRY_STALE_WT" --to-profile target --dry-run --json 2>&1)"
  dry_stale_json_rc=$?
  set -e
  dry_stale_target_after="$(find "$DRY_STALE_TARGET_ROOT" -mindepth 1 -print | sort)"
  dry_stale_source_after="$(sqlite3 "$DRY_STALE_DB" "SELECT count(*) FROM tab_groups WHERE worktree='$DRY_STALE_WT';")"
  dry_stale_db_after="$(sha256sum "$DRY_STALE_TARGET_DB")"
  if [[ $dry_stale_human_rc -ne 0 || $dry_stale_json_rc -ne 0 || $dry_stale_db_before != "$dry_stale_db_after" ]]; then
    printf 'session move stale dry-run diagnostics: human rc=%s, json rc=%s\n' \
      "$dry_stale_human_rc" "$dry_stale_json_rc" >&2
    printf 'human output (first 5 lines):\n' >&2
    head -5 <<<"$dry_stale_human" >&2
    printf 'json output (first 5 lines):\n' >&2
    head -5 <<<"$dry_stale_json" >&2
    printf 'target state directory:\n' >&2
    ls -la "$DRY_STALE_TARGET_ROOT/state/thegn" >&2
  fi
  check "session move dry-run leaves a stale target DB unchanged" \
    "[[ $dry_stale_human_rc -eq 0 && $dry_stale_json_rc -eq 0 ]] && [[ \"$dry_stale_source_before\" == \"$dry_stale_source_after\" ]] && [[ \"$dry_stale_target_before\" == \"$dry_stale_target_after\" ]] && [[ \"$dry_stale_db_before\" == \"$dry_stale_db_after\" ]]"
  check "session move stale dry-run outputs remain redacted" \
    "grep -q 'opaque payload warning:' <<<\"\$dry_stale_human\" && grep -q '\"opaque_payload_warning\"' <<<\"\$dry_stale_json\" && ! grep -q 'SMOKE_OPAQUE_' <<<\"\$dry_stale_human\$dry_stale_json\""

  # Client preferences leg: the sidebar pin and collapse mark of a profile that
  # already imported its legacy rows live in client-prefs.json, so the move must
  # carry them across the two profiles' documents (the stale database rows are
  # ignored) and remove only the moved entries from the source.
  PREFS="$TMP/session-move-prefs"
  init_move_case "$PREFS"
  PREFS_WT="$PREFS/git-worktree"
  git init -q "$PREFS_WT"
  git -c commit.gpgsign=false -C "$PREFS_WT" commit -q --allow-empty -m move-prefs-smoke
  seed_move_rows "$PREFS" "$PREFS_WT" move-prefs ""
  PREFS_SRC_DIR="$PREFS/state/thegn"
  PREFS_SRC="$PREFS_SRC_DIR/client-prefs.json"
  PREFS_TARGET="$PREFS/thegn/profiles/target/state/thegn/client-prefs.json"
  mkdir -p "$PREFS_SRC_DIR"
  chmod 700 "$PREFS_SRC_DIR"
  printf '%s\n' '{"version":1,"sidebar":{"collapsed":["move-prefs"],"pins":["other","move-prefs"],"cols":44},"migrated":["sidebar"]}' >"$PREFS_SRC"
  chmod 600 "$PREFS_SRC"
  set +e
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  prefs_out="$(move_cli "$PREFS" session move "$PREFS_WT" --to-profile target 2>&1)"
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  prefs_rc=$?
  set -e
  prefs_target_db="$PREFS/thegn/profiles/target/state/thegn/thegn.db"
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  prefs_target_rows="$(sqlite3 "$prefs_target_db" "SELECT count(*) FROM ui_state WHERE scope='sidebar';" 2>/dev/null || echo no-target-db)"
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  prefs_target_hits="$(grep -c '"move-prefs"' "$PREFS_TARGET" 2>/dev/null || true)"
  # shellcheck disable=SC2034 # read by the `check` body below through `eval`
  prefs_source_hits="$(grep -c '"move-prefs"' "$PREFS_SRC" 2>/dev/null || true)"
  check "session move carries sidebar pins and collapse marks between client preferences" \
    "[[ \$prefs_rc -eq 0 ]] && grep -q 'client prefs: carried (pins=1 collapsed=1)' <<<\"\$prefs_out\" && [[ \"\$prefs_target_hits\" == 2 ]]"
  check "session move removes only the moved entries from the source preferences" \
    "[[ \"\$prefs_source_hits\" == 0 ]] && grep -q '\"other\"' \"$PREFS_SRC\" && grep -q '\"cols\": 44' \"$PREFS_SRC\""
  # shellcheck disable=SC2016 # expanded by the `eval` inside `check`, not here
  check "session move ignores stale database sidebar rows once preferences own them" \
    '[[ "$prefs_target_rows" == 0 ]]'
fi
# Pairing management is pure DB — must work with NO daemon running.
# NOTE: command output is never interpolated into check()'s eval'd condition —
# the no-daemon message contains backticks, which eval would execute.
pair_out="$("$SZ" pair new --scope read,git --label smoke 2>&1)"
pair_url_ok=1
grep -q 'thegn://pair?' <<<"$pair_out" || pair_url_ok=0
pair_hash_ok=1
grep -q 'only its hash is stored' <<<"$pair_out" || pair_hash_ok=0
check "pair new mints a code and prints the pairing URL" "[[ $pair_url_ok -eq 1 ]]"
check "pair new never echoes a stored plaintext (hash-only note present)" \
  "[[ $pair_hash_ok -eq 1 ]]"
pair_id="$("$SZ" pair list --json | sed -n 's/.*"pairing_id": "\([a-f0-9]*\)".*/\1/p' | head -1)"
check "pair list --json surfaces the minted code" "[[ -n '$pair_id' ]]"
"$SZ" pair revoke "$pair_id" >/dev/null
pair_revoked_ok=1
"$SZ" pair list | grep -q revoked || pair_revoked_ok=0
check "pair revoke flips the state" "[[ $pair_revoked_ok -eq 1 ]]"

# Session verbs degrade clearly when no daemon is running (never crash).
set +e
nodaemon_out="$("$SZ" session list 2>&1)"
nodaemon_rc=$?
nodaemon_json="$("$SZ" session list --json 2>/dev/null)"
set -e
nodaemon_msg_ok=1
[[ $nodaemon_rc -eq 1 ]] && grep -q 'no thegn pane daemon' <<<"$nodaemon_out" || nodaemon_msg_ok=0
nodaemon_json_ok=1
grep -q 'no_daemon' <<<"$nodaemon_json" || nodaemon_json_ok=0
check "session list without a daemon exits 1 with a clear message" \
  "[[ $nodaemon_msg_ok -eq 1 ]]"
check "session list --json emits the no_daemon error object" \
  "[[ $nodaemon_json_ok -eq 1 ]]"

# `thegn attach` (the local thin client) shares the same connect path, so it
# degrades identically when no daemon is running — never a crash.
set +e
attach_out="$("$SZ" attach 2>&1)"
attach_rc=$?
set -e
attach_ok=1
[[ $attach_rc -eq 1 ]] && grep -q 'no thegn pane daemon' <<<"$attach_out" || attach_ok=0
check "attach without a daemon exits 1 with a clear message" \
  "[[ $attach_ok -eq 1 ]]"

# The agent-driving verbs (`session wait`/`session split`) share the connect
# path and must degrade cleanly too.
set +e
wait_out="$("$SZ" session wait --session bogus --until exited 2>&1)"
wait_rc=$?
split_out="$("$SZ" session split --session bogus 2>&1)"
split_rc=$?
set -e
verbs_ok=1
[[ $wait_rc -eq 1 ]] && grep -q 'no thegn pane daemon' <<<"$wait_out" || verbs_ok=0
[[ $split_rc -eq 1 ]] && grep -q 'no thegn pane daemon' <<<"$split_out" || verbs_ok=0
check "session wait/split without a daemon exit 1 with a clear message" \
  "[[ $verbs_ok -eq 1 ]]"

# --- agent orchestration surface (THE-57), daemon-free -----------------------
# The dispatch roster is local SQLite: an empty roster lists cleanly (JSON and
# human), and set-status validates its inputs (closed status set + real id)
# before touching the DB, so a supervisor never corrupts the ledger it resumes
# from.
# These checks intentionally use a fresh state: the THE-692 manual land above
# proves that a non-root land is now represented in the normal roster.
DISPATCH_EMPTY_STATE="$TMP/dispatch-empty-state"
check "dispatch list --json is a clean empty array" \
  "[[ \$(XDG_STATE_HOME='$DISPATCH_EMPTY_STATE' \"\$SZ\" dispatch list --json) == '[]' ]]"
check "dispatch list (human) says the roster is empty" \
  "XDG_STATE_HOME='$DISPATCH_EMPTY_STATE' \"\$SZ\" dispatch list | grep -q 'no dispatches'"
check "dispatch set-status rejects a status outside the closed set" \
  "\"\$SZ\" dispatch set-status 1 bogus >/dev/null 2>&1; [[ \$? -ne 0 ]]"
queued_matrix_row="$("$SZ" dispatch put linear:SMOKE-MATRIX "$R" claude | sed -n 's/^dispatch \([0-9]*\) .*/\1/p')"
set +e
queued_matrix_target="done"
queued_matrix_done_out="$("$SZ" dispatch set-status "$queued_matrix_row" "$queued_matrix_target" 2>&1)"
queued_matrix_done_rc=$?
queued_matrix_target="queued"
"$SZ" dispatch set-status "$queued_matrix_row" "$queued_matrix_target" >/dev/null 2>&1
queued_matrix_queued_rc=$?
set -e
queued_matrix_done_message_ok=1
grep -q 'queued to done' <<<"$queued_matrix_done_out" || queued_matrix_done_message_ok=0
check "dispatch set-status refuses queued directly to done" \
  "[[ -n '$queued_matrix_row' && $queued_matrix_done_rc -ne 0 && $queued_matrix_done_message_ok -eq 1 ]]"
check "dispatch set-status never accepts queued as a target" \
  "[[ $queued_matrix_queued_rc -ne 0 ]]"
check "dispatch set-status rejects an unknown dispatch id" \
  "\"\$SZ\" dispatch set-status 999999 done >/dev/null 2>&1; [[ \$? -ne 0 ]]"
# A configured stage backs the `session open --stage` offline refusals below
# (the prompt-refusal check needs a stage that EXISTS; the roster is DB-direct
# and unaffected by this block). A deterministic fake worker backs the live
# daemon check later: it consumes the row/artifact handles from the rendered
# prompt, commits the artifact, and files the same durable report a real worker
# must file. Its unknown harness is deliberate — the configured-command
# fallback runs this local executable with the rendered prompt as one argument.
mkdir -p "$R/.thegn"
PIPELINE_WORKER="$R/.thegn/pipeline-worker.sh"
PIPELINE_GATE="$R/.thegn/pipeline-gate.sh"
# This fixture tests pipeline composition, not sandbox selection. Its daemon is
# pinned to the host below, so call the exact absolute binary under test rather
# than copying a 500+ MiB debug executable into the throwaway worktree (which
# made the 15-second session wait depend on copy/page-cache timing).
PIPELINE_THEGN="$SZ"
cat >"$PIPELINE_GATE" <<'EOF'
#!/bin/sh
set -eu
artifact=${1:?missing artifact path}
row=${2:?missing dispatch row}
test -f "$artifact"
grep -qx "stage worker completed row $row" "$artifact"
git ls-files --error-unmatch -- "$artifact" >/dev/null
git diff --quiet HEAD -- "$artifact"
git diff --check HEAD^ HEAD
EOF
chmod +x "$PIPELINE_GATE"
cat >"$PIPELINE_WORKER" <<'EOF'
#!/bin/sh
set -eu
prompt=${1:?missing rendered stage prompt}
row=$(printf '%s\n' "$prompt" | sed -n 's/^row=\([0-9][0-9]*\) artifact=.*/\1/p')
artifact=$(printf '%s\n' "$prompt" | sed -n 's/^row=[0-9][0-9]* artifact=\([^;]*\);.*/\1/p')
test -n "$row"
test -n "$artifact"
mkdir -p "$(dirname "$artifact")"
printf 'stage worker completed row %s\n' "$row" >"$artifact"
git add "$artifact"
git commit -q -m "smoke: complete pipeline row $row"
.thegn/pipeline-gate.sh "$artifact" "$row"
"$THEGN_SMOKE_BIN" dispatch report "$row" --text "verdict: DONE
commits: $(git rev-parse HEAD)
gate: .thegn/pipeline-gate.sh $artifact $row -- exit 0"
EOF
chmod +x "$PIPELINE_WORKER"
cat >>"$XDG_CONFIG_HOME/thegn/config.toml" <<EOF

[[agents]]
name = "pipeline-smoke-worker"
command = "$PIPELINE_WORKER"
env = { THEGN_SMOKE_BIN = "$PIPELINE_THEGN", GIT_AUTHOR_NAME = "thegn-smoke", GIT_AUTHOR_EMAIL = "thegn-smoke@example.test", GIT_COMMITTER_NAME = "thegn-smoke", GIT_COMMITTER_EMAIL = "thegn-smoke@example.test" }

[[pipeline.stages]]
name = "smoke"
agent = "claude"
prompt = "row {row}: task {issue_number} on {branch} in {worktree}, artifact {artifact}; then run \`thegn dispatch report {row} --text '…'\`"
next = "smoke-live"

[[pipeline.stages]]
name = "smoke-live"
agent = "pipeline-smoke-worker"
concurrency = 1
prompt = "row={row} artifact={artifact}; run thegn dispatch report {row} --text DONE"
next = "smoke-failed-open"

[[pipeline.stages]]
# The agent here must RESOLVE: configuration admission refuses a stage naming no
# [[agents]]/[[tools]] entry, so an unknown agent can no longer reach the daemon
# through stage config at all. The failed-open regression below supplies its
# unknown agent with the --agent flag, which is not config-validated - the same
# shape a roster row takes when config is edited to remove the agent it recorded.
# (No backticks here: this heredoc is unquoted, so the shell would run them.)
name = "smoke-failed-open"
agent = "pipeline-smoke-worker"
concurrency = 1
prompt = "row={row} artifact={artifact}; run thegn dispatch report {row} --text DONE"

[[pipeline.stages]]
# THE-212: a chunk-bearing dispatch put now requires --stage and is admitted
# against that stage's configured capacity, so the chunk-scope checks below need
# a real stage. concurrency 4 leaves room for chunk-1, the forced chunk-2 and
# chunk-3 to be active together. (No backticks: this heredoc is unquoted.)
name = "smoke-chunk"
agent = "claude"
concurrency = 4
# This stage prompt includes the worker's report command, matching the
# configured smoke-live stage above.
# (No backticks: this heredoc is unquoted, so the shell would run them.)
prompt = "row={row} chunk={artifact} on {branch}; run thegn dispatch report {row} --text DONE"
EOF
check "dispatch claim rejects an unknown stage instead of disabling capacity" \
  "! \"\$SZ\" dispatch claim linear:SMOKE-CLAIM '$R' claude --stage typo-stage >/dev/null 2>&1"
check "dispatch claim requires a non-empty duplicate override reason" \
  "! \"\$SZ\" dispatch claim linear:SMOKE-CLAIM '$R' claude --stage smoke-live --allow-duplicate '' >/dev/null 2>&1"
# `dispatch put` is the roster's writer, and the v56 pipeline columns
# (stage/parent/session/artifact) ride it — there is no second verb. A parent id
# that names no row is refused BEFORE the insert, so a typo cannot leave a chunk
# row orphaned off the board.
check "dispatch put records the pipeline columns" \
  "\"\$SZ\" dispatch put linear:SMOKE-1 '$R' claude --stage architect --session s1 --json | grep -q '\"stage\":\"architect\"'"
check "dispatch list shows the new row's stage" \
  "\"\$SZ\" dispatch list | grep -q 'architect'"
check "dispatch put rejects a parent that does not exist" \
  "\"\$SZ\" dispatch put linear:SMOKE-2 '$R' claude --parent 999999 >/dev/null 2>&1; [[ \$? -ne 0 ]]"
plain_row="$("$SZ" dispatch put linear:SMOKE-PLAIN "$R" claude | sed -n 's/^dispatch \([0-9]*\) .*/\1/p')"
check "dispatch put creates a stage-less plain row" \
  "[[ -n '$plain_row' ]]"

# --- run-completion contract (THE-76): wait / verify / the gated done --------
# The wait verbs answer from the local roster alone when the selection has
# nothing to wait on — they must not require (or contact) a daemon, so the
# error text is the roster's, never the no-daemon message. The plain row from
# above is `queued`: not a live worker, so `--any` has nothing to wait on.
set +e
wany_out="$("$SZ" dispatch wait --any --timeout 5 2>&1)"
wany_rc=$?
wnot_out="$("$SZ" dispatch wait --any 2>&1)"
wnot_rc=$?
wrow_out="$("$SZ" dispatch wait --row 999999 2>&1)"
wrow_rc=$?
wall_out="$("$SZ" dispatch wait --rows "$plain_row",999999 --all --timeout 5 2>&1)"
wall_rc=$?
v1_out="$("$SZ" dispatch verify "$plain_row" 2>&1)"
v1_rc=$?
set -e
wany_ok=1
[[ $wany_rc -ne 0 ]] && grep -q 'nothing to wait on' <<<"$wany_out" || wany_ok=0
if grep -q 'no thegn pane daemon' <<<"$wany_out"; then wany_ok=0; fi
check "dispatch wait --any with nothing active exits non-zero without a daemon" \
  "[[ $wany_ok -eq 1 ]]"
wnot_ok=1
[[ $wnot_rc -ne 0 ]] && grep -q 'requires --timeout' <<<"$wnot_out" || wnot_ok=0
check "dispatch wait --any without --timeout is refused (THE-88)" \
  "[[ $wnot_ok -eq 1 ]]"
wrow_ok=1
[[ $wrow_rc -ne 0 ]] && grep -q 999999 <<<"$wrow_out" || wrow_ok=0
check "dispatch wait --row 999999 exits non-zero naming the id" \
  "[[ $wrow_ok -eq 1 ]]"
wall_ok=1
[[ $wall_rc -ne 0 ]] && grep -q 999999 <<<"$wall_out" || wall_ok=0
if grep -q 'no thegn pane daemon' <<<"$wall_out"; then wall_ok=0; fi
check "dispatch wait --rows --all refuses an unknown row without a daemon (THE-3907)" \
  "[[ $wall_ok -eq 1 ]]"
v1_ok=1
[[ $v1_rc -eq 0 ]] && grep -q 'ok=yes' <<<"$v1_out" || v1_ok=0
check "dispatch verify on a row with no artifact reports ok and exits 0" \
  "[[ $v1_ok -eq 1 ]]"
artifact_row_json="$("$SZ" dispatch put linear:SMOKE-3 "$R" claude --artifact .thegn/pipeline/SMOKE-7/missing/2.md --json)"
artifact_row="$(printf '%s' "$artifact_row_json" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')"
"$SZ" dispatch set-status "$artifact_row" running >/dev/null
check "dispatch put records an artifact pointer" \
  "[[ -n '$artifact_row' ]] && printf '%s' '$artifact_row_json' | grep -q '\"artifact_path\":\".thegn/pipeline/SMOKE-7/missing/2.md\"'"
# Capture, then grep: under pipefail the refused command's non-zero exit would fail a direct pipe. The check
# references the variable (never pastes its text into the eval: config warnings in it contain backticks).
# shellcheck disable=SC2034 # read by the eval'd check below
stage_refusal_err="$("$SZ" dispatch put linear:SMOKE-3B "$R" claude --stage code --artifact README.md 2>&1 >/dev/null || true)"
check "dispatch put --stage refuses a caller-chosen --artifact" \
  "grep -q -- '--artifact is not accepted' <<<\"\$stage_refusal_err\""
stage_refusal_roster="$("$SZ" dispatch list --json 2>/dev/null || true)"
check "the refused --stage --artifact put created no roster row" \
  "! grep -q SMOKE-3B <<<'$stage_refusal_roster'"
# A missing artifact is a retryable not-yet (exit 2, the `session wait`
# convention) naming the artifact; `set-status done` is refused for the same
# reason unless `--force` records it as forced — never invisibly.
set +e
v2_out="$("$SZ" dispatch verify "$artifact_row" 2>&1)"
v2_rc=$?
gate_out="$("$SZ" dispatch set-status "$artifact_row" "done" 2>&1)"
gate_rc=$?
set -e
v2_ok=1
[[ $v2_rc -eq 2 ]] && grep -q 'does not exist' <<<"$v2_out" || v2_ok=0
grep -q 'SMOKE-7/missing/2.md' <<<"$v2_out" || v2_ok=0
check "dispatch verify on a missing artifact exits 2 naming it" \
  "[[ $v2_ok -eq 1 ]]"
gate_ok=1
[[ $gate_rc -ne 0 ]] && grep -q 'not verifiably finished' <<<"$gate_out" || gate_ok=0
check "set-status done is refused for a row with a missing artifact" \
  "[[ $gate_ok -eq 1 ]]"
check "set-status done --force requires a reason" \
  "! \"\$SZ\" dispatch set-status '$artifact_row' done --force >/dev/null 2>&1"
check "dispatch put --force without --chunk is refused" \
  "! \"\$SZ\" dispatch put linear:SMOKE-FORCE '$R' claude --force >/dev/null 2>&1"
check "set-status done --force overrides and says so" \
  "\"\$SZ\" dispatch set-status '$artifact_row' done --force --why 'smoke' | grep -q forced"
# Untracked: the artifact exists but git does not track it — the exact pilot
# failure ("session exit ≠ done") the artifact gate exists to catch. A commit
# satisfies the artifact check; trusted gate evidence is checked separately.
untracked_row_json="$("$SZ" dispatch put linear:SMOKE-4 "$R" claude --stage review --json)"
untracked_row="$(printf '%s' "$untracked_row_json" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')"
untracked_artifact="$(printf '%s' "$untracked_row_json" | sed -n 's/.*"artifact_path":"\([^"]*\)".*/\1/p')"
"$SZ" dispatch set-status "$untracked_row" running >/dev/null
check "dispatch put records an untracked artifact row" \
  "[[ -n '$untracked_row' && -n '$untracked_artifact' ]]"
mkdir -p "$R/$(dirname "$untracked_artifact")"
echo handoff >"$R/$untracked_artifact"
set +e
utr_out="$("$SZ" dispatch set-status "$untracked_row" "done" 2>&1)"
utr_rc=$?
set -e
utr_ok=1
[[ $utr_rc -ne 0 ]] && grep -q 'not committed' <<<"$utr_out" || utr_ok=0
check "set-status done is refused while the artifact is untracked" \
  "[[ $utr_ok -eq 1 ]]"
git -C "$R" add "$untracked_artifact"
git -C "$R" -c commit.gpgsign=false commit -q -m 'smoke: commit the artifact'
# THE-207: a tracked artifact and worker report are not enough — `done` also
# needs the Lead's trusted attestation for the current committed HEAD.
check "set-status done is refused while the report is missing" \
  "! \"\$SZ\" dispatch set-status '$untracked_row' done 2>&1 | grep -q '→ done'"
check "dispatch report files the handoff report" \
  "\"\$SZ\" dispatch report '$untracked_row' --text 'verdict: DONE; commits: 1
gate: just smoke -- exit 0' --json | grep -q '\"bytes\"'"
set +e
untrusted_done_out="$("$SZ" dispatch set-status "$untracked_row" "done" 2>&1)"
untrusted_done_rc=$?
set -e
untrusted_done_ok=1
[[ $untrusted_done_rc -ne 0 ]] && grep -q 'dispatch gate' <<<"$untrusted_done_out" || untrusted_done_ok=0
check "set-status done is refused without a trusted gate attestation (THE-207)" \
  "[[ $untrusted_done_ok -eq 1 ]]"
check "set-status done --force --why records an unattested completion" \
  "\"\$SZ\" dispatch set-status '$untracked_row' done --force --why 'smoke: no gate configured' | grep -q forced"
# `session open` shares the control-client connect path, so it degrades with
# the same clear no-daemon message rather than crashing.
set +e
sopen_out="$("$SZ" session open --agent claude --worktree "$R" 2>&1)"
sopen_rc=$?
set -e
sopen_ok=1
[[ $sopen_rc -eq 1 ]] && grep -q 'no thegn pane daemon' <<<"$sopen_out" || sopen_ok=0
check "session open without a daemon exits 1 with a clear message" \
  "[[ $sopen_ok -eq 1 ]]"
check "session fork help is available in an isolated state" \
  "\"\$SZ\" session fork --help | grep -q -- '--fork-worktree'"
# THE-76: `session close` shares that same connect path, `session list --live`
# degrades identically in both modes, and `session open`'s offline refusals
# (stage lookup, clap conflict, empty-prompt-with-headless) are answerable
# without a daemon at all — all checked daemon-free, same style as above.
set +e
sclose_out="$("$SZ" session close bogus 2>&1)"
sclose_rc=$?
sclose_json="$("$SZ" session close bogus --json 2>/dev/null)"
slive_out="$("$SZ" session list --live 2>&1)"
slive_rc=$?
slive_json="$("$SZ" session list --live --json 2>/dev/null)"
sstage_out="$("$SZ" session open --stage nosuchstage --issue linear:SMOKE-1 --worktree "$R" 2>&1)"
sstage_rc=$?
# Overlay form (`--stage` WITHOUT `--issue`, THE-83): a legal plain open, so
# with no daemon it must get as far as the offline stage-miss refusal (the
# same stage_or_bail the dispatch path uses) — never a clap error.
sstageoverlay_out="$("$SZ" session open --stage nosuchstage --prompt Y --worktree "$R" 2>&1)"
sstageoverlay_rc=$?
# Dispatch + explicit --prompt: the template owns the task, refused offline.
# (Stage 'smoke' is appended to the config below, before this runs.)
sstageprompt_out="$("$SZ" session open --stage smoke --issue linear:SMOKE-1 --prompt Y --worktree "$R" 2>&1)"
sstageprompt_rc=$?
sheadless_out="$("$SZ" session open --agent claude --worktree "$R" --headless 2>&1)"
sheadless_rc=$?
set -e
close_ok=1
[[ $sclose_rc -eq 1 ]] && grep -q 'no thegn pane daemon' <<<"$sclose_out" || close_ok=0
check "session close without a daemon exits 1 with a clear message" \
  "[[ $close_ok -eq 1 ]]"
close_json_ok=1
grep -q 'no_daemon' <<<"$sclose_json" || close_json_ok=0
check "session close --json emits the no_daemon error object" \
  "[[ $close_json_ok -eq 1 ]]"
slive_ok=1
[[ $slive_rc -eq 1 ]] && grep -q 'no thegn pane daemon' <<<"$slive_out" || slive_ok=0
check "session list --live without a daemon exits 1 with a clear message" \
  "[[ $slive_ok -eq 1 ]]"
slive_json_ok=1
grep -q 'no_daemon' <<<"$slive_json" || slive_json_ok=0
check "session list --live --json emits the no_daemon error object" \
  "[[ $slive_json_ok -eq 1 ]]"
sstage_ok=1
[[ $sstage_rc -ne 0 ]] && grep -q 'nosuchstage' <<<"$sstage_out" || sstage_ok=0
check "session open --stage with an unknown stage fails offline naming it" \
  "[[ $sstage_ok -eq 1 ]]"
sstageoverlay_ok=1
[[ $sstageoverlay_rc -ne 0 ]] && grep -q 'nosuchstage' <<<"$sstageoverlay_out" || sstageoverlay_ok=0
check "session open --stage without --issue takes the overlay path (offline stage miss)" \
  "[[ $sstageoverlay_ok -eq 1 ]]"
sstageprompt_ok=1
[[ $sstageprompt_rc -ne 0 ]] && grep -q 'template owns the task' <<<"$sstageprompt_out" || sstageprompt_ok=0
check "session open --stage --issue refuses an explicit --prompt offline" \
  "[[ $sstageprompt_ok -eq 1 ]]"
sheadless_ok=1
[[ $sheadless_rc -ne 0 ]] && grep -q 'empty prompt' <<<"$sheadless_out" || sheadless_ok=0
check "session open --headless with no prompt is refused" \
  "[[ $sheadless_ok -eq 1 ]]"

# THE-86: `--resume-work` answers its row checks offline, before any daemon
# contact — an unknown row is named outright (never the no-daemon message),
# and a plain (non-`--stage`) row is refused as not a pipeline row. Both
# daemon-free, same style as above.
set +e
sresume_out="$("$SZ" session open --resume-work 999999 2>&1)"
sresume_rc=$?
sresume_row="$("$SZ" dispatch put linear:SMOKE-5 "$R" claude 2>/dev/null | sed -n 's/^dispatch \([0-9]*\) .*/\1/p')"
sresumeplain_out="$("$SZ" session open --resume-work "$sresume_row" 2>&1)"
sresumeplain_rc=$?
set -e
sresume_ok=1
[[ $sresume_rc -ne 0 ]] && grep -q 999999 <<<"$sresume_out" || sresume_ok=0
if grep -q 'no thegn pane daemon' <<<"$sresume_out"; then sresume_ok=0; fi
check "session open --resume-work refuses an unknown row offline, naming it" \
  "[[ $sresume_ok -eq 1 ]]"
sresumeplain_ok=1
[[ $sresumeplain_rc -ne 0 ]] && grep -q 'not a pipeline row' <<<"$sresumeplain_out" || sresumeplain_ok=0
check "session open --resume-work refuses a non-pipeline row" \
  "[[ $sresumeplain_ok -eq 1 ]]"
# A row the Lead already closed is not a resume point (THE-86 review): a done
# pipeline row is refused daemon-free, naming the status.
set +e
sdone_row="$("$SZ" dispatch put linear:SMOKE-5 "$R" claude --stage code 2>/dev/null | sed -n 's/^dispatch \([0-9]*\) .*/\1/p')"
"$SZ" dispatch set-status "$sdone_row" running >/dev/null
# `done` is passed via a variable: a literal `done` inside $() reads as a
# shell keyword to shellcheck (SC1010).
sdone_status="done"
sresumedone_out="$("$SZ" dispatch set-status "$sdone_row" "$sdone_status" --force --why 'smoke' >/dev/null 2>&1 && "$SZ" session open --resume-work "$sdone_row" 2>&1)"
sresumedone_rc=$?
set -e
sresumedone_ok=1
[[ $sresumedone_rc -ne 0 ]] && grep -q 'is done' <<<"$sresumedone_out" || sresumedone_ok=0
[[ $sresumedone_rc -ne 0 ]] && grep -q 'not a resume point' <<<"$sresumedone_out" || sresumedone_ok=0
check "session open --resume-work refuses a done row" \
  "[[ $sresumedone_ok -eq 1 ]]"
# The tracker doors honestly report an unconfigured tracker (the AI-free shell:
# the verb exists, the provider simply is not wired) rather than pretending.
check "issue list --status errors with no tracker configured" \
  "\"\$SZ\" issue list --status todo --limit 3 --json >/dev/null 2>&1; [[ \$? -ne 0 ]]"
check "wt new --from-issue errors with no tracker configured" \
  "\"\$SZ\" wt new --from-issue linear:NONE-1 --repo '$R' >/dev/null 2>&1; [[ \$? -ne 0 ]]"

# --- chunk file-scope gate (THE-86): put --chunk / the scope display ---------
# Daemon-free: the gate is roster + chunk-file logic over the local DB. A
# second worktree of the smoke repo holds the chunk files and the rows dispatch
# against it, so every scope read below provably comes from the row's OWN
# recorded worktree, not from the CLI's cwd.
CWT="$TMP/wt/chunk-scope"
git -C "$R" worktree add -q -b smoke-chunks "$CWT" main
mkdir -p "$CWT/.thegn/pipeline/SMOKE-7/code"
cat >"$CWT/.thegn/pipeline/SMOKE-7/code/chunk-1.md" <<'EOF'
---
files:
  - crates/thegn-core/src/pipeline_run.rs
---
# chunk 1
EOF
cat >"$CWT/.thegn/pipeline/SMOKE-7/code/chunk-2.md" <<'EOF'
---
files: [crates/thegn-core/src/pipeline_run.rs]
---
# chunk 2 — shares chunk-1's file with no overlaps: blessing
EOF
cat >"$CWT/.thegn/pipeline/SMOKE-7/code/chunk-3.md" <<'EOF'
---
files:
  - crates/thegn-core/src/db.rs
after: [chunk-1]
---
# chunk 3 — waits for chunk-1
EOF
# shellcheck disable=SC2034 # read by the `check` bodies below, which run under `eval`
# THE-212: every chunk-bearing put carries --stage smoke-chunk (required now).
CA_JSON="$("$SZ" dispatch put linear:SMOKE-6 "$CWT" claude --stage smoke-chunk --chunk .thegn/pipeline/SMOKE-7/code/chunk-1.md --json)"
check "dispatch put --chunk records the chunk_path" \
  "printf '%s' \"\$CA_JSON\" | grep -q '\"chunk_path\":\".thegn/pipeline/SMOKE-7/code/chunk-1.md\"'"
CA_ROW="$(printf '%s' "$CA_JSON" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')"
"$SZ" dispatch set-status "$CA_ROW" running >/dev/null
check "dispatch list --json carries the parsed chunk_files" \
  "\"\$SZ\" dispatch list --json | grep -q '\"chunk_files_from_file_at_display_time\"' && \"\$SZ\" dispatch list --json | grep -q 'pipeline_run.rs'"
set +e
cgate_out="$("$SZ" dispatch put linear:SMOKE-6 "$CWT" claude --stage smoke-chunk --chunk .thegn/pipeline/SMOKE-7/code/chunk-2.md 2>&1)"
cgate_rc=$?
set -e
cgate_ok=1
[[ $cgate_rc -ne 0 ]] && grep -q 'chunk scope admission was refused' <<<"$cgate_out" || cgate_ok=0
grep -q 'chunk-2.md' <<<"$cgate_out" || cgate_ok=0
grep -q "row $CA_ROW" <<<"$cgate_out" || cgate_ok=0
check "dispatch put --chunk refuses an overlapping ACTIVE sibling" \
  "[[ $cgate_ok -eq 1 ]]"
check "dispatch put --chunk --force overrides the gate and says so" \
  "\"\$SZ\" dispatch put linear:SMOKE-6 '$CWT' claude --stage smoke-chunk --chunk .thegn/pipeline/SMOKE-7/code/chunk-2.md --force --force-reason 'smoke override' | grep -q forced"
set +e
cafter_out="$("$SZ" dispatch put linear:SMOKE-6 "$CWT" claude --stage smoke-chunk --chunk .thegn/pipeline/SMOKE-7/code/chunk-3.md 2>&1)"
cafter_rc=$?
set -e
cafter_ok=1
[[ $cafter_rc -ne 0 ]] && grep -q 'chunk scope admission was refused' <<<"$cafter_out" || cafter_ok=0
grep -q 'chunk-3.md' <<<"$cafter_out" || cafter_ok=0
grep -q "row $CA_ROW" <<<"$cafter_out" || cafter_ok=0
check "an after: chunk whose prerequisite is not done is refused" \
  "[[ $cafter_ok -eq 1 ]]"
# Finishing chunk-1 (done) flips the after-gate open — the normal pipeline
# order. The forced completion preserves this fixture's intended prerequisite
# state while pipeline rows without published artifacts remain gated by default.
check "a done prerequisite satisfies the after gate" \
  "\"\$SZ\" dispatch set-status '$CA_ROW' done --force --why 'smoke' >/dev/null && \"\$SZ\" dispatch put linear:SMOKE-6 '$CWT' claude --stage smoke-chunk --chunk .thegn/pipeline/SMOKE-7/code/chunk-3.md | grep -q 'queued'"

# Daemon lifecycle: spawn on an isolated socket, open a marker session over
# the unix socket, see it in `session list` and its output in `snapshot`,
# then stop it and verify the registry row + socket are gone.
if command -v curl >/dev/null 2>&1; then
  DSOCK="$TMP/d.sock"
  # The global smoke config exercises VPN parsing with a deliberately missing
  # credential. This daemon additionally launches the deterministic local
  # worker below, so pin its sandbox and resource controls off and disable VPN
  # attachment through boot-time overrides; per-request registry refresh must
  # preserve those overrides.
  "$SZ" --set sandbox.backend=none \
    --set sandbox.vpn.provider=none \
    --set sandbox.limits.cpu=off \
    --set sandbox.limits.memory=off \
    --set sandbox.limits.cpu_total=off daemon --socket "$DSOCK" &
  DPID=$!
  track_daemon "$DPID" "$DSOCK"
  # 30 s: a debug daemon on a loaded machine (the pre-push hook runs this while
  # other builds compete for CPU) took over 4 s to bind and failed a push.
  for _ in $(seq 1 300); do
    [[ -S $DSOCK ]] && break
    sleep 0.1
  done
  check "daemon binds its control socket" "[[ -S '$DSOCK' ]]"
  curl -s --unix-socket "$DSOCK" -X POST http://d/v1/sessions \
    -H 'content-type: application/json' \
    -d '{"argv":["/bin/sh","-c","echo smoke-marker; sleep 30"],"rows":24,"cols":80}' >/dev/null
  sleep 0.5
  slist_ok=1
  "$SZ" session list | grep -Eq 'sh|echo' || slist_ok=0
  check "session list shows the daemon-owned session" "[[ $slist_ok -eq 1 ]]"
  sid="$("$SZ" session list --json | sed -n 's/.*"id": "\([a-f0-9]*\)".*/\1/p' | head -1)"
  snap_ok=1
  # Drain the ANSI repaint: grep -q can close the pipe after the marker and
  # make a correct snapshot fail with BrokenPipe under pipefail.
  "$SZ" session snapshot --session "$sid" | grep -a smoke-marker >/dev/null || snap_ok=0
  check "snapshot carries the detached session's output" "[[ $snap_ok -eq 1 ]]"

  # THE-116/THE-121: the actual stage-dispatch composition, not DB-direct
  # setup. A daemon-side refusal happens after the atomic roster insert, so it
  # must name and close that row as failed rather than leaving it queued.
  set +e
  failed_stage_out="$("$SZ" session open --stage smoke-failed-open \
    --agent pipeline-smoke-agent-that-is-not-configured \
    --issue linear:SMOKE-FAILED-OPEN --worktree "$R" --json 2>&1)"
  failed_stage_rc=$?
  set -e
  failed_stage_row="$(sed -n 's/.*dispatch \([0-9][0-9]*\) session open did not complete.*/\1/p' <<<"$failed_stage_out" | head -1)"
  failed_stage_ok=1
  [[ $failed_stage_rc -ne 0 && -n $failed_stage_row ]] || failed_stage_ok=0
  "$SZ" dispatch list --json | grep -Eq \
    "\{[^}]*\"id\":$failed_stage_row,[^}]*\"status\":\"failed\"" || failed_stage_ok=0
  check "a failed stage session open names and closes its roster row" \
    "[[ $failed_stage_ok -eq 1 ]]"

  # The deterministic worker consumes the rendered handles, commits the
  # artifact, files its report, and exits. The supervisor then observes that
  # exit and verifies the tracked artifact. The smoke fixture has no configured
  # trusted gate command, so the recorded completion uses the explicit override.
  live_stage_json="$("$SZ" session open --stage smoke-live \
    --issue linear:SMOKE-LIVE --worktree "$R" --json)"
  live_stage_row="$(sed -n 's/.*\"row\":\([0-9][0-9]*\).*/\1/p' <<<"$live_stage_json")"
  live_stage_session="$(sed -n 's/.*\"session\":\"\([^\"]*\)\".*/\1/p' <<<"$live_stage_json")"
  live_stage_artifact="$(sed -n 's/.*\"artifact\":\"\([^\"]*\)\".*/\1/p' <<<"$live_stage_json")"
  live_handles_ok=1
  [[ -n $live_stage_row && -n $live_stage_session && -n $live_stage_artifact ]] || live_handles_ok=0
  check "successful stage dispatch returns row, session, and artifact handles" \
    "[[ $live_handles_ok -eq 1 ]]"
  set +e
  live_stage_wait="$("$SZ" session wait --session "$live_stage_session" \
    --until exited --timeout 15000 --json)"
  live_stage_wait_rc=$?
  set -e
  live_stage_exit_ok=1
  [[ $live_stage_wait_rc -eq 0 ]] || live_stage_exit_ok=0
  grep -q '"matched": true' <<<"$live_stage_wait" || live_stage_exit_ok=0
  grep -q '"exit_code": 0' <<<"$live_stage_wait" || live_stage_exit_ok=0
  if [[ $live_stage_exit_ok -ne 1 ]]; then
    "$SZ" session snapshot --session "$live_stage_session" --text >&2 || true
  fi
  check "stage worker exits cleanly after committing and reporting" \
    "[[ $live_stage_exit_ok -eq 1 ]]"
  set +e
  live_stage_verify_out="$("$SZ" dispatch verify "$live_stage_row" --json 2>&1)"
  live_stage_verify_rc=$?
  set -e
  check "stage worker artifact is tracked and report verifies without trusted attestation" \
    "[[ -f '$R/$live_stage_artifact' ]] && git -C '$R' ls-files --error-unmatch '$live_stage_artifact' >/dev/null 2>&1 && \
     [[ \$live_stage_verify_rc -eq 2 ]] && grep -q '\"ok\":false' <<<\"\$live_stage_verify_out\" && \
     grep -q '\"report_present\":true' <<<\"\$live_stage_verify_out\" && \
     grep -q '\"report_gate_valid\":true' <<<\"\$live_stage_verify_out\" && \
     grep -q 'trusted_gate' <<<\"\$live_stage_verify_out\" && grep -q 'worker_gate_claim' <<<\"\$live_stage_verify_out\""
  set +e
  live_untrusted_done_out="$("$SZ" dispatch set-status "$live_stage_row" "done" 2>&1)"
  live_untrusted_done_rc=$?
  set -e
  live_untrusted_done_ok=1
  [[ $live_untrusted_done_rc -ne 0 ]] && grep -q 'dispatch gate' <<<"$live_untrusted_done_out" || live_untrusted_done_ok=0
  check "stage worker's unforced done is refused without a trusted gate attestation" \
    "[[ $live_untrusted_done_ok -eq 1 ]]"
  check "verified stage-worker row records an explicit forced completion" \
    "\"\$SZ\" dispatch set-status '$live_stage_row' done --force --why 'smoke: no gate configured' | grep -q forced"

  # Orchestration control routes over the same socket (THE-57): the dispatch
  # roster records and re-statuses a row, and `worktrees.create` spins up a
  # worktree from a branch — both real ControlApi paths, exercised end-to-end.
  curl -s --unix-socket "$DSOCK" -X POST http://d/v1/dispatches \
    -H 'content-type: application/json' \
    -d "{\"issue_id\":\"smoke:1\",\"worktree_path\":\"$R\",\"agent_name\":\"claude\"}" >/dev/null
  disp_json="$(curl -s --unix-socket "$DSOCK" http://d/v1/dispatches)"
  check "dispatches.put + dispatches.list round-trip over HTTP" \
    "grep -q 'smoke:1' <<<'$disp_json' && grep -q '\"queued\"' <<<'$disp_json'"
  wc_json="$(curl -s --unix-socket "$DSOCK" -X POST http://d/v1/worktrees \
    -H 'content-type: application/json' \
    -d "{\"repo\":\"$R\",\"branch\":\"smoke-create\"}")"
  check "worktrees.create makes a worktree over HTTP" \
    "grep -q '\"branch\":\"smoke-create\"' <<<'$wc_json' && \
     git -C '$R' worktree list --porcelain | grep -q 'smoke-create'"

  stop_fixture_daemon "$DPID" "$DSOCK" "daemon cleanup unlinks the socket"
  if command -v sqlite3 >/dev/null 2>&1; then
    rows="$(sqlite3 "$XDG_STATE_HOME/thegn/thegn.db" 'SELECT count(*) FROM daemons' 2>/dev/null || echo 0)"
    check "daemon cleanup removes its registry row" "[[ '$rows' -eq 0 ]]"
  fi
else
  echo "  skip daemon lifecycle (curl not on PATH)"
fi

# CLI verbs never spawn a daemon as a side effect — only PANE spawns lazily
# ensure one (the default-on [daemon] routes panes, not verbs). Every verb
# above ran daemon-less; no socket may exist on either default path.
DEFAULT_ENDPOINT="$("$SZ" doctor --json | sed -n 's/.*"endpoint"[[:space:]]*:[[:space:]]*"\([^\"]*\)".*/\1/p' | head -n 1)"
check "CLI verbs never spawn a daemon" \
  "[[ -n \"$DEFAULT_ENDPOINT\" && ! -S \"$DEFAULT_ENDPOINT\" && ! -S \"$XDG_RUNTIME_DIR/thegn/daemon.sock\" && ! -S \"$XDG_STATE_HOME/thegn/run/daemon.sock\" ]]"
FALLBACK_ENDPOINT="$(env -u XDG_RUNTIME_DIR "$SZ" doctor --json | sed -n 's/.*"endpoint"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
FALLBACK_PARENT="$(dirname "$FALLBACK_ENDPOINT")"
FALLBACK_PARENT_BEFORE=0
if [[ -n $FALLBACK_ENDPOINT && $FALLBACK_PARENT == "/tmp/thegn-$(id -u)-"* ]]; then
  rm -rf "$FALLBACK_PARENT"
fi
[[ -d $FALLBACK_PARENT ]] && FALLBACK_PARENT_BEFORE=1
env -u XDG_RUNTIME_DIR "$SZ" doctor --json >/dev/null
check "doctor resolves an absent fallback socket without creating it" \
  "[[ -n \"$FALLBACK_ENDPOINT\" && ! -S \"$FALLBACK_ENDPOINT\" && ( ( $FALLBACK_PARENT_BEFORE -eq 1 && -d \"$FALLBACK_PARENT\" ) || ( $FALLBACK_PARENT_BEFORE -eq 0 && ! -e \"$FALLBACK_PARENT\" ) ) ]]"
if [[ ! -d "/run/user/$(id -u)" ]]; then
  check "doctor fallback endpoint is uid-scoped under /tmp" \
    "[[ \"$FALLBACK_ENDPOINT\" == *\"thegn-$(id -u)-\"* ]]"
fi

# Daemon endpoint safety: reject a symlinked parent, harden an owned writable
# parent, and bind the same default endpoint that doctor resolves.
mkdir "$TMP/sock-real"
ln -s "$TMP/sock-real" "$TMP/sock-link"
EP_SYMLINK_RC=0
timeout -k 5 20 "$SZ" daemon --socket "$TMP/sock-link/d.sock" \
  >"$TMP/sock-link.out" 2>&1 || EP_SYMLINK_RC=$?
EP_SYMLINK_REFUSED=0
[[ $EP_SYMLINK_RC -ne 0 && $EP_SYMLINK_RC -ne 124 ]] &&
  grep -Fq 'move [daemon] socket into a private directory' "$TMP/sock-link.out" &&
  EP_SYMLINK_REFUSED=1
check "daemon refuses a symlinked socket parent" "[[ $EP_SYMLINK_REFUSED -eq 1 ]]"
check "a refused daemon binds nothing" "[[ ! -S '$TMP/sock-real/d.sock' ]]"

mkdir "$TMP/sock-gw"
chmod 0770 "$TMP/sock-gw"
EP_GW_SOCKET="$TMP/sock-gw/d.sock"
"$SZ" daemon --socket "$EP_GW_SOCKET" &
EP_GW_PID=$!
track_daemon "$EP_GW_PID" "$EP_GW_SOCKET"
EP_WAIT=0
while [[ $EP_WAIT -lt 40 && ! -S $EP_GW_SOCKET ]]; do
  sleep 0.1
  EP_WAIT=$((EP_WAIT + 1))
done
check "daemon binds under a hardened private parent" "[[ -S '$EP_GW_SOCKET' ]]"
EP_GW_MODE="$(stat -c %a "$TMP/sock-gw" 2>/dev/null || stat -f %Lp "$TMP/sock-gw")"
check "daemon tightens its socket parent to 0700" "[[ '$EP_GW_MODE' == 700 ]]"
stop_fixture_daemon "$EP_GW_PID" "$EP_GW_SOCKET" \
  "hardened-parent daemon exits and unlinks its socket"

"$SZ" daemon &
EP_DEFAULT_PID=$!
track_daemon "$EP_DEFAULT_PID" "$DEFAULT_ENDPOINT"
EP_WAIT=0
while [[ $EP_WAIT -lt 40 && (-z $DEFAULT_ENDPOINT || ! -S $DEFAULT_ENDPOINT) ]]; do
  sleep 0.1
  EP_WAIT=$((EP_WAIT + 1))
done
check "daemon binds the default-resolved endpoint" \
  "[[ -n \"$DEFAULT_ENDPOINT\" && -S \"$DEFAULT_ENDPOINT\" ]]"
EP_RUNNING_ENDPOINT="$("$SZ" doctor --json | sed -n 's/.*"endpoint"[[:space:]]*:[[:space:]]*"\([^\"]*\)".*/\1/p' | head -n 1)"
check "doctor reports the same endpoint while the daemon runs" \
  "[[ -n \"$DEFAULT_ENDPOINT\" && \"$EP_RUNNING_ENDPOINT\" == \"$DEFAULT_ENDPOINT\" ]]"
stop_fixture_daemon "$EP_DEFAULT_PID" "$DEFAULT_ENDPOINT" \
  "default-endpoint daemon exits and unlinks its socket"
if command -v sqlite3 >/dev/null 2>&1; then
  EP_DEFAULT_ROWS="$(sqlite3 "$XDG_STATE_HOME/thegn/thegn.db" \
    'SELECT count(*) FROM daemons' 2>/dev/null || echo 1)"
  check "default-endpoint daemon registry row is removed" "[[ '$EP_DEFAULT_ROWS' -eq 0 ]]"
fi

# Explicit close kills: DELETE on a session ends its child (the close-a-pane
# contract at the API level). The row itself lingers briefly — `daemon/
# tombstone.rs` keeps a corpse on purpose so a supervisor can read a session's
# result without racing the moment of exit — so "killed" is the row being
# *marked finished*, not the row vanishing.
if command -v curl >/dev/null 2>&1; then
  DSOCK2="$TMP/d2.sock"
  "$SZ" daemon --socket "$DSOCK2" &
  D2PID=$!
  track_daemon "$D2PID" "$DSOCK2"
  for _ in $(seq 1 40); do
    [[ -S $DSOCK2 ]] && break
    sleep 0.1
  done
  curl -s --unix-socket "$DSOCK2" -X POST http://d/v1/sessions \
    -H 'content-type: application/json' \
    -d '{"argv":["/bin/sh","-c","sleep 30"],"rows":24,"cols":80}' >/dev/null
  sleep 0.3
  ksid="$("$SZ" session list --json | sed -n 's/.*"id": "\([a-f0-9]*\)".*/\1/p' | head -1)"
  kill_ok=1
  # An empty id would make every grep below match vacuously and "pass".
  [[ -n $ksid ]] || kill_ok=0
  "$SZ" session list --json 2>/dev/null | grep -q '"exited_at_ms"' && kill_ok=0
  curl -s --unix-socket "$DSOCK2" -X DELETE "http://d/v1/sessions/$ksid" >/dev/null
  sleep 0.5
  "$SZ" session list --json 2>/dev/null | grep -q '"exited_at_ms"' || kill_ok=0
  check "DELETE kills the session (explicit close = kill)" "[[ $kill_ok -eq 1 ]]"
  stop_fixture_daemon "$D2PID" "$DSOCK2" \
    "explicit close daemon exits and unlinks its socket"
  if command -v sqlite3 >/dev/null 2>&1; then
    d2_daemon_rows="$(sqlite3 "$XDG_STATE_HOME/thegn/thegn.db" \
      'SELECT count(*) FROM daemons' 2>/dev/null || echo 1)"
    check "explicit close daemon registry row is removed" \
      "[[ '$d2_daemon_rows' -eq 0 ]]"
  fi
else
  echo "  skip close-kill check (curl not on PATH)"
fi

# --- one-time superzej -> thegn migration -----------------------------------
# Seed old-brand state/config/app-home in a fresh throwaway HOME, run any CLI
# verb, and assert the startup migration renamed everything (marker included).
MIG="$(mktemp -d)"
mkdir -p "$MIG/.local/state/superzej" "$MIG/.config/superzej" "$MIG/.superzej/worktrees"
printf 'stale' >"$MIG/.local/state/superzej/superzej.db"
printf 'worktrees_dir = "%s/wt"\n' "$MIG" >"$MIG/.config/superzej/config.toml"
env HOME="$MIG" XDG_CONFIG_HOME="$MIG/.config" XDG_STATE_HOME="$MIG/.local/state" \
  "$SZ" repos >/dev/null 2>&1 || true
check "migration moved the state dir + db" \
  "[[ -f '$MIG/.local/state/thegn/thegn.db' && ! -e '$MIG/.local/state/superzej' ]]"
check "migration moved the config dir" \
  "[[ -f '$MIG/.config/thegn/config.toml' && ! -e '$MIG/.config/superzej' ]]"
check "migration moved the app home" \
  "[[ -d '$MIG/.thegn/worktrees' && ! -e '$MIG/.superzej' ]]"
check "migration wrote its forensics marker" \
  "[[ -f '$MIG/.thegn/.migrated-from-superzej' ]]"
check "migration honors THEGN_NO_MIGRATE" \
  "mkdir -p '$MIG/.config/superzej' && env HOME='$MIG' XDG_CONFIG_HOME='$MIG/.config' XDG_STATE_HOME='$MIG/.local/state' THEGN_NO_MIGRATE=1 \"\$SZ\" repos >/dev/null 2>&1 || true; [[ -d '$MIG/.config/superzej' ]]"
rm -rf "$MIG"

# --- release channels (stable vs dev) -------------------------------------
# The smoke run above is dev-channel; here we assert graduated host inventory,
# a dev-only refusal, and stable-channel config behavior. The Lead kill switch
# (`pause`/`resume`/`status`) works on every channel.
echo "release channels:"
check "stable channel allows the graduated host inventory" \
  "env THEGN_CHANNEL=stable \"\$SZ\" host list >/dev/null 2>&1"
check "stable channel keeps the Lead status command" \
  "env THEGN_CHANNEL=stable \"\$SZ\" lead status >/dev/null 2>&1"
check "stable channel refuses a dev-only command and names the channel" \
  "set +e; out=\$(env THEGN_CHANNEL=stable \"\$SZ\" worker list 2>&1); rc=\$?; set -e; \
   [[ \$rc -eq 1 ]] && grep -q 'dev-channel feature' <<<\"\$out\""
check "dev channel allows the Lead command" \
  "env THEGN_CHANNEL=dev \"\$SZ\" lead status >/dev/null 2>&1"
check "dev channel allows the graduated host inventory" \
  "env THEGN_CHANNEL=dev \"\$SZ\" host list >/dev/null 2>&1"
check "doctor reports stable remote support and the safe loopback transport" \
  "env THEGN_CHANNEL=stable \"\$SZ\" doctor --json | grep -q '\"channel\": \"stable\"' && env THEGN_CHANNEL=stable \"\$SZ\" doctor --json | sed -n '/\"features\"/,/}/p' | grep -q '\"remote\": true' && env THEGN_CHANNEL=stable \"\$SZ\" doctor | grep -q '^  remote        safe-loopback (direct)'"
check "doctor reports the dev channel + dev-only remote extras on" \
  "env THEGN_CHANNEL=dev \"\$SZ\" doctor --json | sed -n '/\"features\"/,/}/p' | grep -q '\"remote\": true'"
# The provider-seams registry: every configured seam reports a probe, and
# the text twin prints the same section.
check "doctor --json lists providers with seam/id/availability" \
  "\"\$SZ\" doctor --json | grep -q '\"seam\": \"' && \"\$SZ\" doctor --json | grep -q '\"availability\": {'"
check "doctor reports a Providers section" \
  "\"\$SZ\" doctor | grep -q '^Providers'"
check "plugin list is empty-clean and check passes with no plugins" \
  "\"\$SZ\" plugin list | grep -q 'no plugins configured' && \"\$SZ\" plugin check | grep -q 'plugins: ok'"
CHCFG="$TMP/channel.toml"
printf '[lead]\n\n[observe]\nenabled = false\n' >"$CHCFG"
check "stable clamps the dev-only lead" \
  "! env THEGN_CHANNEL=stable \"\$SZ\" --config '$CHCFG' config show | grep -q '^\[lead\]'"
check "dev honours the same config" \
  "env THEGN_CHANNEL=dev \"\$SZ\" --config '$CHCFG' config show | grep -q '^\[lead\]'"
check "a retired [observe] section still loads and is dropped" \
  "\"\$SZ\" --config '$CHCFG' config show >/dev/null && ! \"\$SZ\" --config '$CHCFG' config show | grep -q '^\[observe\]'"

# Closed-pipe regressions: a reader that hangs up mid-drain/land must not
# strand a claimed row or skip the roster/DB bookkeeping after the ref moved.
MP2="$("$SZ" wt new smoke-pipe-drain --repo "$R")"
MB2="$(git -C "$MP2" symbolic-ref --short HEAD)"
echo p >"$MP2/pipe-drain.txt"
git -C "$MP2" add -f -A && git -C "$MP2" commit -q -m "smoke pipe drain"
check "merge drain with a closed stdout pipe still records the landed row" \
  "\"\$SZ\" merge add '$MP2' >/dev/null && (\"\$SZ\" merge drain | true); [[ \$(sqlite3 \"$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT count(*) FROM merge_queue WHERE branch='$MB2' AND status='landed'\") -eq 1 ]]"
MP3="$("$SZ" wt new smoke-pipe-land --repo "$R")"
MB3="$(git -C "$MP3" symbolic-ref --short HEAD)"
echo p >"$MP3/pipe-land.txt"
git -C "$MP3" add -f -A && git -C "$MP3" commit -q -m "smoke pipe land"
MT3="$(git -C "$MP3" rev-parse HEAD)"
# Ask git directly, NOT `git log | grep -q`: grep -q exits on its first match,
# git log then dies of SIGPIPE, and `set -o pipefail` fails the check even when
# the land advanced the target.
check "land with a closed stdout pipe still advances the target" \
  "(\"\$SZ\" land --worktree '$MP3' | true); git -C '$R' merge-base --is-ancestor '$MT3' main"
# shellcheck disable=SC2034 # read by the check body below through eval
pipe_land_roster="$("$SZ" dispatch list --json)"
MT3_FOLD="$(git -C "$R" rev-parse main)"
check "land with a closed stdout pipe records the landed row" \
  "[[ \$(sqlite3 \"\$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT status || '|' || result_oid FROM merge_queue WHERE branch='$MB3'\") == 'landed|$MT3_FOLD' ]]"
check "land with a closed stdout pipe records one roster row" \
  "printf '%s' \"\$pipe_land_roster\" | python3 -c 'import json,sys; rows=json.load(sys.stdin); hits=[row for row in rows if row[\"issue_id\"].startswith(\"local:${MB3//\//-}\")]; assert len(hits) == 1, rows'"

MP4="$("$SZ" wt new smoke-pipe-land-closed --repo "$R")"
MB4="$(git -C "$MP4" symbolic-ref --short HEAD)"
echo p >"$MP4/pipe-land-closed.txt"
git -C "$MP4" add -f -A && git -C "$MP4" commit -q -m "smoke pipe land closed"
MT4="$(git -C "$MP4" rev-parse HEAD)"
check "land with stdout closed records the landed row" \
  "\"\$SZ\" land --worktree '$MP4' 1>&-; [[ \$(sqlite3 \"\$XDG_STATE_HOME/thegn/thegn.db\" \"SELECT status || '|' || result_oid FROM merge_queue WHERE branch='$MB4'\") == \"landed|\$(git -C '$R' rev-parse main)\" ]]"
check "land with stdout closed still advances the target" \
  "git -C '$R' merge-base --is-ancestor '$MT4' main"

echo
if [[ $fail -eq 0 ]]; then
  printf '\033[32mall smoke checks passed\033[0m\n'
else
  printf '\033[31msmoke test FAILED\033[0m\n'
  exit 1
fi
