#!/usr/bin/env bash
# Probe a self-hosted iroh relay: GET <url>/healthz over HTTPS with full
# certificate verification (never --insecure).
#
# Usage: check.sh https://relay.example.com
#
# Exit codes: 0 healthy; 1 down (connect failure, TLS/certificate failure or
# non-2xx status); 64 usage error; 69 curl missing.
#
# Environment:
#   IROH_RELAY_CHECK_TIMEOUT     seconds before giving up (default 10)
#   IROH_RELAY_CHECK_ALLOW_HTTP  TEST ONLY: when 1, also accept plain
#                                http://127.0.0.1 and http://localhost URLs so
#                                the selftest can use a local stub server.
set -euo pipefail

usage() {
  echo "usage: check.sh https://<relay-host>" >&2
  exit 64
}

[[ $# -eq 1 ]] || usage
url="$1"
url="${url%/}"
timeout="${IROH_RELAY_CHECK_TIMEOUT:-10}"
protos='=https'

case "$url" in
https://?*) ;;
http://127.0.0.1 | http://127.0.0.1[:/]* | http://localhost | http://localhost[:/]*)
  if [[ ${IROH_RELAY_CHECK_ALLOW_HTTP:-} != 1 ]]; then
    echo "down: $url: refusing plain http; the relay must be probed over https" >&2
    exit 1
  fi
  protos='=http,https'
  ;;
*)
  echo "down: $url: not an https:// URL" >&2
  exit 1
  ;;
esac

if ! curl --version >/dev/null 2>&1; then
  echo "check.sh: curl is required but was not found on PATH" >&2
  exit 69
fi

status=0
err="$(curl --silent --show-error --fail --output /dev/null \
  --max-time "$timeout" --proto "$protos" --proto-redir "$protos" \
  "$url/healthz" 2>&1)" || status=$?

if [[ $status -eq 0 ]]; then
  echo "ok: $url"
  exit 0
fi

case "$status" in
6) reason="cannot resolve host" ;;
7) reason="connection refused or unreachable" ;;
28) reason="timed out after ${timeout}s" ;;
22) reason="unhealthy HTTP status" ;;
35 | 51 | 53 | 54 | 58 | 59 | 60 | 66 | 77 | 80 | 82 | 83 | 90 | 91) reason="TLS or certificate failure" ;;
*) reason="curl exit $status" ;;
esac
echo "down: $url: $reason${err:+ ($err)}" >&2
exit 1
