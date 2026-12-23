#!/usr/bin/env bash
# scripts/spikes/lib-cases.sh — JSON-lines case runner for on-device spikes
# (WS05-P0-01, WS05-P0-06, and anything else that wants one evidence line per
# check). Source AFTER lib.sh. bash 3.2 safe (stock macOS).
#
#   sc_init ITEM OUTDIR        evidence file is OUTDIR/ITEM.evidence.jsonl
#   sc_case ID EXPECT cmd...   run cmd (timeout $SC_TIMEOUT, default 30 s), append one
#                              JSON line: {id,macos,arch,thegn_commit,cmd,argv,rc,expect,
#                              stdout_sha,stdout_head,stderr_head,verdict}
#                              EXPECT: rc0 | rcnz | <integer rc> | any
#                              verdict: pass | fail | recorded | skipped-not-installed
#                              SC_NEEDS=tool overrides the presence check (default: argv[0]).
#                              Raw output is saved as OUTDIR/ITEM/ID.out and ID.err.
#   sc_skip ID REASON          record a skipped line without running anything
#   sc_verdict TEXT            final line, also echoed to stdout

SC_COMMIT="unknown"
SC_SOURCE_MODIFIED="unknown"

sc_json() { # sc_json STRING -> quoted JSON string
  printf '%s' "$1" | sp_json_str
}

sc_source_modified_json() {
  case "$SC_SOURCE_MODIFIED" in
  true | false) printf '%s' "$SC_SOURCE_MODIFIED" ;;
  *) sc_json "$SC_SOURCE_MODIFIED" ;;
  esac
}

sc_json_head() { # sc_json_head PATH -> quoted JSON string for at most 400 captured bytes
  python3 - "$1" <<'PY'
import json, sys

with open(sys.argv[1], "rb") as capture:
    head = capture.read(400).decode("utf-8", "replace")
print(json.dumps(head, ensure_ascii=True), end="")
PY
}

sc_init() {
  umask 077
  SP_ITEM="$1"
  [ -n "${2:-}" ] || sp_die "usage: $0 OUTDIR   (see docs/superpowers/specs/sandbox-remote-spikes/${SP_ITEM}.md)"
  SP_OUT="$2"
  mkdir -p "$SP_OUT/$SP_ITEM"
  SP_EVID="$SP_OUT/$SP_ITEM.evidence.jsonl"
  python3 - "$SP_OUT/$SP_ITEM" <<'PY' || sp_die "evidence directory must be owned by this user and private (mode 0700)"
import os, stat, sys
p = os.stat(sys.argv[1], follow_symlinks=False)
if not stat.S_ISDIR(p.st_mode) or p.st_uid != os.getuid() or (p.st_mode & 0o077):
    raise SystemExit(1)
PY
  [ ! -e "$SP_EVID" ] && [ ! -L "$SP_EVID" ] || sp_die "evidence already exists: $SP_EVID (choose a new OUTDIR)"
  : >"$SP_EVID"
  SC_COMMIT="${THEGN_SOURCE_COMMIT:-$(git -C "$(dirname "${BASH_SOURCE[0]}")/../.." rev-parse HEAD 2>/dev/null || echo unknown)}"
  SC_SOURCE_MODIFIED="${THEGN_SOURCE_MODIFIED:-unknown}"
  SC_MACOS="$(sw_vers -productVersion 2>/dev/null || uname -sr)"
  SC_ARCH="$(uname -m)"
  SC_HOST="$(hostname 2>/dev/null || true)"
  export SP_REDACT_USER="${USER:-$(id -un)}" SP_REDACT_HOST="$SC_HOST"
  script_path="$(printf '%s' "$0" | sp_redact)"
  printf '{"id":"_meta","item":"%s","date_utc":"%s","macos":%s,"arch":"%s","thegn_commit":%s,"source_modified":%s,"script":%s}\n' \
    "$SP_ITEM" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$(sc_json "$SC_MACOS")" "$SC_ARCH" \
    "$(sc_json "$SC_COMMIT")" "$(sc_source_modified_json)" "$(sc_json "$script_path")" >>"$SP_EVID"
}

