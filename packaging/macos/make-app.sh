#!/usr/bin/env bash
# make-app.sh — generate a macOS `thegn.app` launcher bundle.
#
# thegn is a TUI, so the bundle is a launcher: double-clicking it (Spotlight,
# Raycast, Alfred, the Dock, /Applications) opens a terminal emulator running
# `thegn`. It is the Darwin counterpart to the `.desktop` entry `install.sh`
# writes on Linux/BSD — same job, different registry.
#
# The bundle is generated LOCALLY (by install.sh, `just macos-app`, or by hand),
# never downloaded. That matters: a locally created bundle carries no
# `com.apple.quarantine` xattr, so Gatekeeper does not block it and no code
# signing / notarization is involved. Shipping a prebuilt .app would need both.
#
#   ./packaging/macos/make-app.sh --bin ~/.local/bin/thegn
#   ./packaging/macos/make-app.sh --bin "$(command -v thegn)" --dest /Applications
#
# Re-running replaces an installer-owned bundle after building and validating a
# complete replacement beside it.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fs_helper="$here/app_bundle_fs.py"
original_args=("$@")

usage() {
  cat >&2 <<'EOF'
usage: make-app.sh [options]

  --bin PATH                thegn binary to launch (default: `thegn` on PATH)
  --dest DIR                where to write the bundle (default: ~/Applications)
  --name NAME               bundle/app name (default: thegn)
  --icon PATH               .icns icon (default: packaging/macos/thegn.icns)
  --terminal PATH           preferred terminal binary; the launcher probes for
                            one at runtime if unset or missing
  --alacritty-config PATH   bundled alacritty profile to use when the chosen
                            terminal is alacritty
  --batteries               bundle Alacritty and a font for a Finder launch
  --release-tag TAG         release tag for the verified batteries Thegn binary
  --release-assets DIR      directory containing the release target archive
  --release-manifest PATH   release record containing the archive digest
  --target TARGET           release target (for example aarch64-apple-darwin)
  --alacritty PATH          Alacritty executable to bundle (requires --batteries)
  --font PATH               Fira Code Nerd Font file to bundle (requires --batteries)
  --env KEY=VALUE           export KEY in the launched session (repeatable).
                            e.g. --env THEGN_LOG=info --env THEGN_PERF=1 for a
                            watchable build, or --env THEGN_CHANNEL=dev
  --dry-run                 print the plan without writing anything
EOF
}

bin=""
dest="$HOME/Applications"
name="thegn"
icon="$here/thegn.icns"
terminal=""
alacritty_config=""
batteries=0
batteries_alacritty=""
batteries_font=""
release_tag=""
release_assets=""
release_manifest=""
release_target=""
envs=()
dry_run=0

while (($#)); do
  case "$1" in
  --bin)
    bin="${2-}"
    shift
    ;;
  --dest)
    dest="${2-}"
    shift
    ;;
  --name)
    name="${2-}"
    shift
    ;;
  --icon)
    icon="${2-}"
    shift
    ;;
  --terminal)
    terminal="${2-}"
    shift
    ;;
  --alacritty-config)
    alacritty_config="${2-}"
    shift
    ;;
  --batteries) batteries=1 ;;
  --alacritty)
    batteries_alacritty="${2-}"
    shift
    ;;
  --font)
    batteries_font="${2-}"
    shift
    ;;
  --release-tag)
    release_tag="${2-}"
    shift
    ;;
  --release-assets)
    release_assets="${2-}"
    shift
    ;;
  --release-manifest)
    release_manifest="${2-}"
    shift
    ;;
  --target)
    release_target="${2-}"
    shift
    ;;
  --env)
    if [[ ${2-} != *=* ]]; then
      echo "make-app.sh: --env wants KEY=VALUE, got: ${2-}" >&2
      exit 2
    fi
    envs+=("$2")
    shift
    ;;
  --dry-run) dry_run=1 ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    echo "make-app.sh: unknown argument: $1" >&2
    usage
    exit 2
    ;;
  esac
  shift
done

