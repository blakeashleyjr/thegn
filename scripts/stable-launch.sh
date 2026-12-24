#!/bin/sh
# The stable `thegn` entry point must not inherit the managed dev pane roots.
set -eu

dev_state="${HOME:-}/.thegn-devel/state"
dev_config="${HOME:-}/.config/thegn-dev"
if [ "${THEGN_INSTANCE_SELECTED:-}" != 1 ] && [ "${THEGN_CHANNEL:-}" = dev ] \
  && { [ "${XDG_STATE_HOME:-}" = "$dev_state" ] || [ "${THEGN_CONFIG_DIR:-}" = "$dev_config" ]; }; then
  unset THEGN_CHANNEL THEGN_DIR THEGN_NO_MIGRATE THEGN_PROFILE THEGN_DEFAULT_STATE_HOME
  unset THEGN_BIN THEGN_DEVEL_BIN THEGN_INSTANCE_SELECTED
  unset THEGN_CONTROL_SOCKET THEGN_CONTROL_ADDR THEGN_CONTROL_TOKEN THEGN_SESSION_ID
  unset THEGN_WORKTREE THEGN_BRANCH THEGN_WORKSPACE THEGN_REPO_ROOT THEGN_SANDBOX
  unset THEGN_SANDBOX_NETWORK THEGN_SANDBOX_ENABLED THEGN_FORKED_FROM THEGN_FORK_SCROLLBACK
  unset THEGN_ROUTE_TOKEN THEGN_ROUTE_ORIGIN THEGN_PROMPT THEGN_EVENT THEGN_CONFIG_DIR
  unset XDG_STATE_HOME XDG_CONFIG_HOME
  export XDG_STATE_HOME="${HOME:-}/.local/state"
  export XDG_CONFIG_HOME="${HOME:-}/.config"
  export THEGN_CONFIG_DIR="${HOME:-}/.config/thegn"
fi
exec "@THEGN_REAL_BIN@" "$@"
