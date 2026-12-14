#!/usr/bin/env bash
# install.sh — standalone (non-Nix) install of the native compositor host.
#
# Installs:
#   tg               — opens thegn in the CURRENT terminal (also forwards CLI verbs)
#   tg -s|--standalone — opens thegn in a dedicated alacritty window (bundled profile)
#   tg-tui           — always the current terminal (compat alias for `tg`)
#   thegn            — direct native host binary for CLI verbs/current-terminal use
# Plus a `.desktop` app-launcher entry (Exec=tg --standalone) with the owl icon.
set -euo pipefail

# Pins match the flake's batteries package (Alacritty version and Nerd Fonts
# v3.5.0 fixed-output derivation).
batteries_font_url="https://github.com/ryanoasis/nerd-fonts/releases/download/v3.5.0/FiraCode.tar.xz"
batteries_font_sha256="32226dc81bb30ea421cdc49ba2134b93c2b43096992c829504a3004d2537420d"
batteries_alacritty_version="0.17.0"

usage() {
  cat >&2 <<'EOF'
usage: ./install.sh [--dry-run] [--uninstall] [--verified-binary FILE] [bindir]

  --dry-run  print the install plan without building or changing files
  --uninstall remove the artifacts recorded in the install manifest (only files whose hash still matches); your config is kept
  --batteries install Linux user-local Alacritty/font batteries
  --verified-binary FILE install this pre-verified release binary without building Thegn

bindir defaults to ~/.local/bin.
EOF
}

shell_quote() {
  printf '%q' "$1"
}

# Desktop Entry Exec arguments use their own quoting rules, not shell quoting.
# Quote one complete argument and escape every character interpreted by the
# desktop-entry string/field-code parser. A literal percent is represented as
# %% so it cannot introduce a field code.
desktop_quote_arg() {
  local input="$1" output='"' character index
  for ((index = 0; index < ${#input}; index++)); do
    character="${input:index:1}"
    # shellcheck disable=SC1003 # $'\\' is a literal backslash, not an escaped quote
    case "$character" in
    [[:cntrl:]] | '=')
      echo "install.sh: desktop Exec executable contains a control character or '='" >&2
      return 1
      ;;
    $'\\') output+='\\\\' ;;
    '"') output+='\"' ;;
    '`') output+='\\`' ;;
    '$') output+='\\$' ;;
    '%') output+='%%' ;;
    *) output+="$character" ;;
    esac
  done
  output+='"'
  printf '%s' "$output"
}

desktop_escape_string() {
  local input="$1" output='' character index
  for ((index = 0; index < ${#input}; index++)); do
    character="${input:index:1}"
    # shellcheck disable=SC1003 # $'\\' is a literal backslash, not an escaped quote
    case "$character" in
    [[:cntrl:]])
      echo "install.sh: desktop entry strings cannot contain control characters" >&2
      return 1
      ;;
    $'\\') output+='\\' ;;
    *) output+="$character" ;;
    esac
  done
  printf '%s' "$output"
}

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dry_run=0
batteries=0
uninstall=0
verified_binary=""
bindir=""

while (($#)); do
  case "$1" in
  --dry-run)
    dry_run=1
    ;;
  --batteries)
    batteries=1
    ;;
  --uninstall)
    uninstall=1
    ;;
  --verified-binary)
    shift
    if (($# == 0)) || [[ -n $verified_binary ]]; then
      echo "install.sh: --verified-binary requires exactly one file" >&2
      usage
      exit 2
    fi
    verified_binary="$1"
    ;;
  -h | --help)
    usage
    exit 0
    ;;
  --*)
    echo "unknown option: $1" >&2
    usage
    exit 2
    ;;
  *)
    if [[ -n $bindir ]]; then
      echo "only one bindir may be provided" >&2
      usage
      exit 2
    fi
    bindir="$1"
    ;;
  esac
  shift
done

if ((uninstall && batteries)); then
  echo "install.sh: --uninstall cannot be combined with --batteries" >&2
  usage
  exit 2
fi
if ((uninstall)) && [[ -n $verified_binary ]]; then
  echo "install.sh: --uninstall cannot be combined with --verified-binary" >&2
  exit 2
fi

