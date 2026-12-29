# shellcheck shell=bash
# Included in the server image's entrypoint and thegn-admin wrapper
# (nix/thegn-server-image.nix). crates/thegn-host/tests/secret_env_handoff_process.rs
# sources it directly.
#
# A process's initial environment stays readable in /proc/<pid>/environ for its
# whole life, even after it unsets a variable. Panes share the server's uid, so
# secrets must never be in the environment thegn is exec'd with. This moves
# every credential-shaped variable into a pipe that thegn inherits, reads once
# at startup and closes.
#
# Only a caller that still runs as root can hide anything: this shell and the
# `env` it starts were exec'd with the secrets themselves.

# Keep in step with the names documented in docs/nix-packages.md.
thegn_secret_env_name() {
  case "${1^^}" in
  *TOKEN* | *SECRET* | *PASSWORD* | *PASSWD* | *CREDENTIAL* | *PRIVATE_KEY* | \
    *ACCESS_KEY* | *_KEY | *_APIKEY | *_AUTH | *AUTHKEY | *_PASS | *_PASSPHRASE)
    return 0
    ;;
  esac
  return 1
}

# Refuse to go on as the server user with a secret in the environment. It is
# already visible in /proc/<pid>/environ, and a handoff cannot take that back.
# Uses builtins only, so no further process is exec'd with the secret.
thegn_secret_refuse_exposed() {
  local line name
  while IFS= read -r line; do
    [[ $line =~ ^declare\ -x\ ([A-Za-z_][A-Za-z0-9_]*)= ]] || continue
    name="${BASH_REMATCH[1]}"
    [ -n "${!name:-}" ] || continue
    thegn_secret_env_name "$name" || continue
    echo "thegn-admin: $name is set in an environment that panes can read." >&2
    echo "Run thegn-admin as root, or start this session without $name." >&2
    return 1
  done < <(export -p)
}

# Unset the secrets in this shell and leave them readable on the descriptor
# named by THEGN_ENV_HANDOFF_FD, as NUL-terminated NAME=VALUE records.
thegn_secret_handoff() {
  local entry name fd listed=false
  local -a names=() records=()
  while IFS= read -r -d '' entry; do
    listed=true
    name="${entry%%=*}"
    [[ $name =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
    thegn_secret_env_name "$name" || continue
    names+=("$name")
    records+=("$entry")
  done < <(env -0)
  if [ "$listed" != true ]; then
    echo "thegn-server: cannot list the environment to hide its secrets" >&2
    return 1
  fi
  unset THEGN_ENV_HANDOFF_FD
  [ "${#names[@]}" -gt 0 ] || return 0
  # printf is a builtin, so the values never reach an argv.
  exec {fd}< <(printf '%s\0' "${records[@]}")
  unset "${names[@]}"
  export THEGN_ENV_HANDOFF_FD="$fd"
}
