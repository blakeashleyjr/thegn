#!/usr/bin/env bash
# Rehearse the published Linux batteries launchers in a disposable x86_64 VM.
# Run from a checkout of the exact release tag with a graphical session.
#
# Usage: test/clean-batteries-vm.sh v<version> v<previous-version>
# Needs: gh, nix, git, sha256sum, tar, fc-cache, fc-match, xvfb-run.
# A missing host Alacritty makes install.sh build its pinned user-local copy;
# that path also needs the documented compiler and system libraries.

set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tag="${1:-}"
previous_tag="${2:-}"
if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.-]+)?$ ||
  ! $previous_tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.-]+)?$ ]]; then
  echo "usage: $0 v<version> v<previous-version>" >&2
  exit 2
fi
for tool in gh nix git sha256sum tar fc-cache fc-match python3 xvfb-run; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "clean-batteries-vm: required tool not found: $tool" >&2
    exit 2
  }
done
nix_features="$(nix show-config | sed -n 's/^experimental-features = //p')"
[[ " $nix_features " == *" flakes "* && " $nix_features " == *" nix-command "* ]] || {
  echo "clean-batteries-vm: enable Nix experimental features nix-command and flakes" >&2
  exit 2
}
if [[ -z ${VM_IMAGE:-} ]]; then
  echo "clean-batteries-vm: set VM_IMAGE to the exact clean VM image identifier" >&2
  exit 2