bindir="${bindir:-$HOME/.local/bin}"
: "${XDG_CONFIG_HOME:=$HOME/.config}"
: "${XDG_DATA_HOME:=$HOME/.local/share}"
[[ $XDG_CONFIG_HOME == /* ]] || XDG_CONFIG_HOME="$PWD/$XDG_CONFIG_HOME"
[[ $XDG_DATA_HOME == /* ]] || XDG_DATA_HOME="$PWD/$XDG_DATA_HOME"

if [[ $bindir != /* ]]; then
  echo "install.sh: bindir must be an absolute path: $bindir" >&2
  exit 2
fi

release_bin="$here/target/release/thegn"
if [[ -n $verified_binary ]]; then
  [[ -f $verified_binary && -x $verified_binary ]] || {
    echo "install.sh: verified binary must be an executable regular file: $verified_binary" >&2
    exit 2
  }
  release_bin="$verified_binary"
fi
alacritty_config="$here/config/alacritty.toml"
tg_tui="$bindir/tg-tui"
apps_dir="$XDG_DATA_HOME/applications"
desktop_file="$apps_dir/thegn.desktop"
icon_src="$here/config/thegn.svg"
icon_dir="$XDG_DATA_HOME/icons/hicolor/scalable/apps"
icon_file="$icon_dir/thegn.svg"
config_dir="$XDG_CONFIG_HOME/thegn"
config_file="$config_dir/config.toml"
manifest_dir="$XDG_DATA_HOME/thegn"
manifest_file="$manifest_dir/install-manifest"

# Launcher integration is per-platform, because the registry is:
#
#   Linux/BSD — a freedesktop `.desktop` entry + an hicolor icon (GNOME/KDE/rofi).
#   macOS     — a generated `thegn.app` bundle in ~/Applications, which is what
#               Spotlight/Raycast/Alfred/the Dock index (packaging/macos/make-app.sh).
#   Windows   — nothing yet; the binaries and wrappers still install normally.
#
# Opt OUT of the freedesktop path by name (rather than opting Linux in) so the
# BSDs, which do have freedesktop launchers, keep getting the entry.
desktop_integration=1
macos_app=0
macos_app_dir="$HOME/Applications"
make_app="$here/packaging/macos/make-app.sh"
case "$(uname -s)" in
Darwin)
  desktop_integration=0
  macos_app=1
  ;;
MINGW* | MSYS* | CYGWIN*) desktop_integration=0 ;;
esac

if ((batteries)) && [[ $(uname -s) != Linux ]]; then
  echo "install.sh: --batteries is Linux-only (macOS batteries is deferred; use nix run github:blakeashleyjr/thegn#batteries)" >&2
  exit 2
fi

batteries_terminal_source=""
batteries_terminal=""
batteries_root="$XDG_DATA_HOME/thegn/batteries"
batteries_config="$XDG_CONFIG_HOME/thegn/alacritty.toml"
batteries_font_dir="$XDG_DATA_HOME/fonts/thegn-nerd-fonts"
batteries_marker="$batteries_root/marker"
if ((batteries)); then
  if [[ ${THEGN_INSTALL_ASSUME_NO_HOST_ALACRITTY-} != 1 ]] && command -v alacritty >/dev/null 2>&1; then
    batteries_terminal_source=host
    batteries_terminal="$(command -v alacritty)"
    [[ $batteries_terminal == /* ]] || batteries_terminal="$PWD/$batteries_terminal"
    if [[ $batteries_terminal == /nix/store/* ]]; then
      echo "install.sh: warning: host Alacritty is in /nix/store and may disappear after garbage collection: $batteries_terminal" >&2
    fi
  else
    batteries_terminal_source=user-local
    batteries_terminal="$batteries_root/bin/alacritty"
  fi
fi

preflight_conflict=0
report_conflict() {
  echo "install.sh: refusing $1: $2" >&2
  preflight_conflict=1
}

check_destination_chain() {
  local path="$1" current="" component
  [[ $path == /* ]] || return 0
  IFS=/ read -r -a path_components <<<"$path"
  for component in "${path_components[@]}"; do
    [[ -n $component ]] || continue
    current+="/$component"
    if [[ -L $current ]]; then
      report_conflict "$current" "is a symlink in a destination path"
      return 1
    fi
    if [[ -e $current && ! -d $current ]]; then
      report_conflict "$current" "is not a directory in a destination path"
      return 1
    fi
  done
}

check_file_shape() {
  local path="$1"
  if [[ -L $path ]]; then
    report_conflict "$path" "is a symlink"
  elif [[ -e $path && ! -f $path ]]; then
    report_conflict "$path" "is not a regular file"
  fi
}

# A marker string alone is not ownership proof: any unrelated file can contain
# it. Replacements require an exact path and content hash from the versioned
# manifest written by the previous successful install.
manifest_hashes=()
manifest_paths=()
manifest_loaded=0
read_manifest() {
  local size header line hash path remainder index seen_path found_identity=0
  manifest_hashes=()
  manifest_paths=()
  manifest_loaded=0
  [[ -e $manifest_file || -L $manifest_file ]] || return 0
  [[ -f $manifest_file && ! -L $manifest_file ]] || {
    echo "install.sh: refusing install manifest $manifest_file: is not a regular file" >&2
    return 1
  }
  size="$(wc -c <"$manifest_file")"
  ((size <= 65536)) || {
    echo "install.sh: refusing install manifest $manifest_file: exceeds 65536 bytes" >&2
    return 1
  }
  if ! cmp -s -- "$manifest_file" <(LC_ALL=C tr -d '\000' <"$manifest_file"); then
    echo "install.sh: refusing install manifest $manifest_file: contains NUL bytes" >&2
    return 1
  fi
  IFS= read -r header <"$manifest_file" || header=""
  [[ $header == 'thegn-install-manifest 1' ]] || {
    echo "install.sh: refusing install manifest $manifest_file: invalid version header" >&2
    return 1
  }
  if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
    echo "install.sh: sha256sum or shasum is required to verify the install manifest" >&2
    return 1
  fi
  while IFS= read -r line || [[ -n $line ]]; do
    [[ $line =~ ^([0-9a-f]{64})$'\t'(/.+)$ ]] || {
      echo "install.sh: refusing manifest: malformed or NUL-containing record" >&2
      return 1
    }
    hash="${BASH_REMATCH[1]}"
    path="${BASH_REMATCH[2]}"
    case "$path" in
    "$bindir/thegn" | "$tg_tui" | "$bindir/tg" | "$batteries_marker" | "$batteries_config" | "$batteries_root/bin/alacritty") ;;
    *)
      if ((desktop_integration)) && [[ $path == "$icon_file" || $path == "$desktop_file" ]]; then
        :
      elif [[ $path == "$batteries_font_dir/"*.ttf ]]; then
        remainder="${path#"$batteries_font_dir/"}"
        [[ -n $remainder && $remainder != */* ]] || return 1
      else
        echo "install.sh: refusing manifest path outside this install's roots: $path" >&2
        return 1
      fi
      ;;
    esac
    for seen_path in "${manifest_paths[@]}"; do
      [[ $seen_path != "$path" ]] || {
        echo "install.sh: refusing manifest: duplicate path $path" >&2
        return 1
      }
    done
    manifest_hashes+=("$hash")
    manifest_paths+=("$path")
    if [[ -f $path && ! -L $path ]] && [[ $(sha256 "$path") == "$hash" ]]; then
      found_identity=1
    fi
  done < <(tail -n +2 "$manifest_file")
  ((${#manifest_paths[@]} > 0)) || {
    echo "install.sh: refusing install manifest $manifest_file: no artifact records" >&2
    return 1
  }
  ((found_identity)) || {
    echo "install.sh: refusing install manifest $manifest_file: no recorded artifact has a matching hash" >&2
    return 1
  }
  manifest_loaded=1
}

manifest_owns_file() {
  local target="$1" index
  [[ -e $target || -L $target ]] || return 0
  [[ -f $target && ! -L $target ]] || return 1
  ((manifest_loaded)) || read_manifest || return 1
  for ((index = 0; index < ${#manifest_paths[@]}; index++)); do
    if [[ ${manifest_paths[index]} == "$target" ]]; then
      [[ $(sha256 "$target") == "${manifest_hashes[index]}" ]]
      return $?
    fi
  done
  return 1
}

sha256() {
  local output
  if command -v sha256sum >/dev/null 2>&1; then
    output="$(sha256sum <"$1")" || return 1
  elif command -v shasum >/dev/null 2>&1; then
    output="$(shasum -a 256 <"$1")" || return 1
  else
    echo "install.sh: sha256sum or shasum is required to write the install manifest" >&2
    return 1
  fi
  [[ $output =~ ^([0-9a-f]{64})[[:space:]] ]] || return 1
  printf '%s\n' "${BASH_REMATCH[1]}"
}

validate_desktop_entry() {
  local file="$1" launcher="$2" tryexec="$3" validator_file="${4:-$1}" line key value seen=$'\n' group_seen=0
  local type_ok=0 name_ok=0 installer_ok=0 exec_ok=0 tryexec_ok=0 icon_ok=0
  local key_pattern='^[A-Za-z0-9-]+(\[[A-Za-z0-9_@.-]+\])?='
  local validator_output

  if [[ ! -f $file || ! -r $file ]]; then
    echo "install.sh: desktop entry $file: is not a readable regular file" >&2
    return 1
  fi

  while IFS= read -r line || [[ -n $line ]]; do
    if [[ -z $line ]]; then
      continue
    fi
    if ((group_seen == 0)); then
      if [[ $line != '[Desktop Entry]' ]]; then
        echo "install.sh: desktop entry $file: first non-blank line is not [Desktop Entry]" >&2
        return 1
      fi
      group_seen=1
      continue
    fi
    if [[ $line == '['* ]]; then
      echo "install.sh: desktop entry $file: contains a second group" >&2
      return 1
    fi
    if [[ $line == \#* ]]; then
      continue
    fi
    if [[ $line == *[[:cntrl:]]* ]]; then
      echo "install.sh: desktop entry $file: contains a control character" >&2
      return 1
    fi
    if [[ ! $line =~ $key_pattern ]]; then
      echo "install.sh: desktop entry $file: malformed key/value line" >&2
      return 1
    fi
    key="${line%%=*}"
    value="${line#*=}"
    if [[ $seen == *$'\n'"$key"$'\n'* ]]; then
      echo "install.sh: desktop entry $file: duplicate key $key" >&2
      return 1
    fi
    seen+="$key"$'\n'
    case "$key=$value" in
    'Type=Application') type_ok=1 ;;
    'Name=thegn') name_ok=1 ;;
    'X-Thegn-Installer=true') installer_ok=1 ;;
    "Exec=$launcher --standalone") exec_ok=1 ;;
    "TryExec=$tryexec") tryexec_ok=1 ;;
    'Icon=thegn') icon_ok=1 ;;
    esac
  done <"$file"

  if ((group_seen == 0)); then
    echo "install.sh: desktop entry $file: missing [Desktop Entry] group" >&2
    return 1
  fi
  if ((type_ok == 0 || name_ok == 0 || installer_ok == 0 || exec_ok == 0 || tryexec_ok == 0 || icon_ok == 0)); then
    echo "install.sh: desktop entry $file: missing or incorrect required value" >&2
    return 1
  fi

  if ! command -v desktop-file-validate >/dev/null 2>&1; then
    echo "install.sh: desktop-file-validate is required to validate launcher entries" >&2
    return 1
  fi
  if ! validator_output="$(desktop-file-validate "$validator_file" 2>&1)"; then
    echo "install.sh: desktop entry $file: desktop-file-validate rejected it" >&2
    if [[ -n $validator_output ]]; then
      printf '%s\n' "$validator_output" >&2
    fi
    return 1
  fi
  return 0
}

