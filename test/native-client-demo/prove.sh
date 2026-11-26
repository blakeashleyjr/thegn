#!/usr/bin/env bash
# Prove the browser path against a running serve-demo.sh backend, with curl
# standing in for the browser: CORS preflight, pairing, an authenticated list,
# a WebSocket ticket, and the ticket-authenticated upgrade.
#
#   test/native-client-demo/prove.sh /tmp/thegn-webdemo.XXXXXX/demo.env
#
# Consumes the demo's single-use pairing code: open the printed link OR run
# this, not both (or mint another code with `thegn pair new`).
# check() evals its condition later, so the conditions are single-quoted on
# purpose and the variables they read look unused to shellcheck.
# shellcheck disable=SC2016,SC2034
set -euo pipefail

env_file="${1:?usage: prove.sh <demo.env from serve-demo.sh>}"
# shellcheck disable=SC1090
. "$env_file"
: "${API:?}" "${ORIGIN:?}" "${CODE:?}"
foreign="http://127.0.0.1:1"
fail=0

step() { printf '\n== %s\n' "$*"; }
check() {
  if eval "$2"; then echo "   ok: $1"; else
    echo "   FAILED: $1"
    fail=1
  fi
}
json() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }
redact() { sed -E 's/(tg[cpw]1_[0-9a-f]{4})[0-9a-f_]+/\1…/g'; }

step "CORS preflight from the configured origin ($ORIGIN)"
pre_ok="$(curl -sS -i -X OPTIONS "$API/v1/auth/ws-ticket" \
  -H "Origin: $ORIGIN" -H 'Access-Control-Request-Method: POST' \
  -H 'Access-Control-Request-Headers: authorization,content-type' | tr -d '\r')"
printf '%s\n' "$pre_ok" | grep -iE '^(HTTP/|access-control-)'
check "allow-origin echoes $ORIGIN" \
  'printf "%s\n" "$pre_ok" | grep -qix "access-control-allow-origin: $ORIGIN"'
check "authorization is an allowed header" \
  'printf "%s\n" "$pre_ok" | grep -i "^access-control-allow-headers:" | grep -qi authorization'

step "CORS preflight from a foreign origin ($foreign)"
pre_bad="$(curl -sS -i -X OPTIONS "$API/v1/auth/ws-ticket" \
  -H "Origin: $foreign" -H 'Access-Control-Request-Method: POST' \
  -H 'Access-Control-Request-Headers: authorization' | tr -d '\r')"
printf '%s\n' "$pre_bad" | grep -iE '^(HTTP/|access-control-)' || true
check "no allow-origin for a foreign origin" \
  '! printf "%s\n" "$pre_bad" | grep -qi "^access-control-allow-origin:"'

step "POST /v1/pair (the code is the credential)"
paired="$(curl -sS -X POST "$API/v1/pair" -H "Origin: $ORIGIN" \
  -H 'Content-Type: application/json' \
  -d "{\"code\":\"$CODE\",\"label\":\"curl-proof\"}" -D "${TMPDIR:-/tmp}/prove-pair.h")"
tr -d '\r' <"${TMPDIR:-/tmp}/prove-pair.h" | grep -iE '^(HTTP/|access-control-allow-origin)'
rm -f "${TMPDIR:-/tmp}/prove-pair.h"
printf '%s\n' "$paired" | redact
token="$(printf '%s' "$paired" | json '["token"]')"
check "got a tgc1_ control token" '[[ "$token" == tgc1_* ]]'
again="$(curl -sS -o /dev/null -w '%{http_code}' -X POST "$API/v1/pair" \
  -H 'Content-Type: application/json' -d "{\"code\":\"$CODE\",\"label\":\"x\"}")"
check "the code is single-use (second redeem → $again)" '[ "$again" = 401 ]'

step "GET /v1/sessions with the bearer token"
sessions="$(curl -sS "$API/v1/sessions" -H "Authorization: Bearer $token" -H "Origin: $ORIGIN")"
printf '%s' "$sessions" | python3 -c 'import json,sys
for s in json.load(sys.stdin)["sessions"]: print("  ", s["id"], s.get("rows"), "x", s.get("cols"), s.get("program", "")[:60])'
session="$(printf '%s' "$sessions" | json '["sessions"][0]["id"]')"
check "at least one session" '[ -n "$session" ]'

mint() {
  curl -sS -X POST "$API/v1/auth/ws-ticket" -H "Authorization: Bearer $token" -H "Origin: $ORIGIN"
}
upgrade() { # $1 = Sec-WebSocket-Protocol value (may be empty)
  local proto=()
  [ -n "$1" ] && proto=(-H "Sec-WebSocket-Protocol: $1")
  # The attach streams until the timeout; only the response head matters.
  curl -sS --http1.1 --max-time 2 -o /dev/null -D - \
    "$API/v1/sessions/$session/attach?client_id=curl-proof&rows=24&cols=80&observer=true&history=false" \
    -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' \
    -H "Sec-WebSocket-Key: $(head -c 16 /dev/urandom | base64)" -H "Origin: $ORIGIN" \
    "${proto[@]}" 2>/dev/null | tr -d '\r' || true
}

step "POST /v1/auth/ws-ticket"
minted="$(mint)"
printf '%s\n' "$minted" | redact
ticket="$(printf '%s' "$minted" | json '["ticket"]')"
protocols="$(printf '%s' "$minted" | python3 -c 'import json,sys; print(",".join(json.load(sys.stdin)["protocols"]))')"
check "ticket is tgw1_" '[[ "$ticket" == tgw1_* ]]'
check "protocols = [thegn.v1, thegn.ticket.<ticket>]" \
  '[ "$protocols" = "thegn.v1,thegn.ticket.$ticket" ]'

step "WebSocket upgrade offering [thegn.v1, thegn.ticket.<ticket>] (observer attach)"
head1="$(upgrade "thegn.v1, thegn.ticket.$ticket")"
printf '%s\n' "$head1" | grep -iE '^(HTTP/|upgrade|connection|sec-websocket-)'
check "101 Switching Protocols" 'printf "%s\n" "$head1" | grep -q "^HTTP/1.1 101"'
check "server echoes only thegn.v1" \
  'printf "%s\n" "$head1" | grep -qix "sec-websocket-protocol: thegn.v1"'

step "the same ticket again (single-use)"
head2="$(upgrade "thegn.v1, thegn.ticket.$ticket")"
printf '%s\n' "$head2" | grep -E '^HTTP/' || true
check "reused ticket refused with 401" 'printf "%s\n" "$head2" | grep -q "^HTTP/1.1 401"'

step "no credential at all"
head3="$(upgrade "thegn.v1")"
printf '%s\n' "$head3" | grep -E '^HTTP/' || true
check "refused with 401" 'printf "%s\n" "$head3" | grep -q "^HTTP/1.1 401"'

echo
if [ "$fail" = 0 ]; then echo "prove: ALL CHECKS PASSED"; else
  echo "prove: SOME CHECKS FAILED"
  exit 1
fi