fi
# Keep gh's ordinary authenticated configuration visible after HOME is isolated.
gh_config_dir="${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/gh}"
GH_CONFIG_DIR="$gh_config_dir" gh auth status --hostname github.com >/dev/null || {
  echo "clean-batteries-vm: authenticate gh before running; draft release download access is required" >&2
  exit 2
}
export GH_CONFIG_DIR="$gh_config_dir"
[[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] || {
  echo "clean-batteries-vm: run in an x86_64 Linux VM" >&2
  exit 2
}
[[ $(git -C "$repo" describe --exact-match --tags HEAD 2>/dev/null || true) == "$tag" ]] || {
  echo "clean-batteries-vm: checkout HEAD must be exactly release tag $tag" >&2
  exit 2
}
[[ -z $(git -C "$repo" status --porcelain) ]] || {
  echo "clean-batteries-vm: release checkout must be clean" >&2
  exit 2
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
export HOME="$work/home"
export XDG_CONFIG_HOME="$HOME/.config"
export XDG_DATA_HOME="$HOME/.local/share"
mkdir -p "$XDG_CONFIG_HOME/thegn" "$XDG_DATA_HOME" "$work/bin"
export PATH="$work/bin:$HOME/.local/bin:$PATH"

echo "release tag: $tag"
echo "upgrade source tag: $previous_tag"
echo "VM image: $VM_IMAGE"
cat /etc/os-release
uname -a
echo "release commit: $(git -C "$repo" rev-parse HEAD)"
echo "flake.lock sha256: $(sha256sum "$repo/flake.lock" | awk '{print $1}')"
set -x

# Verify each release manifest, archive digest/size, and archive provenance.
download="$work/release"
mkdir -p "$download"
verify_release() {
  local release_tag="$1" manifest="$download/thegn-$1-manifest.json"
  local archive="thegn-$release_tag-x86_64-unknown-linux-gnu.tar.gz"
  local verification="$download/$release_tag-attestation.json"
  gh release download "$release_tag" --repo blakeashleyjr/thegn --dir "$download" \
    --pattern "$archive" --pattern "${archive%.tar.gz}.sha256" \
    --pattern "thegn-$release_tag-release.json" --pattern "thegn-$release_tag-manifest.json"
  python3 packaging/release.py verify-assets --tag "$release_tag" \
    --release-manifest "$manifest" --asset "$download/$archive" \
    --asset "$download/${archive%.tar.gz}.sha256"
  local commit workflow_sha run_id tag_object resolved_commit resolved_object
  read -r commit tag_object workflow_sha run_id < <(python3 - "$manifest" "$release_tag" <<'PY'
import json
import sys

manifest_path, expected_tag = sys.argv[1:]
with open(manifest_path, encoding="utf-8") as file:
    record = json.load(file)
if record.get("tag") != expected_tag:
    raise SystemExit("clean-batteries-vm: manifest release tag mismatch")
for key in ("tag_object", "commit", "workflow_sha", "run_id"):
    if not isinstance(record.get(key), (str, int)):
        raise SystemExit(f"clean-batteries-vm: manifest missing generation field {key}")
print(record["commit"], record["tag_object"], record["workflow_sha"], record["run_id"])
PY
  )
  echo "release tag: $release_tag"
  echo "release generation: commit=$commit tag_object=$tag_object workflow_sha=$workflow_sha run_id=$run_id"
  resolved_commit="$(git -C "$repo" rev-parse "$release_tag^{commit}")"
  resolved_object="$(git -C "$repo" rev-parse "$release_tag^{tag}")"
  [[ $resolved_commit == "$commit" && $resolved_object == "$tag_object" ]] || {
    echo "clean-batteries-vm: tag $release_tag differs from verified generation" >&2
    return 1
  }
  gh attestation verify "$manifest" --repo blakeashleyjr/thegn \
    --signer-workflow blakeashleyjr/thegn/.github/workflows/release.yml \
    --source-digest "$workflow_sha" --format json >"$verification"
  python3 packaging/release.py verify-attestation --archive "$manifest" \
    --verification "$verification" --repository blakeashleyjr/thegn \
    --server-url https://github.com --source-digest "$workflow_sha" --run-id "$run_id"
  gh attestation verify "$download/$archive" --repo blakeashleyjr/thegn \
    --signer-workflow blakeashleyjr/thegn/.github/workflows/release.yml \
    --source-digest "$workflow_sha" --format json >"$verification"
  python3 packaging/release.py verify-attestation --archive "$download/$archive" \
    --verification "$verification" --repository blakeashleyjr/thegn \
    --server-url https://github.com --source-digest "$workflow_sha" --run-id "$run_id"
  printf '%s\n' "$commit" >"$download/$release_tag.commit"
}
verify_release "$tag"
verify_release "$previous_tag"
archive="thegn-$tag-x86_64-unknown-linux-gnu.tar.gz"
previous_archive="thegn-$previous_tag-x86_64-unknown-linux-gnu.tar.gz"
current_commit="$(<"$download/$tag.commit")"
previous_commit="$(<"$download/$previous_tag.commit")"
[[ $(git -C "$repo" rev-parse HEAD) == "$current_commit" ]] || {
  echo "clean-batteries-vm: checkout commit differs from verified current generation" >&2
  exit 1
}
for source_commit in "$current_commit" "$previous_commit"; do
  git -C "$repo" cat-file -e "$source_commit^{commit}" || {
    echo "clean-batteries-vm: verified source commit is missing locally: $source_commit" >&2
    exit 1
  }
done
nix_resolved_revision() {
  nix flake metadata "github:blakeashleyjr/thegn/$1" --json |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["locked"]["rev"])'
}
[[ $(nix_resolved_revision "$current_commit") == "$current_commit" &&
  $(nix_resolved_revision "$previous_commit") == "$previous_commit" ]] || {
    echo "clean-batteries-vm: Nix resolved a revision outside the verified generations" >&2
    exit 1
  }

# Assert the locked Nix wrapper's launcher inputs and preserve an existing
# terminal config across an actual launch.
nix_config="$XDG_CONFIG_HOME/thegn/alacritty.toml"
cat >"$nix_config" <<'TOML'
[font]
size = 12.0

[font.normal]
family = "DejaVu Sans Mono"
TOML
mkdir -p "$XDG_CONFIG_HOME/fontconfig"
cat >"$XDG_CONFIG_HOME/fontconfig/fonts.conf" <<'XML'
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig><match target="pattern"><edit name="family" mode="prepend"><string>DejaVu Sans</string></edit></match></fontconfig>
XML
cp "$nix_config" "$work/nix-config.before"
nix_config_before="$work/nix-config.before"
cp "$XDG_CONFIG_HOME/fontconfig/fonts.conf" "$work/fontconfig.before"
nix_previous_package="$(nix build "github:blakeashleyjr/thegn/$previous_commit#batteries" --no-link --print-out-paths)"
nix_package="$(nix build "github:blakeashleyjr/thegn/$current_commit#batteries" --no-link --print-out-paths)"
nix_previous_child="$(sed -n 's/^[[:space:]]*-e "\(.*\)" "\$@"$/\1/p' "$nix_previous_package/bin/thegn-batteries")"
nix_child="$(sed -n 's/^[[:space:]]*-e "\(.*\)" "\$@"$/\1/p' "$nix_package/bin/thegn-batteries")"
[[ -x $nix_previous_child && -x $nix_child ]] || {
  echo "clean-batteries-vm: Nix launcher child paths do not resolve" >&2
  exit 1
}
nix_launcher="$nix_package/bin/thegn-batteries"
for input in THEGN_ALACRITTY_CONFIG THEGN_BATTERIES_ALACRITTY \
  THEGN_BATTERIES_FONT_PACKAGE FONTCONFIG_FILE; do
  grep -Fq "export $input=" "$nix_launcher" || {
    echo "clean-batteries-vm: Nix launcher is missing $input" >&2
    exit 1
  }
done
grep -Fq -- '--config-file "$config_file"' "$nix_launcher" || {
  echo "clean-batteries-vm: Nix launcher does not pass the selected config" >&2
  exit 1
}
fontconfig_path="$(sed -n 's/^export FONTCONFIG_FILE="\(.*\)"$/\1/p' "$nix_launcher")"
alacritty_package="$(sed -n 's/^export THEGN_BATTERIES_ALACRITTY="\(.*\)"$/\1/p' "$nix_launcher")"
font_package="$(sed -n 's/^export THEGN_BATTERIES_FONT_PACKAGE="\(.*\)"$/\1/p' "$nix_launcher")"
[[ -f $fontconfig_path && -x $alacritty_package && -d $font_package ]] || {
  echo "clean-batteries-vm: Nix launcher paths do not resolve" >&2
  exit 1
}
echo "Nix batteries inputs: alacritty=$alacritty_package font=$font_package fontconfig=$fontconfig_path"
fresh_nix_config="$work/fresh-nix-config"
XDG_CONFIG_HOME="$fresh_nix_config" xvfb-run -a nix run \
  "github:blakeashleyjr/thegn/$current_commit#batteries" -- --version
cmp -s "$repo/config/alacritty.toml" "$fresh_nix_config/thegn/alacritty.toml" || {
  echo "clean-batteries-vm: Nix batteries did not generate the expected config on a fresh profile" >&2
  exit 1
}
nix_font="$(FONTCONFIG_FILE="$fontconfig_path" fc-match --format '%{family} %{file}\n' 'FiraCode Nerd Font')"
[[ $nix_font == *FiraCode* && $nix_font == *"$font_package"* ]] || {
  echo "clean-batteries-vm: Nix Fontconfig did not select the bundled font: $nix_font" >&2
  exit 1
}
xvfb-run -a nix run "github:blakeashleyjr/thegn/$previous_commit#batteries" -- --version
previous_nix_version="$("$nix_previous_child" --version)"
[[ $previous_nix_version == *"${previous_tag#v}"* ]] || {
  echo "clean-batteries-vm: previous Nix child reported unexpected version: $previous_nix_version" >&2
  exit 1
}
echo "previous Nix child version: $previous_nix_version"
cmp -s "$nix_config_before" "$nix_config" && cmp -s "$work/fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
  echo "clean-batteries-vm: previous Nix batteries changed the existing Alacritty config" >&2
  exit 1
}
xvfb-run -a nix run "github:blakeashleyjr/thegn/$current_commit#batteries" -- --version
current_nix_version="$("$nix_child" --version)"
[[ $current_nix_version == *"${tag#v}"* ]] || {
  echo "clean-batteries-vm: current Nix child reported unexpected version: $current_nix_version" >&2
  exit 1
}
echo "current Nix child version: $current_nix_version"
cmp -s "$nix_config_before" "$nix_config" && cmp -s "$work/fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
  echo "clean-batteries-vm: Nix batteries changed the existing Alacritty config" >&2
  exit 1
}
profile="$work/nix-profile"
nix profile install --profile "$profile" "github:blakeashleyjr/thegn/$previous_commit#batteries"
xvfb-run -a "$profile/bin/thegn-batteries" --version
cmp -s "$nix_config_before" "$nix_config" && cmp -s "$work/fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
  echo "clean-batteries-vm: previous Nix profile launch changed pre-existing configs" >&2
  exit 1
}
[[ $("$nix_previous_child" --version) == *"${previous_tag#v}"* ]] || {
  echo "clean-batteries-vm: previous Nix profile child version mismatch" >&2
  exit 1
}
nix profile remove --profile "$profile" --all
nix profile install --profile "$profile" "github:blakeashleyjr/thegn/$current_commit#batteries"
profile_generation="$(readlink -f "$profile/bin/thegn-batteries")"
[[ $profile_generation == "$nix_package/bin/thegn-batteries" ]] || {
  echo "clean-batteries-vm: Nix profile does not point to the verified current generation" >&2
  exit 1
}
xvfb-run -a "$profile/bin/thegn-batteries" --version
[[ $("$nix_child" --version) == *"${tag#v}"* ]] || {
  echo "clean-batteries-vm: upgraded Nix profile child version mismatch" >&2
  exit 1
}
cmp -s "$nix_config_before" "$nix_config" && cmp -s "$work/fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
  echo "clean-batteries-vm: Nix profile upgrade changed the existing Alacritty config" >&2
  exit 1
}
nix profile remove --profile "$profile" --all
[[ ! -e $profile/bin/thegn-batteries ]] || {
  echo "clean-batteries-vm: Nix profile removal left its launcher" >&2
  exit 1
}
cmp -s "$nix_config_before" "$nix_config" && cmp -s "$work/fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
  echo "clean-batteries-vm: Nix removal changed pre-existing configs" >&2
  exit 1
}
echo "PASS Nix profile: install, replace with $tag, uninstall; existing config preserved"
echo "PASS Nix batteries: $previous_tag -> $tag; pinned launcher inputs; existing config preserved"

