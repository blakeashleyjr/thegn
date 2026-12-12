#!/usr/bin/env bash
# test/lib/binary_freshness.sh — tell whether a thegn binary was built from the
# checkout's HEAD (THE-3101).
#
# `just smoke` once built into $CARGO_TARGET_DIR and then tested an old
# ./target/debug/thegn; every failure it reported had already been fixed. The
# binary embeds the short sha it was built from (`thegn api coverage` prints it
# as `revision: <sha> (build <time>)`), so a harness can refuse a binary from
# another commit instead of testing it silently.
#
# `source` this file; it defines functions only and is safe under `set -u`.

# thegn_binary_revision <bin>: print the git sha embedded in <bin>; return 2
# for a recognized SHA-less build and 1 when the probe fails or has an unknown
# output format. Runs under a throwaway HOME and without inherited Git selectors.
thegn_binary_revision() {
  local bin="$1" home out rc revision
  home="$(mktemp -d)"
  rc=0
  out="$(env -i PATH="$PATH" HOME="$home" XDG_CONFIG_HOME="$home/.config" \
    XDG_STATE_HOME="$home/.local/state" XDG_RUNTIME_DIR="$home/run" \
    "$bin" api coverage 2>/dev/null)" || rc=$?
  rm -rf "$home"
  if [[ $rc -ne 0 ]]; then
    return 1
  fi
  revision="$(sed -n 's/^revision: //p' <<<"$out" | head -n 1)"
  revision="${revision%% *}"
  case $revision in
  unavailable)
    return 2
    ;;
  "" | build* | *[!0-9a-fA-F]* )
    return 1
    ;;
  *)
    printf '%s\n' "$revision"
    ;;
  esac
}

# thegn_binary_freshness <bin> <repo>: return 0 when <bin> was built from
# <repo>'s HEAD, 1 when it was built from another commit, 2 for a recognized
# SHA-less build or non-Git checkout, and 3 when its metadata probe fails.
# Prints the verdict on stderr for nonzero results.
thegn_binary_freshness() {
  local bin="$1" repo="$2" head sha built probe_rc
  if ! head="$(env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_COMMON_DIR \
    -u GIT_NAMESPACE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES \
    git -C "$repo" rev-parse --verify --quiet HEAD 2>/dev/null)"; then
    echo "binary freshness: $repo is not a git checkout; not checking $bin" >&2
    return 2
  fi
  probe_rc=0
  sha="$(thegn_binary_revision "$bin")" || probe_rc=$?
  if [[ $probe_rc -eq 1 ]]; then
    echo "binary freshness: could not read a recognized revision from $bin" >&2
    return 3
  fi
  if [[ $probe_rc -eq 2 ]]; then
    echo "binary freshness: $bin embeds no git commit; not checking it against HEAD" >&2
    return 2
  fi
  # Compare full object names: the embedded sha is abbreviated with whatever
  # core.abbrev the build saw, which need not match this shell's.
  built="$(env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_COMMON_DIR \
    -u GIT_NAMESPACE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES \
    git -C "$repo" rev-parse --verify --quiet "$sha^{commit}" 2>/dev/null || true)"
  if [[ $built != "$head" ]]; then
    echo "binary freshness: $bin was built from $sha, but HEAD is ${head:0:12}" >&2
    return 1
  fi
  return 0
}
