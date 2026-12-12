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

# thegn_binary_revision <bin>: print the git sha embedded in <bin>, or nothing
# when the build carries none (a source-tarball or Nix sandbox build). Runs the
# binary under a throwaway HOME so the probe can never read or write the
# caller's thegn state.
thegn_binary_revision() {
  local bin="$1" home out
  home="$(mktemp -d)"
  out="$(env -i PATH="$PATH" HOME="$home" XDG_CONFIG_HOME="$home/.config" \
    XDG_STATE_HOME="$home/.local/state" XDG_RUNTIME_DIR="$home/run" \
    "$bin" api coverage 2>/dev/null)" || out=""
  rm -rf "$home"
  out="$(sed -n 's/^revision: //p' <<<"$out" | head -n 1)"
  out="${out%% *}"
  case $out in
  "" | unavailable | build) ;;
  *) printf '%s\n' "$out" ;;
  esac
}

# thegn_binary_freshness <bin> <repo>: return 0 when <bin> was built from
# <repo>'s HEAD, 1 when it was built from another commit, and 2 when it cannot
# tell (no embedded sha, or <repo> is not a git checkout). Prints the verdict on
# stderr for 1 and 2.
thegn_binary_freshness() {
  local bin="$1" repo="$2" head sha built
  if ! head="$(env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE \
    git -C "$repo" rev-parse --verify --quiet HEAD 2>/dev/null)"; then
    echo "binary freshness: $repo is not a git checkout; not checking $bin" >&2
    return 2
  fi
  sha="$(thegn_binary_revision "$bin")"
  if [[ -z $sha ]]; then
    echo "binary freshness: $bin embeds no git commit; not checking it against HEAD" >&2
    return 2
  fi
  # Compare full object names: the embedded sha is abbreviated with whatever
  # core.abbrev the build saw, which need not match this shell's.
  built="$(env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE \
    git -C "$repo" rev-parse --verify --quiet "$sha^{commit}" 2>/dev/null || true)"
  if [[ $built != "$head" ]]; then
    echo "binary freshness: $bin was built from $sha, but HEAD is ${head:0:12}" >&2
    return 1
  fi
  return 0
}
