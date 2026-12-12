#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck disable=SC1091
source "$HERE/env.sh"

check_env() {
  local expected_rollups="$1"
  perf_make_tmp
  perf_sandbox_off_default
  [[ $CLAUDE_CONFIG_DIR == "$PERF_TMP"/* ]]
  [[ $CODEX_HOME == "$PERF_TMP"/* ]]
  [[ $HERMES_HOME == "$PERF_TMP"/* ]]
  [[ $PI_CODING_AGENT_DIR == "$PERF_TMP"/* ]]
  [[ $GEMINI_CLI_HOME == "$PERF_TMP"/* ]]
  if [ "$expected_rollups" = true ]; then
    grep -Fxq 'enabled = true' "$XDG_CONFIG_HOME/thegn/config.toml"
    grep -Fxq 'token_rollups = true' "$XDG_CONFIG_HOME/thegn/config.toml"
  else
    grep -Fxq 'token_rollups = false' "$XDG_CONFIG_HOME/thegn/config.toml"
  fi
  rm -rf "$PERF_TMP"
}

(
  unset TG_PERF_TOKEN_ROLLUPS
  export CLAUDE_CONFIG_DIR=/ambient/claude CODEX_HOME=/ambient/codex
  export HERMES_HOME=/ambient/hermes PI_CODING_AGENT_DIR=/ambient/pi
  export GEMINI_CLI_HOME=/ambient/gemini
  check_env false
)

(
  export TG_PERF_TOKEN_ROLLUPS=1
  check_env true
)

echo 'perf environment isolation: ok'
