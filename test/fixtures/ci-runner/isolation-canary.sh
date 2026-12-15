#!/usr/bin/env bash
# Run as an ordinary Actions step inside a generated per-job systemd unit.
set -euo pipefail

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

case "${1:-first}" in
  first)
    [[ ${HOME:-} == /run/thegn-ci-job-*/home ]] || fail "unexpected synthetic HOME: ${HOME:-unset}"
    [[ -z ${CARGO_HOME:-} && -z ${SCCACHE_DIR:-} ]] || fail 'shared writable compiler cache is configured'
    [[ -z ${GH_PAT:-} && -z ${NIX_GITHUB_TOKEN:-} ]] || fail 'an administration or Nix token reached the job'
    [[ ":$PATH:" != *'/gha-cache/cargo/bin:'* ]] || fail 'cache bin directory is on PATH'
    for credential_path in "$HOME/.config/gh" "$HOME/.ssh" "$HOME/.gnupg" \
      "$HOME/.git-credentials" "$HOME/.docker/config.json"; do
      [[ ! -e $credential_path ]] || fail "credential state is present at $credential_path"
    done
    [[ ! -r /etc/thegn-ci/registration.token ]] || fail 'runner registration credential is readable'
    [[ ! -e /var/lib/thegn-ci/runners/runner-1 ]] || fail 'sibling runner state is visible'
    [[ ! -e /run/thegn ]] || fail 'thegn control socket namespace is visible'
    [[ ! -e /root/.ssh ]] || fail 'host root SSH state is visible'
    if touch /etc/thegn-ci/canary-write-probe 2>/dev/null; then
      rm -f -- /etc/thegn-ci/canary-write-probe
      fail 'host configuration directory is writable'
    fi
    if touch /nix/store/thegn-canary-write-probe 2>/dev/null; then
      rm -f -- /nix/store/thegn-canary-write-probe
      fail 'Nix store is writable from the job'
    fi
    printf '%s\n' planted >"$HOME/.thegn-ci-canary"
    ;;
  following)
    [[ ${HOME:-} == /run/thegn-ci-job-*/home ]] || fail "unexpected synthetic HOME: ${HOME:-unset}"
    [[ ! -e $HOME/.thegn-ci-canary ]] || fail 'a file persisted into the next job HOME'
    ;;
  *)
    fail 'usage: isolation-canary.sh [first|following]'
    ;;
esac
