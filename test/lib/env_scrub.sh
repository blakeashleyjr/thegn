#!/usr/bin/env bash
# test/lib/env_scrub.sh — remove inherited environment variables by name
# pattern, for harnesses that must not leak the caller's identity (THE-3774).
#
# `source` this file; it defines functions only and is safe under `set -u`.
#
# Names come from awk's ENVIRON, not `compgen -e`: bash builds without
# programmable completion (the nix dev shell's non-interactive bash) have no
# `compgen`, and a `while read … < <(compgen -e | grep … || true)` loop then
# iterates over nothing and unsets nothing. ENVIRON also holds exactly the
# exported set and is immune to multi-line values, unlike `env | cut -d= -f1`.
#
# Both functions fail loudly: a non-zero return plus a message on stderr.
# Callers must not mask that (`|| true`); end the call with `|| exit 1`.

# env_scrub_names: print the name of every exported variable, one per line.
env_scrub_names() {
  local names
  names="$(awk 'BEGIN { for (name in ENVIRON) print name }')" || {
    echo "env-scrub: cannot enumerate the environment (awk failed)" >&2
    return 1
  }
  [ -n "$names" ] || {
    echo "env-scrub: environment enumeration returned no names" >&2
    return 1
  }
  printf '%s\n' "$names"
}

# env_scrub_matching <ERE>: unset every exported variable whose name matches
# the extended regular expression, then re-enumerate and fail if one survived.
# Names that are not shell identifiers cannot be shell variables and are left
# alone.
env_scrub_matching() {
  local pattern="${1:?env_scrub_matching: pattern required}" names name left=""
  names="$(env_scrub_names)" || return 1
  while IFS= read -r name; do
    [[ $name =~ ^[A-Za-z_][A-Za-z0-9_]*$ && $name =~ $pattern ]] || continue
    unset "$name" || {
      echo "env-scrub: cannot unset $name" >&2
      return 1
    }
  done <<<"$names"
  names="$(env_scrub_names)" || return 1
  while IFS= read -r name; do
    [[ $name =~ ^[A-Za-z_][A-Za-z0-9_]*$ && $name =~ $pattern ]] || continue
    left="$left $name"
  done <<<"$names"
  [ -z "$left" ] || {
    echo "env-scrub: still exported after scrub:$left" >&2
    return 1
  }
}
