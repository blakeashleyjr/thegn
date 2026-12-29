#!/usr/bin/env bash
# test/ratchet.sh — a shrink-only, file-level grep ratchet.
#
#   test/ratchet.sh <name> <grep -E pattern> <pathspec…>
#
# Reads test/<name>-ratchet.txt (one repo-relative file per line; `#` lines and
# blanks ignored), greps the pathspecs for the pattern (comment-only lines are
# dropped, so prose naming a forbidden pattern never trips it), and fails on:
#   - a file that matches but is not pinned      → new violation
#   - a pinned file that no longer matches       → stale entry (lists only shrink)
#
# RATCHET_UPDATE=1 rewrites the allowlist from the current hit set, keeping the
# leading `#` header block verbatim (that is where the rule and the burn-down
# target are explained — write them there). `just ratchet-update` runs every
# ratchet this way. The Rust twin for predicates that need more than a regex is
# `thegn_core::test_support::ratchet::file_ratchet`.
#
#   test/ratchet.sh --count <name> <grep -E pattern> <pathspec…>
#
# Count mode pins a per-file COUNT instead of a file list: test/<name>-ratchet.txt
# holds `<file> <count>` lines. A matching line is not counted when it is a
# comment, sits after the file's top-level `#[cfg(test)]`, or carries a tag
# matching the ERE in $RATCHET_EXEMPT — on the line itself or anywhere in the
# contiguous comment/attribute block directly above it. It fails on a file whose
# count is above its pin (new violation) and on one whose count fell below it
# (stale: lower the pin). RATCHET_UPDATE=1 rewrites the counts but refuses to
# raise any (shrink-only); only a missing file is seeded from scratch.
# Patterns go through both `git grep -E` and awk, so write portable ERE: use
# `[[:space:]]` and `([^A-Za-z0-9_]|$)`, not `\s` or `\b`.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Byte order, not locale order: `comm` below compares bytes, so the `sort`s that
# feed it must too. Under a UTF-8 collation `.`/`_` sort at a different primary
# level than they compare, which made `comm` report an unrelated still-violating
# file as a stale entry (THE-77 F1).
export LC_ALL=C

count_mode=0
if [[ ${1:-} == --count ]]; then
  count_mode=1
  shift