owned_install_locks=()
remove_install_lock() {
  local lock_path lock_pid
  for lock_path in "${owned_install_locks[@]}"; do
    lock_pid=""
    if [[ -f $lock_path/pid ]]; then
      IFS= read -r lock_pid <"$lock_path/pid" || true
    fi
    if [[ $lock_pid == "$$" ]]; then
      rm -rf -- "$lock_path"
    fi
  done
}

acquire_install_lock() {
  # Acquire every shared integration-root lock in sorted order to avoid both
  # bindir races and config/data cross-lock races.
  local root install_lock lock_pid lock_mtime lock_age
  local -a lock_roots=("$bindir" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME") lock_roots_sorted=()
  ((macos_app)) && lock_roots+=("$macos_app_dir")
  while IFS= read -r root; do
    lock_roots_sorted+=("$root")
  done < <(printf '%s\n' "${lock_roots[@]}" | LC_ALL=C sort -u)
  trap remove_install_lock EXIT
  for root in "${lock_roots_sorted[@]}"; do
    mkdir -p "$root"
    install_lock="$root/.thegn-install.lock"
    if ! mkdir "$install_lock" 2>/dev/null; then
      lock_pid=""
      if [[ -f $install_lock/pid ]]; then
        IFS= read -r lock_pid <"$install_lock/pid" || true
      fi
      if [[ $lock_pid =~ ^[0-9]+$ ]] && kill -0 "$lock_pid" 2>/dev/null; then
        echo "install.sh: another install is running (pid $lock_pid); lock $install_lock" >&2
        exit 1
      fi
      if [[ ! -e $install_lock/pid ]]; then
        if stat -c %Y "$install_lock" >/dev/null 2>&1; then
          lock_mtime="$(stat -c %Y "$install_lock")"
        else
          lock_mtime="$(stat -f %m "$install_lock")"
        fi
        lock_age=$(($(date +%s) - lock_mtime))
        if ((lock_age <= 10)); then
          echo "install.sh: another install is starting; lock $install_lock" >&2
          exit 1
        fi
      fi
      rm -rf -- "$install_lock"
      if ! mkdir "$install_lock" 2>/dev/null; then
        echo "install.sh: could not reclaim install lock $install_lock" >&2
        exit 1
      fi
    fi
    owned_install_locks+=("$install_lock")
    printf '%s\n' "$$" >"$install_lock/pid.tmp"
    mv -f -- "$install_lock/pid.tmp" "$install_lock/pid"
  done
}

run_uninstall() {
  local entry_path path_kept=0 index
  local -a kept_paths=()

  if [[ ! -e $manifest_file && ! -L $manifest_file ]]; then
    echo "install.sh: no install manifest at $manifest_file; nothing to uninstall" >&2
    return 1
  fi
  check_destination_chain "$XDG_DATA_HOME" || return 1
  check_destination_chain "$manifest_dir" || return 1
  if ((!dry_run)); then
    acquire_install_lock
  fi
  read_manifest || return 1
  if [[ -e $config_file || -L $config_file ]]; then
    echo "kept your config: $config_file"
  fi
  if ((macos_app)) && [[ -e $macos_app_dir/thegn.app || -L $macos_app_dir/thegn.app ]]; then
    echo "install.sh: $macos_app_dir/thegn.app is not tracked by the manifest and must be removed by hand"
  fi
  for ((index = 0; index < ${#manifest_paths[@]}; index++)); do
    entry_path="${manifest_paths[index]}"
    if [[ ! -e $entry_path && ! -L $entry_path ]]; then
      echo "already absent: $entry_path"
      continue
    fi
    if [[ -L $entry_path ]]; then
      if ((dry_run)); then
        echo "would keep $entry_path: is a symlink"
      else
        echo "refusing $entry_path: is a symlink"
      fi
      ((path_kept += 1))
      kept_paths+=("$entry_path")
      continue
    fi
    if [[ ! -f $entry_path ]]; then
      if ((dry_run)); then
        echo "would keep $entry_path: is not a regular file"
      else
        echo "refusing $entry_path: is not a regular file"
      fi
      ((path_kept += 1))
      kept_paths+=("$entry_path")
      continue
    fi
    if [[ $(sha256 "$entry_path") != "${manifest_hashes[index]}" ]]; then
      if ((dry_run)); then
        echo "would keep $entry_path: changed since install"
      else
        echo "kept $entry_path: changed since install"
      fi
      ((path_kept += 1))
      kept_paths+=("$entry_path")
      continue
    fi
    if ((dry_run)); then
      echo "would remove $entry_path"
    elif rm -f -- "$entry_path"; then
      echo "removed $entry_path"
    else
      echo "kept $entry_path: removal failed" >&2
      ((path_kept += 1))
      kept_paths+=("$entry_path")
    fi
  done
  if ((dry_run)); then
    if ((path_kept)); then
      echo "install.sh: uninstall incomplete; kept paths are listed above" >&2
      return 1
    fi
    echo "would remove manifest $manifest_file"
    return 0
  fi
  if ((path_kept)); then
    echo "install.sh: uninstall incomplete; kept: ${kept_paths[*]}" >&2
    return 1
  fi
  rm -f -- "$manifest_file"
  rmdir "$batteries_font_dir" 2>/dev/null || true
  rmdir "$batteries_root/bin" 2>/dev/null || true
  rmdir "$batteries_root" 2>/dev/null || true
  return 0
}

preflight() {
  preflight_conflict=0
  local dir path component current
  local -a path_roots path_components destination_dirs
  # A safe leaf is not enough if an ancestor can redirect writes elsewhere.
  # Reject symlink components in every selected destination path before making
  # directories, including ancestors above XDG roots and bindir.
  path_roots=("$bindir" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME")
  ((macos_app)) && path_roots+=("$macos_app_dir")
  for path in "${path_roots[@]}"; do
    [[ $path == /* ]] || continue
    if [[ $path == *[[:cntrl:]]* ]]; then
      report_conflict "$path" "contains a control character"
      continue
    fi
    current=""
    IFS=/ read -r -a path_components <<<"$path"
    for component in "${path_components[@]}"; do
      [[ -n $component ]] || continue
      current+="/$component"
      if [[ -L $current ]]; then
        report_conflict "$current" "is a symlink in a destination path"
        break
      fi
    done
  done
  destination_dirs=("$bindir" "$config_dir" "$manifest_dir")
  if ((desktop_integration)); then
    destination_dirs+=("$apps_dir" "$icon_dir")
  fi
  if ((batteries)); then
    destination_dirs+=("$batteries_root/bin" "$batteries_font_dir" "$(dirname "$batteries_config")")
  fi
  if ((macos_app)); then
    destination_dirs+=("$macos_app_dir")
  fi
  for path in "${destination_dirs[@]}"; do
    check_destination_chain "$path" || true
  done
  for dir in "$bindir" "$config_dir"; do
    if [[ -L $dir ]]; then
      report_conflict "$dir" "is a symlink"
    elif [[ -e $dir && ! -d $dir ]]; then
      report_conflict "$dir" "is not a directory"
    fi
  done
  if ((desktop_integration)); then
    for dir in "$apps_dir" "$icon_dir" "$manifest_dir"; do
      if [[ -L $dir ]]; then
        report_conflict "$dir" "is a symlink"
      elif [[ -e $dir && ! -d $dir ]]; then
        report_conflict "$dir" "is not a directory"
      fi
    done
  else
    if [[ -L $manifest_dir ]]; then
      report_conflict "$manifest_dir" "is a symlink"
    elif [[ -e $manifest_dir && ! -d $manifest_dir ]]; then
      report_conflict "$manifest_dir" "is not a directory"
    fi
  fi
  if ((macos_app)); then
    if [[ -L $macos_app_dir ]]; then
      report_conflict "$macos_app_dir" "is a symlink"
    elif [[ -e $macos_app_dir && ! -d $macos_app_dir ]]; then
      report_conflict "$macos_app_dir" "is not a directory"
    fi
  fi
  if ((desktop_integration)) && ! desktop_quote_arg "$bindir/tg" >/dev/null; then
    report_conflict "$bindir" "cannot be represented in a freedesktop Exec field"
  fi
  if ((desktop_integration)) && [[ $bindir == *%* ]]; then
    report_conflict "$bindir" "literal percent paths are not discoverable by supported desktop launchers"
  fi
  if ((desktop_integration)) && ! command -v desktop-file-validate >/dev/null 2>&1; then
    report_conflict "$desktop_file" "desktop-file-validate is required to validate the launcher"
  fi
  if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
    report_conflict "$manifest_file" "sha256sum or shasum is required"
  fi
  if [[ -e $manifest_file || -L $manifest_file ]]; then
    read_manifest || preflight_conflict=1
  fi
  check_file_shape "$bindir/thegn"
  for path in "$bindir/thegn" "$tg_tui" "$bindir/tg"; do
    if [[ -e $path || -L $path ]]; then
      if ! manifest_owns_file "$path"; then
        report_conflict "$path" "existing file is not owned by a matching install manifest"
      fi
    fi
  done

  if ((desktop_integration)); then
    check_file_shape "$desktop_file"
    if [[ -e $desktop_file || -L $desktop_file ]] && ! manifest_owns_file "$desktop_file"; then
      report_conflict "$desktop_file" "existing desktop entry is not owned by a matching install manifest"
    fi
    check_file_shape "$icon_file"
    if [[ -e $icon_file || -L $icon_file ]] && ! manifest_owns_file "$icon_file"; then
      report_conflict "$icon_file" "existing icon is not owned by a matching install manifest"
    fi
  fi

  if [[ -e $manifest_file || -L $manifest_file ]]; then
    if ((!manifest_loaded)); then
      read_manifest || preflight_conflict=1
    fi
  fi

  check_file_shape "$config_file"

  if [[ $batteries == 1 ]]; then
    for dir in "$XDG_DATA_HOME/fonts" "$batteries_font_dir" "$batteries_root"; do
      if [[ -L $dir ]]; then
        report_conflict "$dir" "is a symlink"
      elif [[ -e $dir && ! -d $dir ]]; then
        report_conflict "$dir" "is not a directory"
      fi
    done
    check_file_shape "$batteries_config"
    check_file_shape "$batteries_marker"
    for path in "$batteries_marker" "$batteries_config" "$batteries_root/bin/alacritty"; do
      if [[ -e $path || -L $path ]] && ! manifest_owns_file "$path"; then
        report_conflict "$path" "existing batteries artifact is not owned by a matching install manifest"
      fi
    done
    if [[ $batteries_terminal_source == user-local ]]; then
      local missing=()
      command -v tar >/dev/null 2>&1 || missing+=(tar)
      command -v xz >/dev/null 2>&1 || missing+=(xz)
      if [[ -z ${THEGN_INSTALL_BATTERIES_FONT_SRC-} ]]; then
        command -v curl >/dev/null 2>&1 || missing+=(curl)
      fi
      command -v cmake >/dev/null 2>&1 || missing+=(cmake)
      command -v pkg-config >/dev/null 2>&1 || missing+=(pkg-config)
      if command -v pkg-config >/dev/null 2>&1 && ! pkg-config --exists fontconfig freetype2 xkbcommon; then
        missing+=("pkg-config modules fontconfig freetype2 xkbcommon")
      fi
      if ((${#missing[@]})); then
        echo "install.sh: --batteries Alacritty build prerequisites missing: ${missing[*]}" >&2
        preflight_conflict=1
      fi
    fi
  fi
}

if ((uninstall)); then
  run_uninstall
  exit $?
fi

preflight
if ((preflight_conflict)); then
  exit 1
fi

if ((dry_run)); then
  echo "dry-run: preflight passed; no files will be changed"
  if [[ -e $config_file ]]; then
    echo "config: preserve existing $config_file"
  else
    echo "config: create private default -> $config_file"
  fi
  echo "$bindir/thegn <- copy of $release_bin"
  echo "$bindir/tg-tui wrapper -> $bindir/thegn (current terminal)"
  if ((batteries)); then
    echo "$bindir/tg wrapper -> $tg_tui (current terminal); tg -s|--standalone -> $batteries_terminal --config-file $batteries_config -e $tg_tui"
  else
    echo "$bindir/tg wrapper -> $tg_tui (current terminal); tg -s|--standalone -> alacritty --config-file $alacritty_config -e $tg_tui"
  fi
  echo "manifest: publish versioned ownership record -> $manifest_file (last)"
  if ((batteries)); then
    echo "batteries terminal ($batteries_terminal_source): $batteries_terminal"
    if [[ $batteries_terminal_source == user-local ]]; then
      echo "batteries Alacritty build: cargo install --locked --root $batteries_root alacritty --version $batteries_alacritty_version"
    fi
    echo "batteries font: $batteries_font_url sha256=$batteries_font_sha256 -> $batteries_font_dir"
    if [[ -e $batteries_config ]]; then
      echo "batteries config: kept existing $batteries_config"
    else
      echo "batteries config: copy $here/config/alacritty.toml -> $batteries_config"
    fi
    echo "batteries marker: $batteries_marker"
  fi
  if ((desktop_integration)); then
    echo "$icon_file -> $icon_src (owl app icon)"
    echo "$desktop_file -> app-launcher entry (Exec=$bindir/tg --standalone, Icon=thegn)"
  elif ((macos_app)); then
    echo "$macos_app_dir/thegn.app -> Spotlight/Raycast/Dock launcher (opens a terminal running $bindir/thegn)"
  else
    echo "(no launcher entry — no .desktop registry and no macOS app bundle on this platform)"
  fi
  exit 0
fi

if ((macos_app)) && { ! command -v python3 >/dev/null 2>&1 || ! python3 -c 'import sys; raise SystemExit(sys.version_info < (3, 9))'; }; then
  echo "install.sh: Python 3.9 or newer is required for safe macOS app-bundle staging; install Python 3.9+ before retrying" >&2
  exit 1
fi

acquire_install_lock

preflight
if ((preflight_conflict)); then
  exit 1
fi

declare -a journal_targets=() journal_backups=() journal_published=() staged_files=() backup_dirs=()
declare -a published_battery_paths=()
transaction_committed=0
desktop_validation_dir=""
rollback_install() {
  local i target backup failed=0 entry_failed
  for ((i = ${#journal_targets[@]} - 1; i >= 0; i--)); do
    target="${journal_targets[i]}"
    backup="${journal_backups[i]}"
    entry_failed=0
    if [[ $backup == new ]]; then
      if [[ ${journal_published[i]} == 1 ]] && ! rm -f -- "$target"; then
        failed=1
      fi
    elif [[ -n $backup ]]; then
      if [[ -e $backup || -L $backup ]]; then
        if [[ ${journal_published[i]} == 1 ]] && ! rm -f -- "$target"; then
          entry_failed=1
          failed=1
        fi
        if ((entry_failed == 0)) && ln "$backup" "$target"; then
          if ! rm -f -- "$backup"; then
            failed=1
          fi
        else
          failed=1
        fi
      elif [[ ! -e $target && ! -L $target ]]; then
        failed=1
      fi
    fi
  done
  return "$failed"
}
cleanup_install() {
  local status=$? rollback_succeeded=1
  trap - EXIT
  if ((status != 0 && !transaction_committed)) && ((${#journal_targets[@]} > 0)); then
    if rollback_install; then
      echo "install.sh: install failed; restored the previous installation" >&2
    else
      rollback_succeeded=0
      echo "install.sh: install failed; rollback was incomplete" >&2
    fi
  fi
  if ((transaction_committed || rollback_succeeded)) && ((${#backup_dirs[@]} > 0)); then
    rm -rf -- "${backup_dirs[@]}"
  fi
  if [[ -n ${batteries_staging-} ]]; then
    rm -rf -- "$batteries_staging"
  fi
  if [[ -n $desktop_validation_dir ]]; then
    rm -rf -- "$desktop_validation_dir"
  fi
  if ((${#staged_files[@]} > 0)); then
    rm -f -- "${staged_files[@]}"
  fi
  remove_install_lock
  return "$status"
}
trap cleanup_install EXIT

assert_destination_dirs() {
  local dir
  for dir in "$bindir" "$config_dir" "$manifest_dir"; do
    if [[ -L $dir || (-e $dir && ! -d $dir) ]]; then
      echo "install.sh: refusing $dir: destination directory changed" >&2
      return 1
    fi
  done
  if ((batteries)); then
    for dir in "$XDG_DATA_HOME/fonts" "$batteries_font_dir" "$batteries_root"; do
      if [[ -L $dir || (-e $dir && ! -d $dir) ]]; then
        echo "install.sh: refusing $dir: destination directory changed" >&2
        return 1
      fi
    done
  fi
  if ((desktop_integration)); then
    for dir in "$apps_dir" "$icon_dir"; do
      if [[ -L $dir || (-e $dir && ! -d $dir) ]]; then
        echo "install.sh: refusing $dir: destination directory changed" >&2
        return 1
      fi
    done
  fi
  if ((macos_app)) && [[ -L $macos_app_dir || (-e $macos_app_dir && ! -d $macos_app_dir) ]]; then
    echo "install.sh: refusing $macos_app_dir: destination directory changed" >&2
    return 1
  fi
}

commit_file() {
  local tmp="$1" target="$2" backup="new" target_dir backup_dir_for_target
  assert_destination_dirs
  if [[ -e $target || -L $target ]]; then
    if [[ $target == "$manifest_file" ]]; then
      if ! read_manifest; then
        echo "install.sh: refusing $target: existing manifest is not trusted" >&2
        return 1
      fi
    elif ! manifest_owns_file "$target"; then
      echo "install.sh: refusing $target: existing file is not owned by a matching install manifest" >&2
      return 1
    fi
    target_dir="$(dirname "$target")"
    backup_dir_for_target="$(mktemp -d "$target_dir/.thegn-install-backup.XXXXXXXX")"
    backup_dirs+=("$backup_dir_for_target")
    backup="$backup_dir_for_target/original"
  fi
  journal_targets+=("$target")
  journal_backups+=("$backup")
  journal_published+=(0)
  if [[ $backup != new && -e $target ]]; then
    mv -f -- "$target" "$backup"
  fi
  if ! ln "$tmp" "$target"; then
    echo "install.sh: refusing to publish over a path that appeared during install: $target" >&2
    return 1
  fi
  journal_published[${#journal_published[@]}-1]=1
  rm -f -- "$tmp"
}

# THEGN_INSTALL_FAIL_AFTER is a test-only fault-injection seam.
maybe_inject_failure() {
  if [[ ${THEGN_INSTALL_FAIL_AFTER-} == "$1" ]]; then
    echo "install.sh: injected failure after $1" >&2
    exit 1
  fi
}

stage_file() {
  local target="$1" mode="$2"
  mkdir -p "$(dirname "$target")"
  staged_path="$(mktemp "$(dirname "$target")/.thegn-install.XXXXXXXX")"
  staged_files+=("$staged_path")
  chmod "$mode" "$staged_path"
}

if [[ -z $verified_binary ]]; then
  command -v cargo >/dev/null || {
    echo "cargo not found — install Rust or use 'nix profile install'." >&2
    exit 1
  }
  echo "building release binary…"
  (cd "$here" && cargo build --release --workspace --features thegn-host/iroh)
else
  echo "using verified release binary: $verified_binary"
fi

if [[ ! -f $release_bin ]]; then
  echo "build reported success but $release_bin is missing — nothing to install." >&2
  exit 1
fi

if ((batteries)) && [[ $batteries_terminal_source == user-local ]]; then
  command -v cargo >/dev/null || {
    echo "cargo not found — install Rust or provide host Alacritty." >&2
    exit 1
  }
  assert_destination_dirs
  mkdir -p "$manifest_dir"
  batteries_staging="$(mktemp -d "$manifest_dir/.batteries-stage.XXXXXXXX")"
  chmod 0700 "$batteries_staging"
  cargo install --locked --root "$batteries_staging/root" alacritty --version "$batteries_alacritty_version"
  if [[ ! -f $batteries_staging/root/bin/alacritty || -L $batteries_staging/root/bin/alacritty ]]; then
    echo "install.sh: staged Alacritty build did not produce a regular executable" >&2
    exit 1
  fi
  stage_file "$batteries_terminal" 0755
  cp "$batteries_staging/root/bin/alacritty" "$staged_path"
  chmod 0755 "$staged_path"
  commit_file "$staged_path" "$batteries_terminal"
  maybe_inject_failure batteries-alacritty
fi

# COPY, don't symlink into target/. A symlink to $here/target/release/thegn
# breaks the moment you `cargo clean`, prune the worktree, or move the repo —
# silently, and only when you next try to launch. An installed binary should
# survive the source tree it came from. Re-run install.sh to pick up a rebuild.
stage_file "$bindir/thegn" 0755
binary_tmp="$staged_path"
install -m755 "$release_bin" "$binary_tmp"
commit_file "$binary_tmp" "$bindir/thegn"
maybe_inject_failure thegn
installed_bin="$bindir/thegn"

installed_bin_q="$(shell_quote "$installed_bin")"
batteries_config_selected="$alacritty_config"
if ((batteries)); then
  batteries_config_selected="$batteries_config"
  resolved_alacritty="$batteries_terminal"
  resolved_alacritty_q="$(shell_quote "$resolved_alacritty")"
fi
alacritty_config_q="$(shell_quote "$batteries_config_selected")"
tg_tui_q="$(shell_quote "$tg_tui")"

# tg-tui: always the current terminal. THEGN_ALACRITTY_CONFIG points the in-app
# font picker at the alacritty profile it patches — the same bundled profile
# `tg --standalone` launches, so a font switch applies to both.
stage_file "$tg_tui" 0755
tg_tui_tmp="$staged_path"
cat >"$tg_tui_tmp" <<EOF
#!/usr/bin/env bash
# generated by thegn install.sh
set -euo pipefail
export THEGN_ALACRITTY_CONFIG=$alacritty_config_q
exec $installed_bin_q "\$@"
EOF
chmod 0755 "$tg_tui_tmp"
commit_file "$tg_tui_tmp" "$tg_tui"
maybe_inject_failure tg-tui

# tg: current terminal by default; `-s`/`--standalone` (must be the first arg)
# opens a dedicated alacritty window running the bundled, hermetic profile
# (`--config-file` replaces alacritty's default config search entirely, so your
# personal alacritty.toml stays out). Any other args (CLI verbs like `tg list`)
# run in the current terminal.
stage_file "$bindir/tg" 0755
tg_tmp="$staged_path"
cat >"$tg_tmp" <<EOF
#!/usr/bin/env bash
# generated by thegn install.sh
set -euo pipefail

if [[ \${1-} == -s || \${1-} == --standalone ]]; then
  shift
EOF
if ((batteries)); then
  cat >>"$tg_tmp" <<EOF
  resolved_alacritty=$resolved_alacritty_q
  if [[ ! -x "\$resolved_alacritty" ]]; then
    echo "tg: batteries Alacritty not found at \$resolved_alacritty; rerun ./install.sh --batteries." >&2
    exit 127
  fi
  exec $resolved_alacritty_q --config-file $alacritty_config_q -e $tg_tui_q "\$@"
EOF
else
  cat >>"$tg_tmp" <<EOF
  if ! command -v alacritty >/dev/null 2>&1; then
    echo "tg: alacritty not found; install alacritty or run 'tg' to open thegn in the current terminal." >&2
    exit 127
  fi
  exec alacritty --config-file $alacritty_config_q -e $tg_tui_q "\$@"
EOF
fi
cat >>"$tg_tmp" <<EOF
fi

exec $tg_tui_q "\$@"
EOF
chmod 0755 "$tg_tmp"
commit_file "$tg_tmp" "$bindir/tg"
maybe_inject_failure tg

if ((batteries)); then
  # The staging tree lives under the user data root and is private because it
  # contains an untrusted downloaded archive before verification/extraction.
  mkdir -p "$manifest_dir"
  if [[ -z ${batteries_staging-} ]]; then
    batteries_staging="$(mktemp -d "$manifest_dir/.batteries-stage.XXXXXXXX")"
    chmod 0700 "$batteries_staging"
  fi
  mkdir -p "$batteries_staging/extracted"
  if [[ -n ${THEGN_INSTALL_BATTERIES_FONT_SRC-} ]]; then
    cp "$THEGN_INSTALL_BATTERIES_FONT_SRC" "$batteries_staging/FiraCode.tar.xz"
  else
    curl --proto '=https' --tlsv1.2 -fsSL -o "$batteries_staging/FiraCode.tar.xz" "$batteries_font_url"
  fi
  actual_font_sha256="$(sha256 "$batteries_staging/FiraCode.tar.xz")"
  if [[ $actual_font_sha256 != "$batteries_font_sha256" ]]; then
    echo "install.sh: font archive digest mismatch: expected $batteries_font_sha256, got $actual_font_sha256" >&2
    exit 1
  fi
  tar -xJf "$batteries_staging/FiraCode.tar.xz" -C "$batteries_staging/extracted" --no-same-owner --no-same-permissions
  shopt -s nullglob
  font_files=("$batteries_staging/extracted"/*.ttf)
  shopt -u nullglob
  mkdir -p "$batteries_font_dir"
  published_font=0
  for font_file in "${font_files[@]}"; do
    [[ -f $font_file && ! -L $font_file ]] || continue
    font_name="${font_file##*/}"
    stage_file "$batteries_font_dir/$font_name" 0644
    font_tmp="$staged_path"
    cp "$font_file" "$font_tmp"
    chmod 0644 "$font_tmp"
    commit_file "$font_tmp" "$batteries_font_dir/$font_name"
    published_battery_paths+=("$batteries_font_dir/$font_name")
    published_font=1
    maybe_inject_failure font
  done
  if ((! published_font)); then
    echo "install.sh: verified font archive contains no regular top-level .ttf files" >&2
    exit 1
  fi
  batteries_config_created=0
  if [[ ! -e $batteries_config && ! -L $batteries_config ]]; then
    stage_file "$batteries_config" 0644
    batteries_config_tmp="$staged_path"
    cp "$here/config/alacritty.toml" "$batteries_config_tmp"
    chmod 0644 "$batteries_config_tmp"
    commit_file "$batteries_config_tmp" "$batteries_config"
    published_battery_paths+=("$batteries_config")
    batteries_config_created=1
    maybe_inject_failure batteries-config
  fi
  stage_file "$batteries_marker" 0644
  batteries_marker_tmp="$staged_path"
  cat >"$batteries_marker_tmp" <<EOF
version=1
alacritty_source=$batteries_terminal_source
alacritty=$batteries_terminal
font_family=FiraCode Nerd Font
font_version=3.5.0
font_sha256=$batteries_font_sha256
font_dir=$batteries_font_dir
alacritty_config=$batteries_config
EOF
  chmod 0644 "$batteries_marker_tmp"
  commit_file "$batteries_marker_tmp" "$batteries_marker"
  published_battery_paths+=("$batteries_marker")
  if [[ $batteries_terminal_source == user-local ]]; then
    published_battery_paths+=("$batteries_terminal")
  fi
  maybe_inject_failure batteries-marker
  if command -v fc-cache >/dev/null 2>&1; then
    if ! fc-cache -f "$batteries_font_dir" >/dev/null 2>&1; then
      echo "install.sh: fc-cache failed for $batteries_font_dir" >&2
    fi
  fi
fi

if ((desktop_integration)); then
  # Owl app icon: the same perched-sentinel mascot the loading splash draws
  # (config/thegn.svg, generated from crates/thegn-host/src/owl.rs). Installed
  # into the user's hicolor icon theme so `Icon=thegn` resolves in any launcher.
  mkdir -p "$icon_dir"
  if [[ -f $icon_src ]]; then
    stage_file "$icon_file" 0644
    icon_tmp="$staged_path"
    cp "$icon_src" "$icon_tmp"
    printf '\n<!-- generated by thegn install.sh -->\n' >>"$icon_tmp"
    commit_file "$icon_tmp" "$icon_file"
    maybe_inject_failure icon
    echo "wrote app icon: $icon_file"
  else
    echo "warning: $icon_src missing — desktop entry will fall back to a generic icon" >&2
  fi

  # App-launcher entry (GNOME/KDE/rofi/wofi/…): a `.desktop` file so thegn is
  # searchable/pinnable in your launcher. A GUI launcher has no terminal, so it
  # runs `tg --standalone` to open thegn's OWN alacritty window (`Terminal=false`).
  tg_launcher="$bindir/tg"
  mkdir -p "$apps_dir"
  stage_file "$desktop_file" 0644
  desktop_tmp="$staged_path"
  desktop_validation_dir="$(mktemp -d /tmp/thegn-desktop-validate.XXXXXXXX)"
  desktop_validation_real="$(cd -P "$desktop_validation_dir" && pwd)"
  xdg_data_real="$(cd -P "$XDG_DATA_HOME" && pwd)"
  case "$desktop_validation_real/" in
  "$xdg_data_real/"*)
    rm -rf -- "$desktop_validation_dir"
    desktop_validation_dir="$(mktemp -d /var/tmp/thegn-desktop-validate.XXXXXXXX)"
    desktop_validation_real="$(cd -P "$desktop_validation_dir" && pwd)"
    case "$desktop_validation_real/" in
    "$xdg_data_real/"*)
      echo "install.sh: could not create desktop validation directory outside XDG_DATA_HOME" >&2
      exit 1
      ;;
    esac
    ;;
  esac
  desktop_validator_tmp="$desktop_validation_dir/thegn.desktop"
  desktop_launcher="$(desktop_quote_arg "$tg_launcher")"
  desktop_tryexec="$(desktop_escape_string "$tg_launcher")"
  cat >"$desktop_tmp" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=thegn
X-Thegn-Installer=true
GenericName=Git Worktree IDE
Comment=Terminal-native git-worktree IDE + multiplexer
Exec=$desktop_launcher --standalone
TryExec=$desktop_tryexec
Terminal=false
Icon=thegn
Categories=Development;IDE;RevisionControl;
Keywords=git;worktree;terminal;ide;multiplexer;thegn;
StartupNotify=true
EOF
  chmod 0644 "$desktop_tmp"
  cp -- "$desktop_tmp" "$desktop_validator_tmp"
  validate_desktop_entry "$desktop_tmp" "$desktop_launcher" "$desktop_tryexec" "$desktop_validator_tmp" || {
    echo "install.sh: refusing to install an invalid desktop entry" >&2
    exit 1
  }
  commit_file "$desktop_tmp" "$desktop_file"
  maybe_inject_failure desktop
  # Refresh the launcher + icon caches so the entry/icon show up without a
  # re-login (best-effort — not all environments ship the tools).
  command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps_dir" 2>/dev/null || true
  command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t -f "$XDG_DATA_HOME/icons/hicolor" 2>/dev/null || true
  echo "wrote app-launcher entry: $desktop_file"
fi

if ((macos_app)); then
  # macOS launcher: a generated `thegn.app` in ~/Applications. Generated here
  # rather than shipped so it carries no `com.apple.quarantine` xattr — a
  # downloaded .app would need Developer ID signing + notarization to open.
  # The app bundle is not included in the file rollback journal.
  if [[ -x $make_app ]]; then
    "$make_app" --bin "$bindir/thegn" --dest "$macos_app_dir" \
      --alacritty-config "$alacritty_config"
  else
    echo "warning: $make_app missing — no macOS app bundle written" >&2
  fi
fi

if [[ ! -e $config_file && ! -L $config_file ]]; then
  stage_file "$config_file" 0600
  config_tmp="$staged_path"
  cp "$here/config/config.toml.example" "$config_tmp"
  chmod 0600 "$config_tmp"
  if ln "$config_tmp" "$config_file"; then
    journal_targets+=("$config_file")
    journal_backups+=(new)
    journal_published+=(1)
    rm -f -- "$config_tmp"
    echo "wrote default config: $config_file"
  else
    exit 1
  fi
fi

mkdir -p "$manifest_dir"
stage_file "$manifest_file" 0644
manifest_tmp="$staged_path"
manifest_entry() {
  local path="$1" digest
  [[ -f $path && ! -L $path ]] || return 1
  digest="$(sha256 "$path")" || {
    echo "install.sh: could not hash installed artifact $path" >&2
    return 1
  }
  printf '%s\t%s\n' "$digest" "$path"
}
declare -a manifest_artifacts=("$bindir/thegn" "$tg_tui" "$bindir/tg")
if ((manifest_loaded)); then
  for ((index = 0; index < ${#manifest_paths[@]}; index++)); do
    prior_path="${manifest_paths[index]}"
    case "$prior_path" in
    "$batteries_marker" | "$batteries_config" | "$batteries_root/bin/alacritty" | "$batteries_font_dir/"*.ttf)
      if [[ -f $prior_path && ! -L $prior_path ]] &&
        [[ $(sha256 "$prior_path") == "${manifest_hashes[index]}" ]]; then
        manifest_artifacts+=("$prior_path")
      fi
      ;;
    esac
  done
fi
for battery_path in "${published_battery_paths[@]}"; do
  path_seen=0
  for prior_path in "${manifest_artifacts[@]}"; do
    [[ $prior_path != "$battery_path" ]] || path_seen=1
  done
  ((path_seen)) || manifest_artifacts+=("$battery_path")
done
if ((desktop_integration)); then
  manifest_artifacts+=("$icon_file" "$desktop_file")
fi
{
  printf 'thegn-install-manifest 1\n'
  for artifact in "${manifest_artifacts[@]}"; do
    manifest_entry "$artifact"
  done
} >"$manifest_tmp"
commit_file "$manifest_tmp" "$manifest_file"
maybe_inject_failure manifest
transaction_committed=1
if ((${#backup_dirs[@]} > 0)); then
  rm -rf -- "${backup_dirs[@]}"
  backup_dirs=()
fi

# Warn about missing runtime deps (delta is used for diff output; alacritty backs
# the `tg --standalone` dedicated-window launcher).
command -v delta >/dev/null || echo "warning: 'delta' not found — diff output will lack syntax highlighting (install: https://github.com/dandavison/delta)" >&2
if ((batteries)); then
  echo "batteries installed: terminal ($batteries_terminal_source) $batteries_terminal; FiraCode Nerd Font in $batteries_font_dir; config $batteries_config"
else
  command -v alacritty >/dev/null || echo "warning: 'alacritty' not found — 'tg --standalone' opens a dedicated alacritty window; plain 'tg' opens thegn in the current terminal" >&2
fi

echo "installed:"
echo "  $bindir/tg              -> current terminal ($bindir/thegn)"
echo "  $bindir/tg --standalone -> dedicated alacritty window using $alacritty_config"
echo "  $bindir/tg-tui          -> current-terminal native host ($bindir/thegn)"
echo "  $bindir/thegn           <- copy of $release_bin (re-run install.sh after a rebuild)"
# Only report the launcher files this platform actually got — the summary used
# to print the .desktop/icon paths on macOS too, where neither is written.
if ((desktop_integration)); then
  echo "  $icon_file              -> owl app icon"
  echo "  $desktop_file           -> app-launcher entry ('thegn')"
elif ((macos_app)); then
  echo "  $macos_app_dir/thegn.app  -> Spotlight/Raycast/Dock launcher ('thegn')"
fi
echo
echo "Ensure $bindir is on PATH, then run:  tg              # current terminal"
echo "                              or:  tg --standalone  # dedicated alacritty window"
echo "thegn shells out to:  git fzf (or gum) lazygit yazi delta gh"
echo
echo "Nix users: 'nix profile install $here#default' bundles the native host."