stage="$work/stage"
standalone_config="$XDG_CONFIG_HOME/thegn/alacritty.toml"
cat >"$standalone_config" <<'TOML'
[font]
size = 12.0

[font.normal]
family = "DejaVu Sans Mono"
TOML
cp "$standalone_config" "$work/standalone-config.before"
cp "$XDG_CONFIG_HOME/fontconfig/fonts.conf" "$work/standalone-fontconfig.before"
extract_release() {
  local release_tag="$1" release_commit="$2" binary_root="$work/$release_tag"
  mkdir -p "$binary_root" "$stage"
  tar -xzf "$download/thegn-$release_tag-x86_64-unknown-linux-gnu.tar.gz" -C "$binary_root"
  git -C "$repo" archive "$release_commit" install.sh config | tar -x -C "$stage"
}
extract_release "$previous_tag" "$previous_commit"
mkdir -p "$stage/target/release"
cp "$work/$previous_tag/thegn" "$stage/target/release/thegn"
cp "$work/$previous_tag/thegn-musl" "$stage/target/release/thegn-musl"
previous_install_output="$work/standalone-previous-install.log"
(cd "$stage" && ./install.sh --batteries --verified-binary "$work/$previous_tag/thegn" \
  "$HOME/.local/bin") >"$previous_install_output"