fi
if [[ $# -lt 3 ]]; then
  echo "usage: test/ratchet.sh [--count] <name> <grep -E pattern> <pathspec…>" >&2
  exit 2
fi
name="$1"
pat="$2"
shift 2
file="test/${name}-ratchet.txt"

# The leading `#`/blank block of the allowlist, kept verbatim on rewrite.
header_of() {
  if [[ -f $1 ]]; then
    awk '/^[[:space:]]*(#|$)/ { print; next } { exit }' "$1"
  fi
}

if [[ $count_mode == 1 ]]; then
  # Candidate files and complete declarations are scanned separately so git/awk
  # failures cannot masquerade as an empty result during an update.
  scan_tmp="$(mktemp)"
  trap 'rm -f "$scan_tmp"' EXIT
  set +e
  git grep --untracked -lIE 'const[[:space:]]+' -- "$@" >"$scan_tmp"
  grep_status=$?
  set -e
  if ((grep_status > 1)); then
    echo "ERROR: ratchet($name): git grep failed while finding const declarations" >&2
    exit 1
  fi
  mapfile -t candidates < <(sort -u "$scan_tmp")
  counts=()
  for f in "${candidates[@]}"; do
    if ! result="$(RATCHET_PAT="$pat" RATCHET_TAG="${RATCHET_EXEMPT:-}" awk '
      function finish() {
        if (decl == "") return
        rest = decl
        sub(/^[^;]*;/, "", rest)
        one = decl
        sub(/;.*/, ";", one)
        if (one ~ pat && !test_scope) {
          if (!(tag != "" && (tagged || one ~ tag))) n++
        }
        decl = ""
        tagged = 0
        if (match(rest, /const[[:space:]]+/)) {
          decl = substr(rest, RSTART)
          tagged = (tag != "" && decl ~ tag)
          if (decl ~ /;/) finish()
        }
      }
      BEGIN { pat = ENVIRON["RATCHET_PAT"]; tag = ENVIRON["RATCHET_TAG"]; n = 0; blk = 0; test_scope = 0; test_depth = 0; skip_item = 0 }
      {
        line = $0
        if (test_depth > 0) {
          opens = gsub(/\{/, "{", line); closes = gsub(/\}/, "}", line)
          test_depth += opens - closes
          if (test_depth <= 0) { test_depth = 0; test_scope = 0 }
          next
        }
        if ($0 ~ /^[[:space:]]*#\[cfg\(test\)\]/) { skip_item = 1; next }
        if (skip_item) {
          if ($0 ~ /^[[:space:]]*mod[[:space:]]+[A-Za-z_][A-Za-z0-9_]*[[:space:]]*\{/) {
            test_depth = gsub(/\{/, "{", line) - gsub(/\}/, "}", line)
            if (test_depth > 0) test_scope = 1
            skip_item = 0
            next
          }
          if ($0 ~ /^[[:space:]]*(\/\/|#\[)/) next
          if ($0 ~ /^[[:space:]]*const[[:space:]]/) { skip_item = 0; next }
          skip_item = 0
        }
        if (decl != "") {
          decl = decl " " $0
          if (tag != "" && $0 ~ tag) tagged = 1
          if ($0 ~ /;/) finish()
          next
        }
        if ($0 ~ /^[[:space:]]*(\/\/|#\[)/) {
          if (tag != "" && $0 ~ tag) blk = 1
          next
        }
        if (match($0, /const[[:space:]]+/)) {
          decl = substr($0, RSTART)
          tagged = blk || (tag != "" && $0 ~ tag)
          blk = 0
          if (decl ~ /;/) finish()
          next
        }
        blk = 0
      }
      END { finish(); if (n > 0) print FILENAME " " n }
    ' "$f")"; then
      echo "ERROR: ratchet($name): failed scanning $f" >&2
      exit 1
    fi
    [[ -n $result ]] && counts+=("$result")
  done
  mapfile -t counts < <(printf '%s\n' "${counts[@]}" | sort -u)

  declare -A pinned=()
  dup=0
  if [[ -f $file ]]; then
    while read -r f c _; do
      [[ -z ${f:-} || $f == \#* ]] && continue
      if [[ ${pinned[$f]+x} ]]; then
        echo "ERROR: ratchet($name): duplicate entry $f in $file — keep one count" >&2
        dup=1
      fi
      pinned["$f"]="$c"
    done <"$file"
  fi
  if [[ $dup == 1 && ${RATCHET_UPDATE:-} != 1 ]]; then
    exit 1
  fi
  reason="$(grep -m1 '^#' "$file" 2>/dev/null | sed 's/^#[[:space:]]*//' || true)"

  status=0
  declare -A seen=()
  seeding=0
  if [[ ${RATCHET_UPDATE:-} == 1 && ! -f $file ]]; then
    seeding=1
    counts_to_check=()
  else
    counts_to_check=("${counts[@]}")
  fi
  for line in "${counts_to_check[@]}"; do
    f="${line% *}"
    c="${line##* }"
    seen["$f"]=1
    p="${pinned[$f]:-0}"
    if ((c > p)); then
      echo "ERROR: ratchet($name): $f has $c (pinned $p) — $reason" >&2
      echo "       tag the new line or remove it; $file only shrinks" >&2
      status=1
    elif ((c < p)) && [[ ${RATCHET_UPDATE:-} != 1 ]]; then
      echo "ERROR: ratchet($name): stale count for $f: $c, pinned $p — lower it in $file (or just ratchet-update)" >&2
      status=1
    fi
  done
  for f in "${!pinned[@]}"; do
    if [[ -z ${seen[$f]:-} && ${RATCHET_UPDATE:-} != 1 ]]; then
      echo "ERROR: ratchet($name): stale entry $f — it no longer matches; delete it from $file (shrink-only)" >&2
      status=1
    fi
  done

  if [[ ${RATCHET_UPDATE:-} == 1 ]]; then
    if [[ $seeding == 0 && $status != 0 ]]; then
      echo "ERROR: ratchet($name): refusing to raise a pin in $file (shrink-only)" >&2
      exit 1
    fi
    header="$(header_of "$file")"
    {
      if [[ -n $header ]]; then
        printf '%s\n\n' "$header"
      fi
      if ((${#counts[@]})); then
        printf '%s\n' "${counts[@]}"
      fi
    } >"$file"
    echo "ratchet($name): rewrote $file (${#counts[@]} files pinned)"
    exit 0
  fi
  if [[ $status == 0 ]]; then
    echo "ratchet($name): clean (${#pinned[@]} files pinned)"
  fi
  exit $status
fi

# Files with at least one non-comment match.
mapfile -t hits < <(git grep --untracked -InE "$pat" -- "$@" |
  grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' |
  cut -d: -f1 | sort -u)

if [[ ${RATCHET_UPDATE:-} == 1 ]]; then
  # Update rewrites the sorted hit set, removing duplicate entries.
  header="$(header_of "$file")"
  {
    if [[ -n $header ]]; then
      printf '%s\n\n' "$header"
    fi
    printf '%s\n' "${hits[@]}"
  } >"$file"
  echo "ratchet($name): rewrote $file (${#hits[@]} pinned)"
  exit 0
fi

mapfile -t duplicate_entries < <(
  grep -vE '^[[:space:]]*(#|$)' "$file" 2>/dev/null |
    sed 's/[[:space:]]*$//' | sort | uniq -d || true
)
if [[ ${#duplicate_entries[@]} -gt 0 ]]; then
  for entry in "${duplicate_entries[@]}"; do
    echo "ERROR: ratchet($name): duplicate entry $entry in $file — delete the repeat" >&2
  done
  exit 1
fi

mapfile -t allow < <(grep -vE '^[[:space:]]*(#|$)' "$file" 2>/dev/null | sed 's/[[:space:]]*$//' | sort -u || true)
reason="$(grep -m1 '^#' "$file" 2>/dev/null | sed 's/^#[[:space:]]*//' || true)"

status=0
mapfile -t new < <(comm -23 <(printf '%s\n' "${hits[@]}") <(printf '%s\n' "${allow[@]}"))
mapfile -t stale < <(comm -13 <(printf '%s\n' "${hits[@]}") <(printf '%s\n' "${allow[@]}"))
for f in "${new[@]}"; do
  [[ -z $f ]] && continue
  echo "ERROR: ratchet($name): new violation in $f — $reason" >&2
  echo "       fix the file, or pin it in $file with a reason (the list only shrinks)" >&2
  status=1
done
for f in "${stale[@]}"; do
  [[ -z $f ]] && continue
  echo "ERROR: ratchet($name): stale entry $f — it no longer matches; delete it from $file (shrink-only)" >&2
  status=1
done
if [[ $status == 0 ]]; then
  echo "ratchet($name): clean (${#allow[@]} pinned)"
fi
exit $status
