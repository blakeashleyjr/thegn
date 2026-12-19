#!/usr/bin/env bash
# Hermetic self-test for Darwin fd/thread readers and numeric ceiling decisions.
set -euo pipefail
HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf -- "$TMP"' EXIT
mkdir -p "$TMP/bin"

# shellcheck source=test/perf/lib/macos-resources.sh disable=SC1091
source "$HERE/macos-resources.sh"

cat >"$TMP/bin/lsof" <<'SHIM'
#!/usr/bin/env bash
printf 'p123\nf0\nau\nf1\nfcwd\nf2\nf4\n'
SHIM
cat >"$TMP/bin/ps" <<'SHIM'
#!/usr/bin/env bash
printf ' PID\n123\n123\n123\n'
SHIM
chmod +x "$TMP/bin/lsof" "$TMP/bin/ps"
PATH="$TMP/bin:$PATH"
[ "$(perf_macos_fd_count 123)" = 4 ]
[ "$(perf_macos_thread_count 123)" = 3 ]
[ "$(perf_macos_wait_thread_count_stable 123 3 5 0 && echo stable)" = stable ]

cat >"$TMP/bin/lsof" <<'SHIM'
#!/usr/bin/env bash
printf 'p999\nf0\n'
SHIM
chmod +x "$TMP/bin/lsof"
if perf_macos_fd_count 123 >/dev/null 2>&1; then
  echo 'descriptor output for a different PID unexpectedly passed' >&2
  exit 1
fi

cat >"$TMP/bin/ps" <<'SHIM'
#!/usr/bin/env bash
printf ' PID\n'
SHIM
chmod +x "$TMP/bin/ps"
if perf_macos_thread_count 123 >/dev/null 2>&1; then
  echo 'header-only thread output unexpectedly passed' >&2
  exit 1
fi
cat >"$TMP/bin/ps" <<'SHIM'
#!/usr/bin/env bash
exit 1
SHIM
chmod +x "$TMP/bin/ps"
if perf_macos_thread_count 123 >/dev/null 2>&1; then
  echo 'unreadable thread count unexpectedly passed' >&2
  exit 1
fi

if perf_ceiling_exceeded 8 8; then
  echo 'inclusive ceiling unexpectedly failed' >&2
  exit 1
fi
if ! perf_ceiling_exceeded 9 8; then
  echo 'ceiling breach unexpectedly passed' >&2
  exit 1
fi
if perf_ceiling_exceeded invalid 8 2>/dev/null; then
  echo 'invalid ceiling input unexpectedly passed' >&2
  exit 1
else
  status=$?
  [ "$status" -eq 2 ] || {
    echo "invalid ceiling input returned $status, expected 2" >&2
    exit 1
  }
fi

cat >"$TMP/bin/lsof" <<'SHIM'
#!/usr/bin/env bash
exit 1
SHIM
chmod +x "$TMP/bin/lsof"
if perf_macos_fd_count 123 >/dev/null 2>&1; then
  echo 'unreadable descriptor count unexpectedly passed' >&2
  exit 1
fi
cat >"$TMP/bin/lsof" <<'SHIM'
#!/usr/bin/env bash
printf 'p123\nfcwd\nfmem\nftxt\n'
SHIM
chmod +x "$TMP/bin/lsof"
if perf_macos_fd_count 123 >/dev/null 2>&1; then
  echo 'pseudo-descriptor-only output unexpectedly passed' >&2
  exit 1
fi
cat >"$TMP/bin/lsof" <<'SHIM'
#!/usr/bin/env bash
printf 'p123\nf0u\nf1w\n'
SHIM
chmod +x "$TMP/bin/lsof"
[ "$(perf_macos_fd_count 123)" = 2 ]

if ! perf_ceiling_exceeded 010 08; then
  echo 'decimal leading-zero ceiling comparison unexpectedly passed' >&2
  exit 1
fi

echo 'macOS resource ceiling self-test: ok'
