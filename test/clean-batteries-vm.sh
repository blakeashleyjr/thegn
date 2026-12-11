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
if [[ -z ${VM_IMAGE:-} ]]; then
  echo "clean-batteries-vm: set VM_IMAGE to the exact clean VM image identifier" >&2
  exit 2
fi
[[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] || {
  echo "clean-batteries-vm: run in an x86_64 Linux VM" >&2
  exit 2
}
[[ $(git -C "$repo" describe --exact-match --tags HEAD 2>/dev/null || true) == "$tag" ]] || {
  echo "clean-batteries-vm: checkout HEAD must be exactly release tag $tag" >&2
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

# Verify the standalone installer's binary input against its published checksum
# and GitHub build-provenance attestation before executing it.
download="$work/release"
mkdir -p "$download"
archive="thegn-$tag-x86_64-unknown-linux-gnu.tar.gz"
gh release download "$tag" --repo blakeashleyjr/thegn --dir "$download" \
  --pattern "$archive" --pattern "${archive%.tar.gz}.sha256"
(cd "$download" && sha256sum -c "${archive%.tar.gz}.sha256")
gh attestation verify "$download/$archive" --repo blakeashleyjr/thegn
release_record="thegn-$tag-release.json"
release_manifest="thegn-$tag-manifest.json"
gh release download "$tag" --repo blakeashleyjr/thegn --dir "$download" \
  --pattern "$release_record" --pattern "$release_manifest"
gh attestation verify "$download/$release_manifest" --repo blakeashleyjr/thegn
python3 - "$download/$release_record" "$tag" "$(git -C "$repo" rev-parse HEAD)" <<'PY'
import json
import sys

record_path, expected_tag, expected_commit = sys.argv[1:]
with open(record_path, encoding="utf-8") as record_file:
    record = json.load(record_file)
if record["tag"] != expected_tag or record["commit"] != expected_commit:
    raise SystemExit("clean-batteries-vm: release record does not match this checkout")
for key in ("tag", "tag_object", "commit", "workflow_sha", "run_id"):
    print(f"release {key}: {record[key]}")
PY
previous_archive="thegn-$previous_tag-x86_64-unknown-linux-gnu.tar.gz"
gh release download "$previous_tag" --repo blakeashleyjr/thegn --dir "$download" \
  --pattern "$previous_archive" --pattern "${previous_archive%.tar.gz}.sha256"
(cd "$download" && sha256sum -c "${previous_archive%.tar.gz}.sha256")
gh attestation verify "$download/$previous_archive" --repo blakeashleyjr/thegn

# Assert the locked Nix wrapper's launcher inputs and preserve an existing
# terminal config across an actual launch.
nix_config="$XDG_CONFIG_HOME/thegn/alacritty.toml"
printf 'user-owned Nix Alacritty config\n' >"$nix_config"
cp "$nix_config" "$work/nix-config.before"
nix_package="$(nix build "github:blakeashleyjr/thegn/$tag#batteries" --no-link --print-out-paths)"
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
echo "Nix batteries launcher inputs:"
grep -E 'export (THEGN_ALACRITTY_CONFIG|THEGN_BATTERIES_ALACRITTY|THEGN_BATTERIES_FONT_PACKAGE|FONTCONFIG_FILE)=' \
  "$nix_launcher"
xvfb-run -a nix run "github:blakeashleyjr/thegn/$previous_tag#batteries" -- --version
cmp -s "$work/nix-config.before" "$nix_config" || {
  echo "clean-batteries-vm: previous Nix batteries changed the existing Alacritty config" >&2
  exit 1
}
xvfb-run -a nix run "github:blakeashleyjr/thegn/$tag#batteries" -- --version
cmp -s "$work/nix-config.before" "$nix_config" || {
  echo "clean-batteries-vm: Nix batteries changed the existing Alacritty config" >&2
  exit 1
}
profile="$work/nix-profile"
nix profile install --profile "$profile" "github:blakeashleyjr/thegn/$previous_tag#batteries"
xvfb-run -a "$profile/bin/thegn-batteries" --version
nix profile remove --profile "$profile" 0
nix profile install --profile "$profile" "github:blakeashleyjr/thegn/$tag#batteries"
xvfb-run -a "$profile/bin/thegn-batteries" --version
cmp -s "$work/nix-config.before" "$nix_config" || {
  echo "clean-batteries-vm: Nix profile upgrade changed the existing Alacritty config" >&2
  exit 1
}
nix profile remove --profile "$profile" 0
echo "PASS Nix profile: install, replace with $tag, uninstall; existing config preserved"
echo "PASS Nix batteries: $previous_tag -> $tag; pinned launcher inputs; existing config preserved"

# Use the attested GNU archive with the installer from this exact release
# checkout. The installer reuses host Alacritty when present; otherwise it builds
# its pinned version user-locally. All paths are under this private HOME.
stage="$work/stage"
mkdir -p "$stage/target/release"
mkdir -p "$work/previous"
tar -xzf "$download/$previous_archive" -C "$work/previous"
cp "$work/previous/thegn" "$stage/target/release/thegn"
cp "$work/previous/thegn-musl" "$stage/target/release/thegn-musl"
cp "$repo/install.sh" "$stage/install.sh"
cp -R "$repo/config" "$stage/config"
standalone_config="$XDG_CONFIG_HOME/thegn/alacritty.toml"
printf 'user-owned standalone Alacritty config\n' >"$standalone_config"
cp "$standalone_config" "$work/standalone-config.before"
install_output="$work/standalone-install.log"
(cd "$stage" && ./install.sh --batteries "$HOME/.local/bin") >"$install_output"
tar -xzf "$download/$archive" -C "$work"
install -m 0755 "$work/thegn" "$work/thegn-musl" "$stage/target/release/"
(cd "$stage" && ./install.sh --batteries "$HOME/.local/bin") >"$work/standalone-upgrade.log"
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
grep -Fq -- "--config-file $standalone_config" "$HOME/.local/bin/tg"
grep -Fq 'FiraCode Nerd Font' "$install_output"
echo "Standalone batteries components:"
cat "$marker"
cat "$install_output"
cmp -s "$work/standalone-config.before" "$standalone_config" || {
  echo "clean-batteries-vm: standalone installer changed the existing Alacritty config" >&2
  exit 1
}

xvfb-run -a "$HOME/.local/bin/tg" --standalone --version
fc-match --format '%{file}\n' "FiraCode Nerd Font" |
  grep -Fq "$XDG_DATA_HOME/fonts/thegn-nerd-fonts/" || {
  echo "clean-batteries-vm: installed Fira Code Nerd Font was not selected" >&2
  exit 1
}
cmp -s "$work/standalone-config.before" "$standalone_config" || {
  echo "clean-batteries-vm: standalone launch changed the existing Alacritty config" >&2
  exit 1
}
echo "PASS standalone Linux batteries: terminal launcher, user-local font, existing config preserved"

echo "PASS standalone upgrade: $previous_tag -> $tag"
(cd "$stage" && ./install.sh --uninstall "$HOME/.local/bin")
[[ -f $standalone_config ]] || {
  echo "clean-batteries-vm: uninstall removed the user's Alacritty config" >&2
  exit 1
}
echo "PASS standalone uninstall: user Alacritty config retained"
echo "clean-batteries-vm: smoke checks passed for $tag"