sc_line() { # sc_line ID CMD_JSON RC EXPECT SHA OUT ERR VERDICT [ARGV_JSON [OUTPUTS_JSON]]
  local command_text command_json stdout_text stderr_text stdout_json stderr_json argv_json
  command_text="$(printf '%s' "$2" | sp_redact)"
  case "$command_text" in
  \[*) command_json="$command_text" ;;
  *) command_json="$(sc_json "$command_text")" ;;
  esac
  argv_json="${9:-[]}"
  if [ "${10:-0}" = 1 ]; then
    stdout_json="$6"
    stderr_json="$7"
  else
    stdout_text="$(printf '%s' "$6" | sp_redact)"
    stderr_text="$(printf '%s' "$7" | sp_redact)"
    stdout_json="$(sc_json "$stdout_text")"
    stderr_json="$(sc_json "$stderr_text")"
  fi
  printf '{"id":%s,"macos":%s,"arch":%s,"thegn_commit":%s,"source_modified":%s,"cmd":%s,"argv":%s,"rc":%s,"expect":%s,"stdout_sha":%s,"stdout_head":%s,"stderr_head":%s,"verdict":%s}\n' \
    "$(sc_json "$1")" "$(sc_json "$SC_MACOS")" "$(sc_json "$SC_ARCH")" "$(sc_json "$SC_COMMIT")" \
    "$(sc_source_modified_json)" "$command_json" "$argv_json" "$3" "$(sc_json "$4")" \
    "$(sc_json "$5")" "$stdout_json" "$stderr_json" "$(sc_json "$8")" >>"$SP_EVID"
}

sc_argv_json() {
  python3 -c '
import json, os, re, sys
args = sys.argv[1:]
home = os.environ.get("HOME", "")
user = os.environ.get("SP_REDACT_USER") or os.environ.get("USER", "")
host = os.environ.get("SP_REDACT_HOST", "")
values = [(home, "<HOME>"), ("/Users/" + user if user else "", "/Users/<USER>"),
          ("/home/" + user if user else "", "/home/<USER>"),
          (os.environ.get("SP_REDACT_EXTRA_1", ""), "<LOCAL>"),
          (os.environ.get("SP_REDACT_EXTRA_2", ""), "<LOCAL>")]
for i, value in enumerate(args):
    for source, replacement in sorted(values, key=lambda pair: len(pair[0]), reverse=True):
        if source:
            value = value.replace(source, replacement)
    for source, replacement in ((user, "<USER>"), (host, "<HOST>")):
        if source:
            value = re.sub(r"(?<![A-Za-z0-9_.-])" + re.escape(source) + r"(?![A-Za-z0-9_.-])", replacement, value)
    args[i] = value
print(json.dumps(args, ensure_ascii=False), end="")
' "$@"
}

sc_classify_rc() { # sc_classify_rc EXPECT RC -> pass | fail | recorded
  local expect="$1" rc="$2"
  case "$expect" in
  rc0) [ "$rc" -eq 0 ] && printf '%s\n' pass || printf '%s\n' fail ;;
  rcnz) [ "$rc" -ne 0 ] && [ "$rc" -ne 124 ] && printf '%s\n' pass || printf '%s\n' fail ;;
  any) printf '%s\n' recorded ;;
  *) [ "$rc" -eq "$expect" ] && printf '%s\n' pass || printf '%s\n' fail ;;
  esac
}

sc_skip() {
  sc_line "$1" "[]" -1 skipped "" "" "$2" skipped-not-installed "[]"
}

sc_case() {
  local id="$1" expect="$2" needs rc=0 sha verdict out err base argv_json json_fields=0
  shift 2
  needs="${SC_NEEDS:-$1}"
  base="$SP_OUT/$SP_ITEM/$id"
  if ! command -v "$needs" >/dev/null 2>&1; then
    argv_json="$(sc_argv_json "$@")"
    sc_line "$id" "$argv_json" -1 "$expect" "" "" "not installed: $needs" skipped-not-installed "$argv_json"
    return 0
  fi
  sp_timeout "${SC_TIMEOUT:-30}" "$@" >"$base.out" 2>"$base.err" </dev/null || rc=$?
  sp_redact <"$base.out" >"$base.out.r" && mv "$base.out.r" "$base.out"
  sp_redact <"$base.err" >"$base.err.r" && mv "$base.err.r" "$base.err"
  sha="$(shasum -a 256 <"$base.out" 2>/dev/null | cut -d' ' -f1)"
  verdict="$(sc_classify_rc "$expect" "$rc")"
  if [ "${SC_SUMMARY_PRIVATE:-0}" = 1 ]; then
    out="[private raw capture omitted from JSONL]"
    err="[private raw capture omitted from JSONL]"
  else
    out="$(sc_json_head "$base.out")"
    err="$(sc_json_head "$base.err")"
    json_fields=1
  fi
  argv_json="$(sc_argv_json "$@")"
  sc_line "$id" "$argv_json" "$rc" "$expect" "$sha" "$out" "$err" "$verdict" "$argv_json" "$json_fields"
  # shellcheck disable=SC2034 # read by the sourcing scripts
  SC_LAST_RC=$rc
  # shellcheck disable=SC2034
  SC_LAST_VERDICT=$verdict
  return 0
}

sc_verdict() {
  printf '{"id":"_verdict","verdict":%s}\n' "$(sc_json "$1")" >>"$SP_EVID"
  printf 'VERDICT (%s): %s\n' "$SP_ITEM" "$1"
}