if ((batteries)); then
  batteries_font_name="${batteries_font##*/}"
  if [[ -z $batteries_alacritty || -z $batteries_font || -z $release_tag || -z $release_assets || -z $release_manifest || -z $release_target ]]; then
    echo "make-app.sh: --batteries requires --alacritty, --font, --release-tag, --release-assets, --release-manifest, and --target" >&2
    exit 2
  fi
  if [[ $release_target != *-apple-darwin ]]; then
    echo "make-app.sh: --batteries requires an enabled Darwin release target" >&2
    exit 1
  fi
  if [[ ! -x $batteries_alacritty || ! -f $batteries_font || -L $batteries_font || $batteries_font_name != FiraCodeNerdFont-Regular.ttf ]]; then
    echo "make-app.sh: batteries inputs must be an executable Alacritty and FiraCodeNerdFont-Regular.ttf" >&2
    exit 1
  fi
  [[ $batteries_alacritty == /* ]] || batteries_alacritty="$(cd "$(dirname "$batteries_alacritty")" && pwd)/$(basename "$batteries_alacritty")"
  [[ $batteries_font == /* ]] || batteries_font="$(cd "$(dirname "$batteries_font")" && pwd)/$(basename "$batteries_font")"
  if [[ -z $alacritty_config ]]; then
    alacritty_config="$here/../../config/alacritty.toml"
  fi
  if [[ ! -f $alacritty_config || -L $alacritty_config ]]; then
    echo "make-app.sh: batteries Alacritty config must be a regular file: $alacritty_config" >&2
    exit 1
  fi
  [[ $alacritty_config == /* ]] || alacritty_config="$(cd "$(dirname "$alacritty_config")" && pwd)/$(basename "$alacritty_config")"
  [[ $release_assets == /* ]] || release_assets="$(cd "$(dirname "$release_assets")" && pwd)/$(basename "$release_assets")"
  [[ $release_manifest == /* ]] || release_manifest="$(cd "$(dirname "$release_manifest")" && pwd)/$(basename "$release_manifest")"
fi
if ((! batteries)) && [[ -n $release_tag || -n $release_assets || -n $release_manifest || -n $release_target ]]; then
  echo "make-app.sh: release input options require --batteries" >&2
  exit 2
fi

# These values are embedded in bundle filenames, plist XML, and generated shell.
# The restricted key grammar is re-checked by launch.sh's load_env; values stay
# data and are never sourced as shell code.
if [[ ! $name =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ || $name == . || $name == .. ]]; then
  echo "make-app.sh: --name must be 1-64 ASCII letters, digits, dots, underscores, or hyphens and start with a letter or digit" >&2
  exit 2
fi
normalized_name="$(printf '%s' "$name" | tr '[:upper:]' '[:lower:]')"
if ((batteries)) && [[ $normalized_name == alacritty || $normalized_name == thegn-bin ]]; then
  echo "make-app.sh: --name collides with a bundled batteries executable" >&2
  exit 2
fi
if [[ $name == *..* || $name == *. ]]; then
  echo "make-app.sh: --name must not contain '..' or end with '.' (it becomes part of the bundle identifier)" >&2
  exit 2
fi
# CFBundleIdentifier forbids '_', so it maps to '-'. No injective mapping exists
# within the legal alphabet, hence --name my_app and --name my-app deliberately
# share one identifier (their bundles still differ by filename and CFBundleName).
bundle_id_suffix="${name//_/-}"
bundle_id="com.github.blakeashleyjr.$bundle_id_suffix"
for kv in ${envs+"${envs[@]}"}; do
  env_key="${kv%%=*}"
  if [[ ! $env_key =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
    echo "make-app.sh: invalid --env key: $env_key" >&2
    exit 2
  fi
done

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "make-app.sh: macOS only (on Linux/BSD install.sh writes a .desktop entry)" >&2
  exit 1
fi

if ((! batteries)) && [[ -z $bin ]]; then
  bin="$(command -v thegn || true)"
fi
if ((! batteries)) && [[ -z $bin ]]; then
  echo "make-app.sh: no thegn binary given and none on PATH — pass --bin PATH" >&2
  exit 1
fi
# Absolute + resolved: the launcher runs with launchd's PATH and no cwd of ours.
# A `~/.nix-profile` or `~/.local/bin` path is kept as-is (it survives upgrades);
# only a relative path is made absolute.
if ((! batteries)); then
  [[ $bin == /* ]] || bin="$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")"
fi
if ((! batteries)) && [[ ! -x $bin ]]; then
  echo "make-app.sh: not executable: $bin" >&2
  exit 1
fi
app="$dest/$name.app"
if ((batteries)); then
  if [[ ! $release_tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]]; then
    echo "make-app.sh: invalid release tag: $release_tag" >&2
    exit 1
  fi
  version="${release_tag#v}"
else
  version_output="$(
    python3 - "$bin" 2>/dev/null <<'PY'
import re
import subprocess
import sys

try:
    output = subprocess.run(
        [sys.argv[1], "--version"], check=True, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    ).stdout
except (OSError, subprocess.CalledProcessError):
    raise SystemExit(1)

# The executable emits one line, normally terminated by one LF. Remove only
# that protocol newline so extra blank lines and NUL bytes cannot disappear in
# shell command substitution and turn malformed output into a valid version.
if output.endswith(b"\n"):
    output = output[:-1]
if b"\n" in output or b"\r" in output:
    raise SystemExit(3)
if not re.fullmatch(rb"thegn ([0-9]+(\.[0-9]+){0,2}(-[0-9A-Za-z.]+)?)", output):
    raise SystemExit(3)
sys.stdout.buffer.write(output)
PY
  )" || {
    version_status=$?
    if ((version_status == 3)); then
      echo "make-app.sh: unsupported version output from $bin" >&2
    else
      echo "make-app.sh: could not read version from $bin" >&2
    fi
    exit 1
  }
  version="${version_output#thegn }"
fi
# CFBundleVersion must be numeric-dotted; a pre-release suffix (0.1.0-alpha.2)
# is only legal in CFBundleShortVersionString.
short_version="$version"
build_version="${version%%-*}"

if ((dry_run)); then
  echo "dry-run: no files will be changed"
  echo "$app"
  if ((batteries)); then
    echo "  Contents/MacOS/$name        -> launcher (verified $release_target release binary)"
  else
    echo "  Contents/MacOS/$name        -> launcher (opens a terminal running $bin)"
  fi
  echo "  Contents/Resources/env      <- launcher environment data"
  echo "  Contents/Resources/launch.sh -> static environment loader"
  echo "  Contents/Resources/$name.icns <- $icon"
  echo "  Contents/Resources/$name.command -> Terminal.app fallback runner"
  if ((batteries)); then
    echo "  Verify signed release identity and stage $release_target binary before promotion"
    echo "  Contents/MacOS/thegn-bin    <- verified $release_target release binary"
    echo "  Contents/MacOS/alacritty       <- $batteries_alacritty"
    echo "  Contents/Resources/fonts/      <- $batteries_font"
    echo "  Contents/Resources/alacritty.toml <- $alacritty_config"
    echo "  Contents/Resources/fontconfig.conf <- generated Fontconfig template"
    echo "  Contents/Resources/thegn-release-identity.json <- verified release identity"
  fi
  echo "  Contents/Info.plist         -> CFBundleShortVersionString $short_version"
  exit 0
fi

# Keep a directory descriptor open and make it the generator's cwd before any
# bundle path is touched. The helper rejects symlink swaps while pinning this
# directory; all subsequent bundle names are cwd-relative.
if [[ -z ${THEGN_MAKE_APP_PINNED-} ]]; then
  if ((batteries)); then
    python_minimum='(3, 11)'
    python_requirement='Python 3.11 or newer is required for macOS batteries release verification'
  else
    python_minimum='(3, 9)'
    python_requirement='Python 3.9 or newer is required for safe macOS app-bundle staging'
  fi
  if ! command -v python3 >/dev/null 2>&1 || ! python3 -c "import sys; raise SystemExit(sys.version_info < $python_minimum)"; then
    echo "make-app.sh: $python_requirement" >&2
    exit 1
  fi
  for ((i = 0; i < ${#original_args[@]}; i++)); do
    case "${original_args[i]}" in
    --alacritty)
      original_args[i + 1]="$batteries_alacritty"
      ((i += 1))
      ;;
    --font)
      original_args[i + 1]="$batteries_font"
      ((i += 1))
      ;;
    --alacritty-config)
      original_args[i + 1]="$alacritty_config"
      ((i += 1))
      ;;
    --release-assets)
      original_args[i + 1]="$release_assets"
      ((i += 1))
      ;;
    --release-manifest)
      original_args[i + 1]="$release_manifest"
      ((i += 1))
      ;;
    esac
  done
  python3 "$fs_helper" pin --dest "$dest" -- "$here/make-app.sh" "${original_args[@]}"
  exit $?
fi
if [[ ! $THEGN_MAKE_APP_PINNED =~ ^[0-9]+$ ]] || ! python3 "$fs_helper" verify --fd "$THEGN_MAKE_APP_PINNED"; then
  echo "make-app.sh: invalid pinned destination descriptor; refusing filesystem changes" >&2
  exit 1
fi
dest="."
dest_display="$(pwd -P)"

app="$dest/$name.app"
app_display="$dest_display/$name.app"

staging=""
verified_input_dir=""
lock=""
lock_held=0
lock_identity=""
staging_owned=0
cleanup() {
  if ((lock_held)); then
    python3 "$fs_helper" release-lock --path "${lock#./}" --pid "$$" --identity "$lock_identity" ||
      echo "make-app.sh: could not safely release generation lock $lock" >&2
  fi
  if [[ -n $staging && -e $staging ]]; then
    if ((staging_owned)); then
      python3 "$fs_helper" remove --path "${staging#./}" --bundle-id "$bundle_id" --legacy-bundle-id "com.github.blakeashleyjr.$name" || echo "make-app.sh: could not safely remove owned staging bundle $staging" >&2
    else
      rmdir -- "$staging" 2>/dev/null || true
    fi
  fi
  if [[ -n $verified_input_dir && -e $verified_input_dir ]]; then
    rm -rf -- "$verified_input_dir"
  fi
}
trap cleanup EXIT

if ((batteries)); then
  verified_input_dir="$(mktemp -d "${TMPDIR:-/tmp}/thegn-macos-release.XXXXXXXX")"
  expected_source="$(git -C "$here/../.." rev-parse HEAD)"
  if ! python3 "$here/../release.py" stage-manifest-binary --tag "$release_tag" \
    --target "$release_target" --assets-dir "$release_assets" \
    --release-manifest "$release_manifest" --repository blakeashleyjr/thegn \
    --server-url https://github.com --source "$expected_source" \
    --output-dir "$verified_input_dir/staged"; then
    echo "make-app.sh: could not stage the verified $release_target release binary" >&2
    exit 1
  fi
  bin="$verified_input_dir/staged/thegn"
  if [[ ! -x $bin || ! -f $verified_input_dir/staged/thegn-release-identity.json ]]; then
    echo "make-app.sh: verified release staging omitted its binary or identity" >&2
    exit 1
  fi
fi

lock="$dest/.$name.app.lock"
# Record our pid through a no-follow directory descriptor and retain that
# directory's identity so cleanup cannot follow a replaced lock symlink.
claim_lock() {
  if ! lock_identity="$(python3 "$fs_helper" claim-lock --path "${lock#./}" --pid "$$")"; then
    echo "make-app.sh: cannot claim generation lock $lock safely" >&2
    return 1
  fi
  lock_held=1
  return 0
}
# True when pid $1 exists: kill -0 succeeds, or fails with EPERM (another
# user's process is still a live holder).
pid_is_alive() {
  local err
  if err="$(kill -0 "$1" 2>&1)"; then
    return 0
  fi
  [[ $err == *[Nn]ot\ permitted* || $err == *EPERM* ]]
}
acquire_lock() {
  if mkdir -m 700 -- "$lock" 2>/dev/null; then
    claim_lock
    return
  fi
  local holder=""
  if [[ -d $lock && ! -L $lock && -f $lock/pid && ! -L $lock/pid ]]; then
    holder="$(head -c 32 -- "$lock/pid" 2>/dev/null | tr -d '[:space:]')" || holder=""
  fi
  if [[ $holder =~ ^[0-9]+$ ]]; then
    if pid_is_alive "$holder"; then
      echo "make-app.sh: another make-app.sh (pid $holder) is generating $app (lock $lock)" >&2
      return 1
    fi
    # The holder is gone: reclaim atomically. Renaming the stale lock dir to a
    # name unique to this run means exactly one reclaimer wins the rename; the
    # losers see ENOENT and give up, so two runs can never both take the lock.
    local stale="$lock.stale.$$"
    if ! mv -- "$lock" "$stale" 2>/dev/null; then
      echo "make-app.sh: lost the race to reclaim a stale lock: $lock" >&2
      return 1
    fi
    # We must have renamed the dead holder's lock, not a live run's fresh one.
    local renamed=""
    if [[ -d $stale && ! -L $stale && -f $stale/pid && ! -L $stale/pid ]]; then
      renamed="$(head -c 32 -- "$stale/pid" 2>/dev/null | tr -d '[:space:]')" || renamed=""
    fi
    if [[ $renamed != "$holder" ]]; then
      mv -n -- "$stale" "$lock" 2>/dev/null || true
      echo "make-app.sh: lock $lock changed hands while reclaiming; retry" >&2
      return 1
    fi
    rm -rf -- "$stale"
    if mkdir -m 700 -- "$lock" 2>/dev/null; then
      claim_lock
      return
    fi
    echo "make-app.sh: lost the race to reclaim a stale lock: $lock" >&2
    return 1
  fi
  echo "make-app.sh: lock $lock exists without a valid pid; if no make-app.sh is running, remove it and retry" >&2
  return 1
}
acquire_lock || exit 1

if [[ -L $app ]]; then
  echo "make-app.sh: app bundle is a symlink: $app" >&2
  exit 1
fi
if [[ -e $app && ! -d $app ]]; then
  echo "make-app.sh: app bundle is not a directory: $app" >&2
  exit 1
fi
if [[ -e $app ]]; then
  marker="$app/Contents/Resources/.thegn-make-app"
  legacy_common="$app/Contents/Resources/common.sh"
  legacy_plist="$app/Contents/Info.plist"
  if [[ ! -f $marker || -L $marker ]]; then
    if [[ ! -f $legacy_common || -L $legacy_common || ! -f $legacy_plist || -L $legacy_plist ]] ||
      ! grep -Fq -e "<string>$bundle_id</string>" -e "<string>com.github.blakeashleyjr.$name</string>" "$legacy_plist"; then
      echo "make-app.sh: existing $app_display was not generated by make-app.sh; move it aside first" >&2
      exit 1
    fi
  fi
fi

staging="$(mktemp -d "$dest/.$name.app.staging.XXXXXXXX")"
mkdir -p "$staging/Contents/MacOS" "$staging/Contents/Resources"
printf 'thegn make-app 1\n' >"$staging/Contents/Resources/.thegn-make-app"
staging_owned=1
if ((batteries)); then
  mkdir -p "$staging/Contents/Resources/fonts"
  install -m 0755 "$bin" "$staging/Contents/MacOS/thegn-bin"
  cp "$verified_input_dir/staged/thegn-release-identity.json" "$staging/Contents/Resources/thegn-release-identity.json"
  install -m 0755 "$batteries_alacritty" "$staging/Contents/MacOS/alacritty"
  cp "$batteries_font" "$staging/Contents/Resources/fonts/$(basename "$batteries_font")"
  cp "$alacritty_config" "$staging/Contents/Resources/alacritty.toml"
  cat >"$staging/Contents/Resources/fontconfig.conf" <<'EOF'
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <dir>__THEGN_BUNDLED_FONT_DIR__</dir>
  <cachedir>__THEGN_FONT_CACHE_DIR__</cachedir>
</fontconfig>
EOF
fi
login_shell="${SHELL:-/bin/zsh}"

q() { printf '%q' "$1"; }
bin_q="$(q "$bin")"
if ((batteries)); then
  bin_q='"$THEGN_RES/../MacOS/thegn-bin"'
fi

# ── Contents/Resources/common.sh — shared by both entry points ────────────────
# Paths are baked into common.sh; environment values remain data in Resources/env.
{
  cat <<EOF
#!/bin/bash
# Generated by packaging/macos/make-app.sh — do not edit; re-run the generator.
THEGN_RES="\$(cd -- "\$(dirname -- "\${BASH_SOURCE[0]}")" && pwd)"
THEGN_BIN=$bin_q
THEGN_LOGIN_SHELL=$(q "$login_shell")
THEGN_ALACRITTY_CFG=$(q "$alacritty_config")
THEGN_BATTERIES=$(q "$batteries")
THEGN_BUNDLED_TERMINAL="\$THEGN_RES/../MacOS/alacritty"
APP_NAME=$(q "$name")
EOF
  cat <<'EOF'

# A GUI launch inherits launchd's PATH, which contains none of the usual install
# prefixes (nix profiles, ~/.local/bin, Homebrew). Everything here is resolved by
# absolute path instead.
THEGN_DIRS=(
  "$(dirname "$THEGN_BIN")"
  "$HOME/.nix-profile/bin"
  "/etc/profiles/per-user/$USER/bin"
  "/run/current-system/sw/bin"
  "$HOME/.local/bin"
  "/opt/homebrew/bin"
  "/usr/local/bin"
  "$HOME/.cargo/bin"
)

# GUI launches have nowhere to print to, so a failure has to be shown, not
# logged — otherwise the icon bounces once and nothing happens.
alert() {
  /usr/bin/osascript -e "display alert \"$APP_NAME\" message \"$1\" as critical" >/dev/null 2>&1 || true
  echo "$APP_NAME: $1" >&2
}

# Echo a usable thegn binary. The baked path wins; the search covers the case
# where the install moved (a re-installed nix profile, a rebuilt ~/.local/bin).
resolve_bin() {
  if [ "$THEGN_BATTERIES" = 1 ]; then
    [ -x "$THEGN_BIN" ] && { echo "$THEGN_BIN"; return 0; }
    return 1
  fi
  if [ -x "$THEGN_BIN" ]; then
    echo "$THEGN_BIN"
    return 0
  fi
  for d in "${THEGN_DIRS[@]}"; do
    if [ -x "$d/thegn" ]; then
      echo "$d/thegn"
      return 0
    fi
  done
  return 1
}

# Export every KEY=VALUE record of the NUL-separated env file as data, without executing generated source.
load_env() {
  local kv key
  [ -f "$THEGN_RES/env" ] && [ ! -L "$THEGN_RES/env" ] || { alert "launcher environment file missing: $THEGN_RES/env"; return 1; }
  while IFS= read -r -d '' kv; do
    [[ $kv == *=* ]] || { alert "invalid launcher environment entry in $THEGN_RES/env"; return 1; }
    key="${kv%%=*}"
    [[ $key =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || { alert "invalid launcher environment entry in $THEGN_RES/env"; return 1; }
    export "$key=${kv#*=}"
  done <"$THEGN_RES/env"
  if [[ -n $kv ]]; then
    alert "unterminated launcher environment entry in $THEGN_RES/env"
    return 1
  fi
}

# The command line a terminal is asked to run: a LOGIN shell, so thegn sees the
# same PATH as an interactive terminal. The login profile runs first; launch.sh
# then exports the baked env data, so those values retain precedence.
#
# $2 is the resolved terminal (a path, or empty for the Terminal.app fallback).
# THEGN_ALACRITTY_CONFIG is exported ONLY when Alacritty is the terminal that
# will actually run: it tells thegn's font picker which file to patch, and
# Alacritty is 4th of 5 candidates here. Exported unconditionally, a bundle that
# resolved to Ghostty still pointed the picker at the Alacritty profile — so
# "Switch font" edited a file nothing was reading and reported success.
thegn_command() {
  local bin="$1" term="${2:-}" config_override="${3:-}"
  printf 'exec %s %s %s %s' \
    "$(printf '%q' "${BASH:-/bin/bash}")" \
    "$(printf '%q' "$THEGN_RES/launch.sh")" \
    "$(printf '%q' "$bin")" \
    "$(printf '%q' "$term")" \
    "$(printf '%q' "$config_override")"
}
EOF
} >"$staging/Contents/Resources/common.sh"
chmod 0644 "$staging/Contents/Resources/common.sh"

: >"$staging/Contents/Resources/env"
for kv in ${envs+"${envs[@]}"}; do
  printf '%s\0' "$kv" >>"$staging/Contents/Resources/env"
done
chmod 0644 "$staging/Contents/Resources/env"

# ── Contents/Resources/launch.sh — static environment loader ────────────────
cat >"$staging/Contents/Resources/launch.sh" <<'EOF'
#!/bin/bash
# Generated by packaging/macos/make-app.sh — do not edit; re-run the generator.
set -uo pipefail
# shellcheck source=/dev/null
. "$(cd -- "$(dirname -- "$0")" && pwd)/common.sh"
bin="${1:?}"
term="${2:-}"
config_override="${3:-}"
load_env || exit 1
if [ -n "$config_override" ]; then
  export THEGN_ALACRITTY_CONFIG="$config_override"
elif [ "$THEGN_BATTERIES" != 1 ] && [ -n "$THEGN_ALACRITTY_CFG" ] && [ "$(basename "$term")" = alacritty ]; then
  export THEGN_ALACRITTY_CONFIG="$THEGN_ALACRITTY_CFG"
fi
exec "$bin"
EOF
chmod 0755 "$staging/Contents/Resources/launch.sh"

# ── Contents/MacOS/<name> — the bundle executable ────────────────────────────
cat >"$staging/Contents/MacOS/$name" <<EOF
#!/bin/bash
# Generated by packaging/macos/make-app.sh — do not edit; re-run the generator.
set -uo pipefail
RES="\$(cd -- "\$(dirname -- "\$0")/../Resources" && pwd)"
# shellcheck source=/dev/null
. "\$RES/common.sh"
TERM_PREF=$(q "$terminal")
EOF
cat >>"$staging/Contents/MacOS/$name" <<'EOF'

bin="$(resolve_bin)" || {
  alert "thegn binary not found. Re-run ./install.sh (or 'just macos-app') to point this app at it."
  exit 1
}

if [ "$THEGN_BATTERIES" = 1 ]; then
  config_dir="$HOME/Library/Application Support/Thegn"
  config_file="$config_dir/alacritty.toml"
  if [ ! -e "$config_file" ]; then
    mkdir -p "$config_dir" || { alert "cannot create writable config directory: $config_dir"; exit 1; }
    temp="$(mktemp "$config_dir/.alacritty.XXXXXXXX")" || { alert "cannot stage Alacritty config in $config_dir"; exit 1; }
    if ! cat "$THEGN_RES/alacritty.toml" >"$temp" || ! chmod u+rw "$temp" || ! /usr/bin/perl -e '
use Errno qw(EEXIST);
my ($source, $destination) = @ARGV;
exit 0 if link($source, $destination);
exit 0 if $!{EEXIST} && -f $destination;
exit 1;
' "$temp" "$config_file"
    then
      rm -f -- "$temp"
      alert "cannot write Alacritty config: $config_file"
      exit 1
    fi
    rm -f -- "$temp"
  fi
  font_dir="$THEGN_RES/fonts"
  fontconfig="$config_dir/fontconfig.conf"
  mkdir -p "$config_dir/font-cache" || { alert "cannot create Fontconfig cache directory: $config_dir/font-cache"; exit 1; }
  temp="$(mktemp "$config_dir/.fontconfig.XXXXXXXX")" || { alert "cannot stage Fontconfig config in $config_dir"; exit 1; }
  xml_text() {
    local value="$1"
    value="${value//&/&amp;}"
    value="${value//</&lt;}"
    value="${value//>/&gt;}"
    printf '%s' "$value"
  }
  if ! {
    printf '<?xml version="1.0"?>\n<!DOCTYPE fontconfig SYSTEM "fonts.dtd">\n<fontconfig>\n'
    printf '  <dir>%s</dir>\n' "$(xml_text "$font_dir")"
    printf '  <cachedir>%s</cachedir>\n' "$(xml_text "$config_dir/font-cache")"
    printf '</fontconfig>\n'
  } >"$temp"
  then
    rm -f -- "$temp"
    alert "cannot write Fontconfig config: $fontconfig"
    exit 1
  fi
  if ! chmod 0644 "$temp" || ! /usr/bin/perl -e 'rename($ARGV[0], $ARGV[1]) or die "atomic Fontconfig publication failed: $!\n"' "$temp" "$fontconfig"
  then
    rm -f -- "$temp"
    alert "cannot write Fontconfig config: $fontconfig"
    exit 1
  fi
  export FONTCONFIG_FILE="$fontconfig"
  export THEGN_BATTERIES_FONT_DIR="$font_dir"
  cmd="$(thegn_command "$bin" "$THEGN_BUNDLED_TERMINAL" "$config_file")"
  exec "$THEGN_BUNDLED_TERMINAL" --config-file "$config_file" -e "$THEGN_LOGIN_SHELL" -l -c "$cmd"
fi

# Terminal emulators, most-preferred first. Bundle paths are checked directly
# because a Mac terminal's CLI is usually NOT on PATH — Ghostty, kitty, WezTerm
# and Alacritty all ship as .app bundles whose binary lives inside.
candidates=(
  "$TERM_PREF"
  "$HOME/Applications/Ghostty.app/Contents/MacOS/ghostty"
  "/Applications/Ghostty.app/Contents/MacOS/ghostty"
  "$HOME/Applications/WezTerm.app/Contents/MacOS/wezterm"
  "/Applications/WezTerm.app/Contents/MacOS/wezterm"
  "$HOME/Applications/kitty.app/Contents/MacOS/kitty"
  "/Applications/kitty.app/Contents/MacOS/kitty"
  "$HOME/Applications/Alacritty.app/Contents/MacOS/alacritty"
  "/Applications/Alacritty.app/Contents/MacOS/alacritty"
)
# Nix/Homebrew installs put real CLI binaries in the same prefixes thegn lives in.
for d in "${THEGN_DIRS[@]}"; do
  for t in ghostty wezterm kitty alacritty; do
    candidates+=("$d/$t")
  done
done

term=""
for c in "${candidates[@]}"; do
  if [ -n "$c" ] && [ -x "$c" ]; then
    term="$c"
    break
  fi
done

# Built AFTER the terminal is resolved so the launch script receives its path.
cmd="$(thegn_command "$bin" "$term")"

if [ -n "$term" ]; then
  case "$(basename "$term")" in
  ghostty) exec "$term" -e "$THEGN_LOGIN_SHELL" -l -c "$cmd" ;;
  wezterm) exec "$term" start -- "$THEGN_LOGIN_SHELL" -l -c "$cmd" ;;
  kitty) exec "$term" "$THEGN_LOGIN_SHELL" -l -c "$cmd" ;;
  alacritty)
    if [ -n "$THEGN_ALACRITTY_CFG" ] && [ -f "$THEGN_ALACRITTY_CFG" ]; then
      exec "$term" --config-file "$THEGN_ALACRITTY_CFG" -e "$THEGN_LOGIN_SHELL" -l -c "$cmd"
    fi
    exec "$term" -e "$THEGN_LOGIN_SHELL" -l -c "$cmd"
    ;;
  esac
fi

# Last resort: Terminal.app, which is on every Mac. It runs a `.command` file in
# a login shell of its own, so the runner just execs the binary.
exec /usr/bin/open -a Terminal "$RES/$APP_NAME.command"
EOF
chmod 0755 "$staging/Contents/MacOS/$name"

# ── Contents/Resources/<name>.command — the Terminal.app runner ──────────────
cat >"$staging/Contents/Resources/$name.command" <<'EOF'
#!/bin/bash
# Generated by packaging/macos/make-app.sh — do not edit; re-run the generator.
# Terminal.app opens .command files in a login shell, so no re-exec is needed.
set -uo pipefail
RES="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=/dev/null
. "$RES/common.sh"
bin="$(resolve_bin)" || {
  alert "thegn binary not found. Re-run ./install.sh (or 'just macos-app')."
  exit 1
}
exec "${BASH:-/bin/bash}" "$RES/launch.sh" "$bin" ""
EOF
chmod 0755 "$staging/Contents/Resources/$name.command"

# ── Icon ─────────────────────────────────────────────────────────────────────
if [[ -f $icon ]]; then
  cp "$icon" "$staging/Contents/Resources/$name.icns"
else
  echo "make-app.sh: warning: $icon missing — the app will use a generic icon" \
    "(regenerate with 'python3 scripts/gen-owl-icns.py')" >&2
fi

# ── Info.plist ───────────────────────────────────────────────────────────────
ats_font_key=""
if ((batteries)); then
  # macOS Alacritty uses CoreText, so advertise the bundled faces to the app
  # process through LaunchServices rather than relying on Fontconfig alone.
  ats_font_key='<key>ATSApplicationFontsPath</key><string>fonts</string>'
fi
cat >"$staging/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>$name</string>
  <key>CFBundleDisplayName</key><string>$name</string>
  <key>CFBundleExecutable</key><string>$name</string>
  <key>CFBundleIdentifier</key><string>$bundle_id</string>
  <key>CFBundleIconFile</key><string>$name</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$short_version</string>
  <key>CFBundleVersion</key><string>$build_version</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  $ats_font_key
  <key>NSHighResolutionCapable</key><true/>
  <!-- Deliberately NOT LSUIElement: the launcher execs into the terminal
       emulator, so LaunchServices ends up tracking the terminal and no
       windowless thegn process lingers in the Dock. Marking it an agent would
       buy nothing, and some launchers (Raycast, the app switcher) hide them. -->
</dict>
</plist>
EOF
printf 'APPL????' >"$staging/Contents/PkgInfo"
if command -v plutil >/dev/null 2>&1; then
  if ! plutil -lint "$staging/Contents/Info.plist"; then
    echo "make-app.sh: plist validation failed: $staging/Contents/Info.plist" >&2
    exit 1
  fi
fi

chmod 0755 "$staging"
if python3 "$fs_helper" promote --stage "${staging#./}" --app "$name.app" --bundle-id "$bundle_id" --legacy-bundle-id "com.github.blakeashleyjr.$name"; then
  :
else
  promote_status=$?
  if ((promote_status == 75)); then
    # The helper could not safely remove the displaced generation and also
    # could not exchange it back. Preserve it for recovery; never trap-delete it.
    staging_owned=0
    staging=""
  fi
  exit "$promote_status"
fi
staging=""
staging_owned=0

# Bump the bundle mtime and re-register so Spotlight/Raycast/the Dock pick up a
# re-generated bundle immediately instead of serving a stale cached copy.
touch "$app"
lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
[[ -x $lsregister ]] && "$lsregister" -f "$app" >/dev/null 2>&1 || true

echo "wrote app bundle: $dest_display/$name.app"
echo "  launches: $bin (in a terminal window; Spotlight/Raycast/Dock searchable as '$name')"