marker="$XDG_DATA_HOME/thegn/batteries/marker"
alacritty_path="$(sed -n 's/^alacritty=//p' "$marker")"
font_dir="$(sed -n 's/^font_dir=//p' "$marker")"
font_files=("$font_dir"/*.ttf)
grep -Fq "alacritty_config=$standalone_config" "$marker"
[[ -x $alacritty_path && -d $font_dir && -f ${font_files[0]} ]] || {
  echo "clean-batteries-vm: standalone marker does not resolve terminal and font inputs" >&2
  cat "$marker" >&2
  exit 1
}
grep -Fq "$alacritty_path --config-file $standalone_config" "$HOME/.local/bin/tg"
grep -Fq 'FiraCode Nerd Font' "$previous_install_output"
echo "Standalone batteries components:"
cat "$marker"
cat "$previous_install_output"
cmp -s "$work/standalone-config.before" "$standalone_config" &&
  cmp -s "$work/standalone-fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
    echo "clean-batteries-vm: standalone installer changed the existing Alacritty config" >&2
    exit 1
  }

previous_version_output="$(xvfb-run -a "$HOME/.local/bin/thegn" --version)"
[[ $previous_version_output == *"${previous_tag#v}"* ]] || {
  echo "clean-batteries-vm: standalone previous binary reported unexpected version: $previous_version_output" >&2
  exit 1
}
echo "previous standalone child version: $previous_version_output"
xvfb-run -a "$HOME/.local/bin/tg" --standalone --version
fc-match --format '%{file}\n' "FiraCode Nerd Font" |
  grep -Fq "$XDG_DATA_HOME/fonts/thegn-nerd-fonts/" || {
    echo "clean-batteries-vm: installed Fira Code Nerd Font was not selected" >&2
    exit 1
  }
cmp -s "$work/standalone-config.before" "$standalone_config" &&
  cmp -s "$work/standalone-fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
    echo "clean-batteries-vm: standalone launch changed the existing Alacritty config" >&2
    exit 1
  }
echo "PASS standalone Linux batteries: terminal launcher, user-local font, existing config preserved"

extract_release "$tag" "$current_commit"
cp "$work/$tag/thegn" "$stage/target/release/thegn"
cp "$work/$tag/thegn-musl" "$stage/target/release/thegn-musl"
current_install_output="$work/standalone-current-install.log"
(cd "$stage" && ./install.sh --batteries --verified-binary "$work/$tag/thegn" \
  "$HOME/.local/bin") >"$current_install_output"
current_version_output="$(xvfb-run -a "$HOME/.local/bin/thegn" --version)"
[[ $current_version_output == *"${tag#v}"* ]] || {
  echo "clean-batteries-vm: standalone current binary reported unexpected version: $current_version_output" >&2
  exit 1
}
echo "current standalone child version: $current_version_output"
cat "$current_install_output"
fc-match --format '%{file}\n' "FiraCode Nerd Font" |
  grep -Fq "$XDG_DATA_HOME/fonts/thegn-nerd-fonts/" || {
    echo "clean-batteries-vm: upgraded standalone font was not selected" >&2
    exit 1
  }
cmp -s "$work/standalone-config.before" "$standalone_config" &&
  cmp -s "$work/standalone-fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
    echo "clean-batteries-vm: standalone upgrade changed pre-existing configs" >&2
    exit 1
  }
xvfb-run -a "$HOME/.local/bin/tg" --standalone --version
cmp -s "$work/standalone-config.before" "$standalone_config" &&
  cmp -s "$work/standalone-fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
    echo "clean-batteries-vm: standalone current launch changed pre-existing configs" >&2
    exit 1
  }
echo "PASS standalone upgrade: $previous_tag -> $tag"
(cd "$stage" && ./install.sh --uninstall "$HOME/.local/bin")
[[ -f $standalone_config && ! -e $HOME/.local/bin/thegn && ! -e $HOME/.local/bin/tg &&
  ! -e $HOME/.local/bin/tg-tui && ! -e $marker && ! -e $font_dir ]] || {
    echo "clean-batteries-vm: standalone uninstall left launchers, marker, or owned font files" >&2
    exit 1
  }
cmp -s "$work/standalone-config.before" "$standalone_config" &&
  cmp -s "$work/standalone-fontconfig.before" "$XDG_CONFIG_HOME/fontconfig/fonts.conf" || {
    echo "clean-batteries-vm: standalone uninstall changed pre-existing configs" >&2
    exit 1
  }
echo "PASS standalone uninstall: launchers, marker and font removed; user configs retained"
echo "clean-batteries-vm: smoke checks passed for $tag"
