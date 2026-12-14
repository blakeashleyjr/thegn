#!/usr/bin/env bash
set -euo pipefail

# Runs generator logic on Linux through PATH shims; no macOS platform seam is needed.
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
mac_bin="$tmp/mac-bin"
mkdir -p "$mac_bin" "$tmp/home"

cat >"$mac_bin/uname" <<'EOF'
#!/usr/bin/env bash
printf 'Darwin\n'
EOF
cat >"$mac_bin/thegn" <<'EOF'
#!/usr/bin/env bash
if [[ ${1-} == --version ]]; then
  printf 'thegn 1.2.3\n'
else
  printf '%s\n' "$(readlink -f "$0")" >"$THEGN_RUNTIME_LOG.path"
  printf '%s' "${THEGN_ALACRITTY_CONFIG-unset}" >"$THEGN_RUNTIME_LOG.config"
fi
EOF
cat >"$mac_bin/plutil" <<'EOF'
#!/usr/bin/env bash
exit "${FAKE_PLUTIL_STATUS:-0}"
EOF
cat >"$mac_bin/envdump" <<'EOF'
#!/usr/bin/env bash
if [[ ${1-} == --version ]]; then
  printf 'thegn 1.2.3\n'
else
  printf '%s' "$TG_PROBE" >"$ENVDUMP_OUT"
  printf '%s' "${TG_EMPTY-unset}" >"$ENVDUMP_OUT.empty"
fi
EOF
cat >"$mac_bin/versioned-thegn" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$FAKE_VERSION"
EOF
cat >"$mac_bin/install" <<'EOF'
#!/usr/bin/env bash
if [[ ${FAIL_BATTERIES_COPY:-0} == 1 && " $* " == *thegn-bin* ]]; then
  exit 1
fi
exec /usr/bin/install "$@"
EOF
chmod 0755 "$mac_bin/uname" "$mac_bin/thegn" "$mac_bin/plutil" "$mac_bin/envdump" "$mac_bin/versioned-thegn" "$mac_bin/install"

cat >"$mac_bin/git" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case " $* " in
  *" rev-parse HEAD "*)
    printf '%s\n' "${RELEASE_SOURCE_COMMIT:-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}"
    ;;
  *" ls-remote "*)
    printf '%s\trefs/tags/v1.2.3\n' \
      "${RELEASE_TAG_OBJECT:-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb}"
    printf '%s\trefs/tags/v1.2.3^{}\n' \
      "${RELEASE_SOURCE_COMMIT:-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}"
    ;;
  *) exit 91 ;;
esac
EOF
cat >"$mac_bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ ${1-} == api ]]; then
  [[ ${GH_API_STATUS:-0} == 0 ]] || exit 92
  cat <<JSON
{
  "id": 12345,
  "status": "completed",
  "conclusion": "success",
  "path": ".github/workflows/release.yml",
  "head_repository": {"full_name": "blakeashleyjr/thegn"},
  "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "run_attempt": 1
}
JSON
elif [[ ${1-} == attestation && ${2-} == verify ]]; then
  [[ ${GH_ATTESTATION_STATUS:-0} == 0 ]] || exit 93
  manifest="${3-}"
  digest="$(sha256sum "$manifest" | cut -d ' ' -f 1)"
  python3 - "$digest" <<'PY'
import json
import sys

digest = sys.argv[1]
print(json.dumps([{"verificationResult": {
    "signature": {"certificate": {
        "sourceRepositoryURI": "https://github.com/blakeashleyjr/thegn",
        "buildSignerURI": "https://github.com/blakeashleyjr/thegn/.github/workflows/release.yml@refs/tags/v1.2.3",
        "sourceRepositoryDigest": "a" * 40,
        "runnerEnvironment": "github-hosted",
        "runInvocationURI": "https://github.com/blakeashleyjr/thegn/actions/runs/12345/attempts/1",
    }},
    "statement": {"subject": [{"digest": {"sha256": digest}}]},
}}]))
PY
else
  exit 94
fi
EOF
chmod 0755 "$mac_bin/git" "$mac_bin/gh"

run_make_app() {
  PATH="$mac_bin:$PATH" HOME="$tmp/home" SHELL=/bin/bash FAKE_PLUTIL_STATUS="${FAKE_PLUTIL_STATUS:-0}" \
    "$repo/packaging/macos/make-app.sh" --bin "$mac_bin/thegn" "$@"
}

assert_no_workdirs() {
  local dest="$1" app_name="${2:-thegn}"
  if find "$dest" -mindepth 1 -maxdepth 1 \
    \( -name ".$app_name.app.staging.*" -o -name ".$app_name.app.old.*" -o -name ".$app_name.app.lock" \) -print -quit | grep -q .; then
    echo "make-app test: unexpected staging/old/lock directory in $dest" >&2
    return 1
  fi
}

fail() {
  echo "make-app test: $1" >&2
  exit 1
}

# fresh bundle
apps="$tmp/apps"
run_make_app --dest "$apps" >/dev/null || fail "fresh bundle generation failed"
bundle="$apps/thegn.app"
for required in \
  "$bundle/Contents/MacOS/thegn" \
  "$bundle/Contents/Resources/common.sh" \
  "$bundle/Contents/Resources/env" \
  "$bundle/Contents/Resources/launch.sh" \
  "$bundle/Contents/Resources/thegn.command" \
  "$bundle/Contents/Resources/.thegn-make-app" \
  "$bundle/Contents/Info.plist" \
  "$bundle/Contents/PkgInfo"; do
  [[ -f $required ]] || fail "fresh bundle missing $required"
done
[[ -x "$bundle/Contents/MacOS/thegn" ]] || fail "fresh bundle executable is not executable"
assert_no_workdirs "$apps" || fail "fresh bundle left temporary directories"
mkdir -p "$mac_bin/ordinary-terminal"
cat >"$mac_bin/ordinary-terminal/alacritty" <<'EOF'
#!/usr/bin/env bash
[[ ${1-} == -e && ${4-} == -c ]] || exit 31
"$2" -l -c "$5"
EOF
chmod 0755 "$mac_bin/ordinary-terminal/alacritty"
ordinary_apps="$tmp/ordinary-launch"
run_make_app --dest "$ordinary_apps" --terminal "$mac_bin/ordinary-terminal/alacritty" >/dev/null || fail "ordinary launch bundle generation failed"
THEGN_RUNTIME_LOG="$tmp/ordinary-runtime" PATH="$mac_bin:/usr/bin:/bin" HOME="$tmp/home" USER=fixture-user \
  bash "$ordinary_apps/thegn.app/Contents/MacOS/thegn" || fail "ordinary direct launch failed"
grep -Fxq "$mac_bin/thegn" "$tmp/ordinary-runtime.path" || fail "ordinary launcher did not execute its selected Thegn binary"

# Opt-in batteries bundle carries the launcher binary, terminal and font. The
# stub terminal executes the generated login command and records its runtime
# inputs so this fixture needs neither a GUI nor a real Alacritty install.
batteries_alacritty="$tmp/alacritty-stub"
batteries_font="$tmp/FiraCodeNerdFont-Regular.ttf"
batteries_mono_font="$tmp/FiraCodeNerdFontMono-Regular.ttf"
batteries_home="$tmp/batteries-home"
batteries_apps="$tmp/batteries apps & ampersand"
mkdir -p "$batteries_home"
mkdir -p "$batteries_home/.config/alacritty"
printf 'pre-existing terminal profile\n' >"$batteries_home/.config/alacritty/alacritty.toml"
printf 'fixture-font-bytes\n' >"$batteries_font"
printf 'mono-font-bytes\n' >"$batteries_mono_font"
cat >"$batteries_alacritty" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ ${1-} == --config-file && -f ${2-} && -w ${2-} ]] || exit 21
[[ ${FONTCONFIG_FILE-} == "$HOME/Library/Application Support/Thegn/fontconfig.conf" && -f $FONTCONFIG_FILE ]] || exit 22
[[ ${THEGN_BATTERIES_FONT_DIR-} == */Resources/fonts && -f "$THEGN_BATTERIES_FONT_DIR/FiraCodeNerdFont-Regular.ttf" ]] || exit 23
[[ ${3-} == -e && ${4-} == */bin/bash && ${5-} == -l && ${6-} == -c ]] || exit 24
printf '%s\n' "$2" "$FONTCONFIG_FILE" "$THEGN_BATTERIES_FONT_DIR" "$7" >"$BATTERIES_LAUNCH_LOG"
"${4}" -l -c "$7"
EOF
chmod 0755 "$batteries_alacritty"
chmod 0555 "$batteries_alacritty"
release_tag=v1.2.3
release_target=aarch64-apple-darwin
release_assets="$tmp/release-assets"
release_manifest="$tmp/release-manifest.json"
mkdir -p "$release_assets"
release_binary="$tmp/release-thegn"
cp "$mac_bin/thegn" "$release_binary"
printf '# release archive executable\n' >>"$release_binary"
python3 - "$release_assets" "$release_manifest" "$release_binary" "$release_tag" "$release_target" <<'PY'
import hashlib
import io
import json
import pathlib
import sys
import tarfile

assets = pathlib.Path(sys.argv[1])
manifest_path = pathlib.Path(sys.argv[2])
binary_path = pathlib.Path(sys.argv[3])
tag, target = sys.argv[4:]
archive_records = []
for selected_target in (target, "x86_64-unknown-linux-gnu"):
    archive_name = f"thegn-{tag}-{selected_target}.tar.gz"
    archive_path = assets / archive_name
    with tarfile.open(archive_path, "w:gz") as archive:
        binary = binary_path.read_bytes()
        for name, contents, mode in (
            ("thegn", binary, 0o755),
            ("thegn-musl", b"bridge-fixture\n", 0o755),
            ("LICENSE-MIT", b"MIT fixture\n", 0o644),
            ("LICENSE-APACHE", b"Apache fixture\n", 0o644),
            ("README.md", b"release fixture\n", 0o644),
        ):
            info = tarfile.TarInfo(name)
            info.size = len(contents)
            info.mode = mode
            archive.addfile(info, io.BytesIO(contents))
    archive_records.append({
        "name": archive_name,
        "sha256": hashlib.sha256(archive_path.read_bytes()).hexdigest(),
        "size": archive_path.stat().st_size,
    })
manifest_path.write_text(
    json.dumps(
        {
            "schema_version": 1,
            "tag": tag,
            "commit": "a" * 40,
            "tag_object": "b" * 40,
            "workflow_sha": "c" * 40,
            "run_id": "12345",
            "assets": archive_records,
        }
    ),
    encoding="utf-8",
)
PY
printf 'export THEGN_ALACRITTY_CONFIG=/login-profile-conflict\n' >"$batteries_home/.bash_profile"
release_args=(
  --release-tag "$release_tag"
  --release-assets "$release_assets"
  --release-manifest "$release_manifest"
  --target "$release_target"
)
run_make_app --dest "$batteries_apps" --batteries "${release_args[@]}" --alacritty "$batteries_alacritty" --font "$batteries_font" \
  --env THEGN_ALACRITTY_CONFIG=/environment-conflict >/dev/null ||
  fail "batteries bundle generation failed"
batteries_bundle="$batteries_apps/thegn.app"
for required in \
  "$batteries_bundle/Contents/MacOS/thegn-bin" \
  "$batteries_bundle/Contents/MacOS/alacritty" \
  "$batteries_bundle/Contents/Resources/fonts/FiraCodeNerdFont-Regular.ttf" \
  "$batteries_bundle/Contents/Resources/alacritty.toml" \
  "$batteries_bundle/Contents/Resources/fontconfig.conf" \
  "$batteries_bundle/Contents/Resources/thegn-release-identity.json"; do
  [[ -f $required ]] || fail "batteries bundle missing $required"
done
[[ -x "$batteries_bundle/Contents/MacOS/thegn-bin" && -x "$batteries_bundle/Contents/MacOS/alacritty" ]] ||
  fail "batteries executables are not executable"
if ! python3 - "$batteries_bundle" "$release_manifest" "$mac_bin/thegn" <<'PY'
import hashlib
import json
import pathlib
import plistlib
import sys

bundle = pathlib.Path(sys.argv[1])
with (bundle / "Contents/Info.plist").open("rb") as source:
    plist = plistlib.load(source)
font_path = plist["ATSApplicationFontsPath"]
if font_path != "fonts" or not (bundle / "Contents/Resources" / font_path).is_dir():
    raise SystemExit("ATSApplicationFontsPath does not resolve to the bundled fonts directory")
identity = json.loads((bundle / "Contents/Resources/thegn-release-identity.json").read_text())
binary = (bundle / "Contents/MacOS/thegn-bin").read_bytes()
release_manifest = json.loads(pathlib.Path(sys.argv[2]).read_text())
archive = next(
    asset
    for asset in release_manifest["assets"]
    if asset["name"].endswith("aarch64-apple-darwin.tar.gz")
)
if identity["target"] != "aarch64-apple-darwin" or identity["tag"] != "v1.2.3":
    raise SystemExit("release identity does not name the selected Darwin asset")
if identity["binary_sha256"] != hashlib.sha256(binary).hexdigest():
    raise SystemExit("release identity binary digest does not match bundled Thegn")
if identity["source_commit"] != "a" * 40 or identity["release_commit"] != "a" * 40:
    raise SystemExit("release identity omitted source or archive metadata")
if identity["release_run_id"] != "12345" or identity["archive_sha256"] != archive["sha256"]:
    raise SystemExit("release identity omitted authenticated run or archive digest")
if binary == pathlib.Path(sys.argv[3]).read_bytes():
    raise SystemExit("bundle used the development --bin stub instead of the release archive binary")
if identity["binary"] != "thegn" or identity["workflow"] != ".github/workflows/release.yml":
    raise SystemExit("release identity has unexpected binary or workflow fields")
PY
then
  fail "bundle plist or verified release identity is invalid"
fi

# Missing, wrong-target, and modified release inputs refuse before promotion.
# Each case runs against the existing app and preserves its ownership marker.
preserved_marker="$tmp/existing-bundle-marker"
cp "$batteries_bundle/Contents/Resources/.thegn-make-app" "$preserved_marker"
printf 'preserve this existing generation\n' >"$batteries_bundle/Contents/Resources/refusal-sentinel"
preserved_sentinel="$tmp/existing-bundle-sentinel"
cp "$batteries_bundle/Contents/Resources/refusal-sentinel" "$preserved_sentinel"
assert_release_refusal_preserves_bundle() {
  local label="$1"
  shift
  if GH_ATTESTATION_STATUS="${GH_ATTESTATION_STATUS:-0}" \
    RELEASE_SOURCE_COMMIT="${RELEASE_SOURCE_COMMIT:-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}" \
    run_make_app --dest "$batteries_apps" --batteries "${release_args[@]}" "$@" \
    --alacritty "$batteries_alacritty" --font "$batteries_font" >/dev/null 2>&1; then
    fail "$label release inputs were accepted"
  fi
  cmp -s "$preserved_marker" "$batteries_bundle/Contents/Resources/.thegn-make-app" ||
    fail "$label release refusal replaced the existing bundle"
  cmp -s "$preserved_sentinel" "$batteries_bundle/Contents/Resources/refusal-sentinel" ||
    fail "$label release refusal changed the existing bundle payload"
  assert_no_workdirs "$batteries_apps" || fail "$label release refusal left bundle workdirs"
}
missing_assets="$tmp/missing-release-assets"
cp -R "$release_assets" "$missing_assets"
rm "$missing_assets/thegn-$release_tag-$release_target.tar.gz"
assert_release_refusal_preserves_bundle "missing" --release-assets "$missing_assets"
assert_release_refusal_preserves_bundle "wrong-target" --target x86_64-apple-darwin
assert_release_refusal_preserves_bundle "linux-target" --target x86_64-unknown-linux-gnu
GH_ATTESTATION_STATUS=93 assert_release_refusal_preserves_bundle "failed-attestation"
RELEASE_SOURCE_COMMIT=dddddddddddddddddddddddddddddddddddddddd \
  assert_release_refusal_preserves_bundle "source-mismatch"
tampered_assets="$tmp/tampered-release-assets"
cp -R "$release_assets" "$tampered_assets"
python3 - "$tampered_assets/thegn-$release_tag-$release_target.tar.gz" <<'PY'
import pathlib
import sys

archive = pathlib.Path(sys.argv[1])
contents = bytearray(archive.read_bytes())
contents[-1] ^= 1
archive.write_bytes(contents)
PY
assert_release_refusal_preserves_bundle "tampered" --release-assets "$tampered_assets"
if run_make_app --dest "$tmp/rejected-font" --batteries "${release_args[@]}" --alacritty "$batteries_alacritty" --font "$batteries_mono_font" >/dev/null 2>&1; then
  fail "Mono-family Fira Code font was accepted for the default profile"
fi
cp "$batteries_bundle/Contents/Resources/alacritty.toml" "$tmp/bundled-profile"
printf 'preserve linked fontconfig target\n' >"$tmp/fontconfig-target"
mkdir -p "$batteries_home/Library/Application Support/Thegn"
ln -s "$tmp/fontconfig-target" "$batteries_home/Library/Application Support/Thegn/fontconfig.conf"
BATTERIES_LAUNCH_LOG="$tmp/batteries-launch.log" THEGN_RUNTIME_LOG="$tmp/batteries-runtime" \
  PATH="$mac_bin:/usr/bin:/bin" HOME="$batteries_home" USER=fixture-user \
  bash "$batteries_bundle/Contents/MacOS/thegn" || fail "batteries launcher failed"
[[ -f "$batteries_home/Library/Application Support/Thegn/alacritty.toml" ]] || fail "launcher did not create writable user config"
cmp -s "$tmp/bundled-profile" "$batteries_home/Library/Application Support/Thegn/alacritty.toml" || fail "user config differs from bundled profile"
grep -Fxq 'pre-existing terminal profile' "$batteries_home/.config/alacritty/alacritty.toml" || fail "launcher changed the user's existing Alacritty profile"
grep -Fq "$batteries_home/Library/Application Support/Thegn/fontconfig.conf" "$tmp/batteries-launch.log" || fail "launcher did not pass generated Fontconfig path"
grep -Fq "$batteries_bundle/Contents/Resources/fonts" "$tmp/batteries-launch.log" || fail "launcher did not expose bundled font directory"
grep -Fxq "$batteries_bundle/Contents/MacOS/thegn-bin" "$tmp/batteries-runtime.path" || fail "launcher did not execute the physical bundled Thegn binary"
grep -Fxq "$batteries_home/Library/Application Support/Thegn/alacritty.toml" "$tmp/batteries-runtime.config" || fail "Thegn did not receive its selected user-local Alacritty config"
if ! python3 - "$batteries_home/Library/Application Support/Thegn/fontconfig.conf" "$batteries_bundle/Contents/Resources/fonts" "$batteries_home/Library/Application Support/Thegn/font-cache" <<'PY'
import pathlib
import sys
import xml.etree.ElementTree as ET

config, expected_font, expected_cache = map(pathlib.Path, sys.argv[1:])
root = ET.parse(config).getroot()
actual = [element.text for element in root if element.tag in {"dir", "cachedir"}]
if actual != [str(expected_font), str(expected_cache)]:
    raise SystemExit(f"unexpected Fontconfig paths: {actual!r}")
PY
then
  fail "generated Fontconfig XML did not preserve both paths"
fi
[[ ! -L "$batteries_home/Library/Application Support/Thegn/fontconfig.conf" ]] || fail "Fontconfig symlink was followed"
grep -Fxq 'preserve linked fontconfig target' "$tmp/fontconfig-target" || fail "Fontconfig write changed a linked target"
printf 'user-owned profile\n' >"$batteries_home/Library/Application Support/Thegn/alacritty.toml"
mv "$batteries_home/Library/Application Support/Thegn/alacritty.toml" "$tmp/user-config-target"
ln -s "$tmp/user-config-target" "$batteries_home/Library/Application Support/Thegn/alacritty.toml"
BATTERIES_LAUNCH_LOG="$tmp/batteries-launch-second.log" THEGN_RUNTIME_LOG="$tmp/batteries-runtime-second" \
  PATH="$mac_bin:/usr/bin:/bin" HOME="$batteries_home" USER=fixture-user \
  bash "$batteries_bundle/Contents/MacOS/thegn" || fail "second batteries launch failed"
grep -Fxq 'user-owned profile' "$tmp/user-config-target" || fail "launcher changed a linked existing user config"
[[ -L "$batteries_home/Library/Application Support/Thegn/alacritty.toml" ]] || fail "launcher replaced an existing user config link"

# Colliding app names cannot overwrite the bundled terminal or Thegn payload.
for collision in alacritty ALACRITTY thegn-bin THEGN-BIN; do
  if run_make_app --dest "$tmp/collision-$collision" --name "$collision" --batteries \
    "${release_args[@]}" --alacritty "$batteries_alacritty" --font "$batteries_font" >/dev/null 2>&1; then
    fail "batteries bundle accepted colliding app name $collision"
  fi
done

# A missing bundled Thegn must fail instead of resolving the launcher itself.
mv "$batteries_bundle/Contents/MacOS/thegn-bin" "$tmp/thegn-bin.saved"
if BATTERIES_LAUNCH_LOG="$tmp/missing-bin-launch.log" THEGN_RUNTIME_LOG="$tmp/missing-bin-runtime" \
  PATH="$mac_bin:/usr/bin:/bin" HOME="$batteries_home" USER=fixture-user bash "$batteries_bundle/Contents/MacOS/thegn" >/dev/null 2>&1; then
  fail "batteries launcher accepted a missing bundled Thegn binary"
fi
[[ ! -e "$tmp/missing-bin-runtime.path" ]] || fail "missing-binary launcher executed another process"
mv "$tmp/thegn-bin.saved" "$batteries_bundle/Contents/MacOS/thegn-bin"

# Relative input paths survive the helper's destination-directory re-exec.
mkdir -p "$tmp/relative-inputs"
cp "$batteries_alacritty" "$tmp/relative-inputs/alacritty"
cp "$batteries_font" "$tmp/relative-inputs/FiraCodeNerdFont-Regular.ttf"
cp "$repo/config/alacritty.toml" "$tmp/relative-inputs/profile.toml"
chmod 0755 "$tmp/relative-inputs/alacritty"
(
  cd "$tmp"
  PATH="$mac_bin:$PATH" HOME="$tmp/home" SHELL=/bin/bash \
    "$repo/packaging/macos/make-app.sh" --bin "$mac_bin/thegn" --dest "$tmp/relative-output" --batteries \
    "${release_args[@]}" \
    --alacritty relative-inputs/alacritty --font relative-inputs/FiraCodeNerdFont-Regular.ttf \
    --alacritty-config relative-inputs/profile.toml >/dev/null
) || fail "relative battery input paths failed after destination pinning"
[[ -f "$tmp/relative-output/thegn.app/Contents/Resources/alacritty.toml" ]] || fail "relative config was not bundled"

# A failed payload copy removes owned staging and preserves the old generation.
cp "$batteries_bundle/Contents/Resources/common.sh" "$tmp/common-before-copy-failure"
if FAIL_BATTERIES_COPY=1 run_make_app --dest "$batteries_apps" --batteries "${release_args[@]}" \
  --alacritty "$batteries_alacritty" --font "$batteries_font" >"$tmp/copy-failure.out" 2>"$tmp/copy-failure.err"; then
  fail "failed payload copy was accepted"
fi
cmp -s "$tmp/common-before-copy-failure" "$batteries_bundle/Contents/Resources/common.sh" || fail "failed payload copy replaced the previous bundle"
assert_no_workdirs "$batteries_apps" || fail "failed payload copy left staging/old directories"

# regeneration replaces the old bundle
printf stale >"$bundle/Contents/Resources/stale-file"
run_make_app --dest "$apps" >/dev/null || fail "bundle regeneration failed"
[[ ! -e "$bundle/Contents/Resources/stale-file" ]] || fail "regeneration retained stale files"
[[ -f "$bundle/Contents/Resources/.thegn-make-app" ]] || fail "regeneration omitted ownership marker"
assert_no_workdirs "$apps" || fail "regeneration left temporary directories"

# legacy bundle is adopted
legacy="$tmp/legacy/thegn.app"
mkdir -p "$legacy/Contents/Resources"
printf legacy >"$legacy/Contents/Resources/common.sh"
mkdir -p "$legacy/Contents"
printf '<string>com.github.blakeashleyjr.thegn</string>\n' >"$legacy/Contents/Info.plist"
run_make_app --dest "$tmp/legacy" >/dev/null || fail "legacy bundle was not adopted"
[[ -f "$legacy/Contents/Resources/.thegn-make-app" ]] || fail "adopted bundle lacks ownership marker"
assert_no_workdirs "$tmp/legacy" || fail "legacy adoption left temporary directories"

# foreign bundle is refused without modification
foreign="$tmp/foreign/thegn.app"
mkdir -p "$foreign/Contents"
printf '<string>com.example.foreign</string>\n' >"$foreign/Contents/Info.plist"
cp "$foreign/Contents/Info.plist" "$tmp/foreign.plist.before"
if run_make_app --dest "$tmp/foreign" >"$tmp/foreign.out" 2>"$tmp/foreign.err"; then
  fail "foreign bundle was accepted"
fi
grep -Fq "$foreign" "$tmp/foreign.err" || fail "foreign refusal did not name the path"
cmp -s "$tmp/foreign.plist.before" "$foreign/Contents/Info.plist" || fail "foreign bundle was modified"
assert_no_workdirs "$tmp/foreign" || fail "foreign refusal left staging directories"

# failed lint keeps the previous bundle
cp "$bundle/Contents/Resources/common.sh" "$tmp/common.sh.before"
cp "$bundle/Contents/Resources/env" "$tmp/env.before"
if FAKE_PLUTIL_STATUS=1 run_make_app --dest "$apps" --env THEGN_LOG=changed >"$tmp/lint.out" 2>"$tmp/lint.err"; then
  fail "failed plist lint was accepted"
fi
cmp -s "$tmp/common.sh.before" "$bundle/Contents/Resources/common.sh" || fail "failed lint changed the previous bundle"
cmp -s "$tmp/env.before" "$bundle/Contents/Resources/env" || fail "failed lint changed the previous env data"
assert_no_workdirs "$apps" || fail "failed lint left staging/old directories"

# generation lock
mkdir -p "$tmp/lock-live/.thegn.app.lock"
sleep 30 &
holder=$!
printf '%s\n' "$holder" >"$tmp/lock-live/.thegn.app.lock/pid"
if run_make_app --dest "$tmp/lock-live" >"$tmp/lock-live.out" 2>"$tmp/lock-live.err"; then
  kill "$holder"
  wait "$holder" 2>/dev/null || true
  fail "a live lock holder was ignored"
fi
grep -Fq "$holder" "$tmp/lock-live.err" || fail "live-holder refusal did not name the holder pid"
grep -Fq ".thegn.app.lock" "$tmp/lock-live.err" || fail "live-holder refusal did not name the lock"
[[ ! -e "$tmp/lock-live/thegn.app" ]] || fail "live-holder run created a bundle"
[[ "$(cat "$tmp/lock-live/.thegn.app.lock/pid")" == "$holder" ]] || fail "live holder's lock was modified"
if find "$tmp/lock-live" -mindepth 1 -maxdepth 1 \( -name '.thegn.app.staging.*' -o -name '.thegn.app.old.*' \) -print -quit | grep -q .; then
  fail "live-holder refusal left staging/old directories"
fi
kill "$holder"
wait "$holder" 2>/dev/null || true

mkdir -p "$tmp/lock-stale/.thegn.app.lock"
printf '%s\n' 99999999 >"$tmp/lock-stale/.thegn.app.lock/pid"
run_make_app --dest "$tmp/lock-stale" >"$tmp/lock-stale.out" 2>"$tmp/lock-stale.err" || fail "stale lock was not reclaimed"
[[ -d "$tmp/lock-stale/thegn.app" ]] || fail "stale-lock run did not produce a bundle"
assert_no_workdirs "$tmp/lock-stale" || fail "stale-lock run left staging/old/lock directories"

# pid 1 belongs to another user (kill -0 fails with EPERM when not root): still a live holder.
mkdir -p "$tmp/lock-eperm/.thegn.app.lock"
printf '%s\n' 1 >"$tmp/lock-eperm/.thegn.app.lock/pid"
if run_make_app --dest "$tmp/lock-eperm" >"$tmp/lock-eperm.out" 2>"$tmp/lock-eperm.err"; then
  fail "a lock held by another user's process was reclaimed"
fi
[[ "$(cat "$tmp/lock-eperm/.thegn.app.lock/pid")" == 1 ]] || fail "EPERM holder's lock was modified"
[[ ! -e "$tmp/lock-eperm/thegn.app" ]] || fail "EPERM-holder run created a bundle"

mkdir -p "$tmp/lock-nopid/.thegn.app.lock"
if run_make_app --dest "$tmp/lock-nopid" >"$tmp/lock-nopid.out" 2>"$tmp/lock-nopid.err"; then
  fail "a pid-less lock was ignored"
fi
grep -Fq "without a valid pid" "$tmp/lock-nopid.err" || fail "pid-less lock refusal had the wrong message"
[[ -d "$tmp/lock-nopid/.thegn.app.lock" ]] || fail "pid-less lock was removed"
[[ ! -e "$tmp/lock-nopid/thegn.app" ]] || fail "pid-less lock run created a bundle"

mkdir -p "$tmp/lock-garbage/.thegn.app.lock"
printf '%s\n' abc >"$tmp/lock-garbage/.thegn.app.lock/pid"
if run_make_app --dest "$tmp/lock-garbage" >"$tmp/lock-garbage.out" 2>"$tmp/lock-garbage.err"; then
  fail "a garbage-pid lock was ignored"
fi
grep -Fq "without a valid pid" "$tmp/lock-garbage.err" || fail "garbage-pid lock refusal had the wrong message"
[[ -d "$tmp/lock-garbage/.thegn.app.lock" ]] || fail "garbage-pid lock was removed"
[[ ! -e "$tmp/lock-garbage/thegn.app" ]] || fail "garbage-pid lock run created a bundle"

# symlinked bundle path is refused
mkdir -p "$tmp/target-bundle"
printf untouched >"$tmp/target-bundle/sentinel"
mkdir -p "$tmp/apps2"
ln -s "$tmp/target-bundle" "$tmp/apps2/thegn.app"
if run_make_app --dest "$tmp/apps2" >"$tmp/symlink-app.out" 2>"$tmp/symlink-app.err"; then
  fail "symlinked app path was accepted"
fi
[[ -f "$tmp/target-bundle/sentinel" ]] || fail "symlink target was modified"
[[ -L "$tmp/apps2/thegn.app" ]] || fail "symlinked app path was replaced"
assert_no_workdirs "$tmp/apps2" || fail "symlinked app refusal left staging directories"

# symlinked destination is refused
mkdir -p "$tmp/target-dest"
ln -s "$tmp/target-dest" "$tmp/symlink-dest"
if run_make_app --dest "$tmp/symlink-dest" >"$tmp/symlink-dest.out" 2>"$tmp/symlink-dest.err"; then
  fail "symlinked destination was accepted"
fi
[[ -z "$(find "$tmp/target-dest" -mindepth 1 -print -quit)" ]] || fail "symlink destination target received files"

if THEGN_MAKE_APP_PINNED=0 run_make_app --dest "$tmp/unpinned-bypass" >"$tmp/unpinned.out" 2>"$tmp/unpinned.err"; then
  fail "caller-controlled pin marker bypassed destination pinning"
fi
grep -Fq "invalid pinned destination descriptor" "$tmp/unpinned.err" || fail "invalid pin marker had no fail-closed diagnostic"
[[ ! -e "$tmp/unpinned-bypass" ]] || fail "invalid pin marker created a destination"

# The generator keeps operating on its opened destination if the path is
# replaced after pinning; later relative writes must not follow the new symlink.
real_mktemp="$(command -v mktemp)"
race_bin="$tmp/pin-race-bin"
race_dest="$tmp/pin-race-dest"
race_moved="$tmp/pin-race-moved"
race_foreign="$tmp/pin-race-foreign"
mkdir -p "$race_bin" "$race_foreign"
printf foreign >"$race_foreign/sentinel"
cat >"$race_bin/mktemp" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
made="$("$REAL_MKTEMP" "$@")"
case "$*" in
  *pin-race.app.staging.*)
    mv -- "$RACE_DEST" "$RACE_MOVED"
    ln -s -- "$RACE_FOREIGN" "$RACE_DEST"
    ;;
esac
printf '%s\n' "$made"
EOF
chmod 0755 "$race_bin/mktemp"
REAL_MKTEMP="$real_mktemp" RACE_DEST="$race_dest" RACE_MOVED="$race_moved" RACE_FOREIGN="$race_foreign" \
  PATH="$race_bin:$mac_bin:$PATH" HOME="$tmp/home" \
  "$repo/packaging/macos/make-app.sh" --bin "$mac_bin/thegn" --dest "$race_dest" --name pin-race >/dev/null ||
  fail "destination path swap prevented generation in pinned directory"
[[ -d "$race_moved/pin-race.app" ]] || fail "path swap redirected bundle away from pinned destination"
[[ "$(cat "$race_foreign/sentinel")" == foreign ]] || fail "path swap modified the foreign destination"
[[ -z "$(find "$race_foreign" -mindepth 1 -maxdepth 1 -name '*.app*' -print -quit)" ]] || fail "path swap created bundle artifacts in the foreign destination"

# Recheck installer ownership immediately before exchange, after a competing
# process swaps the original app path for a symlink to a foreign bundle.
owner_race="$tmp/owner-race"
owner_displaced="$tmp/owner-displaced.app"
owner_foreign="$tmp/owner-foreign.app"
mkdir -p "$owner_race" "$owner_foreign/Contents"
run_make_app --dest "$owner_race" >/dev/null || fail "owner-race seed bundle failed"
printf original >"$owner_race/thegn.app/Contents/Resources/keep"
printf foreign >"$owner_foreign/Contents/sentinel"
# The native runner may put Apple's /usr/bin shims before the Nix PATH. Pin the
# helper to the interpreter selected by the test environment before HOME/PATH
# changes below make those shims unusable. The override is intentionally scoped
# to this fixture; normal runs still use python3 from PATH.
real_python="${THEGN_TEST_PYTHON:-$(command -v python3)}"
[[ -x $real_python ]] || fail "owner-race helper Python is not executable: $real_python"
cat >"$race_bin/python3" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ ${1-} == */app_bundle_fs.py && ${2-} == promote ]]; then
  mv -- "$OWNER_RACE/thegn.app" "$OWNER_DISPLACED"
  ln -s -- "$OWNER_FOREIGN" "$OWNER_RACE/thegn.app"
fi
exec "$REAL_PYTHON" "$@"
EOF
chmod 0755 "$race_bin/python3"
if REAL_PYTHON="$real_python" REAL_MKTEMP="$real_mktemp" OWNER_RACE="$owner_race" OWNER_DISPLACED="$owner_displaced" OWNER_FOREIGN="$owner_foreign" \
  PATH="$race_bin:$mac_bin:$PATH" HOME="$tmp/home" \
  "$repo/packaging/macos/make-app.sh" --bin "$mac_bin/thegn" --dest "$owner_race" >"$tmp/owner-race.out" 2>"$tmp/owner-race.err"; then
  fail "promotion accepted an app path swapped to a foreign symlink"
fi
if [[ ! -L "$owner_race/thegn.app" ]]; then
  cat "$tmp/owner-race.err" >&2
  ls -ld "$owner_race/thegn.app" >&2 || true
  fail "ownership-race refusal replaced the foreign symlink"
fi
[[ "$(cat "$owner_foreign/Contents/sentinel")" == foreign ]] || fail "ownership-race refusal modified foreign bundle bytes"
[[ "$(cat "$owner_displaced/Contents/Resources/keep")" == original ]] || fail "ownership-race refusal damaged displaced owned bundle"
assert_no_workdirs "$owner_race" || fail "ownership-race refusal left staging directories"

# A retirement failure happens after the atomic exchange has committed. Exercise
# the complete shell transaction (including its EXIT trap) with inert bundles
# in a private destination: the new app must stay active and the partially
# retired old generation must remain available for recovery.
retire_dest="$tmp/retire-failure"
run_make_app --dest "$retire_dest" --name retire-failure --env RETIRE_GENERATION=old >/dev/null ||
  fail "retirement-failure seed bundle failed"
cat >"$tmp/inject-retirement-failure.py" <<'PY'
import errno
import os
import sys

helper_path = sys.argv[1]
sys.path.insert(0, os.path.dirname(helper_path))
import app_bundle_fs

def fail_after_partial_retirement(directory_fd):
    contents_fd = os.open("Contents", os.O_RDONLY | app_bundle_fs.O_DIRECTORY, dir_fd=directory_fd)
    try:
        os.unlink("Info.plist", dir_fd=contents_fd)
    finally:
        os.close(contents_fd)
    raise OSError(errno.EIO, "injected shell-level retirement failure")

app_bundle_fs.remove_tree_contents = fail_after_partial_retirement
sys.argv = [helper_path, *sys.argv[2:]]
app_bundle_fs.main()
PY
cat >"$race_bin/python3" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ ${1-} == */app_bundle_fs.py && ${2-} == promote && ${THEGN_TEST_RETIRE_FAILURE-} == 1 ]]; then
  exec "$REAL_PYTHON" "$RETIRE_FAILURE_SCRIPT" "$@"
fi
exec "$REAL_PYTHON" "$@"
EOF
chmod 0755 "$race_bin/python3"
retire_python="${THEGN_TEST_PYTHON:-$(command -v python3)}"
if REAL_PYTHON="$retire_python" REAL_MKTEMP="$real_mktemp" RETIRE_FAILURE_SCRIPT="$tmp/inject-retirement-failure.py" \
  THEGN_TEST_RETIRE_FAILURE=1 PATH="$race_bin:$mac_bin:$PATH" HOME="$tmp/home" \
  "$repo/packaging/macos/make-app.sh" --bin "$mac_bin/thegn" --dest "$retire_dest" \
  --name retire-failure --env RETIRE_GENERATION=new >"$tmp/retire.out" 2>"$tmp/retire.err"; then
  fail "injected retirement failure was reported as success"
else
  retire_status=$?
  if [[ $retire_status -ne 75 ]]; then
    cat "$tmp/retire.err" >&2
    fail "retirement failure returned status $retire_status instead of 75"
  fi
fi
python3 - "$retire_dest/retire-failure.app/Contents/Resources/env" <<'PY' || fail "new complete bundle was not left active after retirement failure"
import pathlib, sys
if pathlib.Path(sys.argv[1]).read_bytes() != b"RETIRE_GENERATION=new\0":
    raise SystemExit(1)
PY
grep -Fq "cleanup incomplete" "$tmp/retire.err" || fail "retirement failure was not reported"
retire_residue="$(find "$retire_dest" -mindepth 1 -maxdepth 1 -type d -name '.retire-failure.app.staging.*' -print -quit)"
[[ -n $retire_residue ]] || fail "EXIT cleanup removed the recovery residue"
[[ ! -e "$retire_residue/Contents/Info.plist" ]] || fail "retirement injection did not leave a partial old bundle"
[[ -f "$retire_residue/Contents/Resources/common.sh" ]] || fail "recovery residue lost its remaining old launcher files"
[[ ! -e "$retire_dest/.retire-failure.app.lock" ]] || fail "retirement failure left the generation lock behind"

# bundle identifier grammar
run_make_app --dest "$tmp/id-ok" --name my_app >/dev/null || fail "underscore name was refused"
grep -Fq '<key>CFBundleIdentifier</key><string>com.github.blakeashleyjr.my-app</string>' "$tmp/id-ok/my_app.app/Contents/Info.plist" ||
  fail "underscore name did not derive a valid bundle identifier"
grep -Fq '<key>CFBundleName</key><string>my_app</string>' "$tmp/id-ok/my_app.app/Contents/Info.plist" ||
  fail "underscore name changed the display name"
assert_no_workdirs "$tmp/id-ok" my_app || fail "underscore name left temporary directories"

grep -Fq '<key>CFBundleIdentifier</key><string>com.github.blakeashleyjr.thegn</string>' "$apps/thegn.app/Contents/Info.plist" ||
  fail "default name lost its bundle identifier"

# documented collision: '_' maps to '-', so my_app and my-app share an identifier
run_make_app --dest "$tmp/id-hyphen" --name my-app >/dev/null || fail "hyphen name was refused"
grep -Fq '<key>CFBundleIdentifier</key><string>com.github.blakeashleyjr.my-app</string>' "$tmp/id-hyphen/my-app.app/Contents/Info.plist" ||
  fail "my_app and my-app no longer share the documented identifier"
assert_no_workdirs "$tmp/id-hyphen" my-app || fail "hyphen name left temporary directories"

for bad in a..b thegn. x..; do
  if run_make_app --dest "$tmp/id-bad" --name "$bad" >/dev/null 2>"$tmp/id-bad.err"; then
    fail "name $bad was accepted"
  fi
  grep -Fq "must not contain '..'" "$tmp/id-bad.err" || fail "name $bad was not refused for its identifier"
  [[ ! -e "$tmp/id-bad" ]] || fail "refused name $bad created the destination"
done

# Hostile bundle names and environment keys are rejected before the destination
# is created. These inputs previously escaped the destination or became shell
# source in the generated launcher.
for bad in '../escaped' 'bad&evil' 'nested/name' $'control\nname'; do
  bad_dest="$tmp/rejected-name-${RANDOM}"
  if run_make_app --dest "$bad_dest" --name "$bad" >/dev/null 2>&1; then
    fail "hostile name was accepted: $bad"
  fi
  [[ ! -e $bad_dest ]] || fail "hostile name created its destination: $bad"
done
bad_env_dest="$tmp/rejected-env"
if run_make_app --dest "$bad_env_dest" --env 'SAFE;printf PWNED>/tmp/make-app-pwned=ok' >/dev/null 2>&1; then
  fail "shell syntax in an environment key was accepted"
fi
[[ ! -e $bad_env_dest ]] || fail "invalid environment key created its destination"

# The complete version line must match the supported grammar. In particular,
# XML markup and a second line cannot reach Info.plist or mutate an old bundle.
for bad_version in \
  'thegn 1.2.3</string><key>Injected</key><string>yes' \
  $'thegn 1.2.3\n2.0' \
  $'thegn 1.2.3\n' \
  'thegn 1.2.3-alpha</string>'; do
  version_dest="$tmp/rejected-version-${RANDOM}"
  if FAKE_VERSION="$bad_version" run_make_app --bin "$mac_bin/versioned-thegn" --dest "$version_dest" >/dev/null 2>&1; then
    fail "malformed binary version was accepted: $bad_version"
  fi
  [[ ! -e $version_dest ]] || fail "malformed version created its destination"
done
before_plist="$tmp/plist.before-version-rejection"
cp "$bundle/Contents/Info.plist" "$before_plist"
if FAKE_VERSION='thegn 1.2.3</string><key>Injected</key><string>yes' \
  run_make_app --bin "$mac_bin/versioned-thegn" --dest "$apps" >/dev/null 2>&1; then
  fail "XML-injected version was accepted during regeneration"
fi
cmp -s "$before_plist" "$bundle/Contents/Info.plist" || fail "malformed version changed the previous bundle"
assert_no_workdirs "$apps" || fail "malformed version left generation workdirs"

leg="$tmp/id-legacy/my_app.app"
mkdir -p "$leg/Contents/Resources"
printf legacy >"$leg/Contents/Resources/common.sh"
printf '<string>com.github.blakeashleyjr.my_app</string>\n' >"$leg/Contents/Info.plist"
run_make_app --dest "$tmp/id-legacy" --name my_app >/dev/null || fail "legacy underscore bundle was not adopted"
grep -Fq 'com.github.blakeashleyjr.my-app' "$leg/Contents/Info.plist" || fail "adopted bundle kept the invalid identifier"
assert_no_workdirs "$tmp/id-legacy" my_app || fail "legacy underscore adoption left temporary directories"

# dry-run writes nothing
dry_dest="$tmp/dry-run-apps"
run_make_app --dest "$dry_dest" --dry-run >"$tmp/dry-run.out" || fail "dry-run failed"
[[ ! -e $dry_dest ]] || fail "dry-run created its destination"

# Environment values stay data through the launcher, including shell syntax and newlines.
probe=$'a;b $(touch '"$tmp"$'/pwned) `touch '"$tmp"$'/pwned2` \'q\' "d" \\ %s\nline2 *?[x]'
test_user="${USER:-tester}"
probe_apps="$tmp/probe-apps"
run_make_app --bin "$mac_bin/envdump" --dest "$probe_apps" --env "TG_PROBE=$probe" --env TG_EMPTY= >/dev/null ||
  fail "hostile environment bundle generation failed"
probe_bundle="$probe_apps/thegn.app"
ENVDUMP_OUT="$tmp/envdump.out" USER="$test_user" bash "$probe_bundle/Contents/Resources/thegn.command" || fail "environment launcher failed"
printf '%s' "$probe" >"$tmp/probe.expected"
cmp -s "$tmp/probe.expected" "$tmp/envdump.out" || fail "environment value changed in transit"
[[ ! -s "$tmp/envdump.out.empty" ]] || fail "empty environment value was not preserved"
[[ ! -e "$tmp/pwned" && ! -e "$tmp/pwned2" ]] || fail "environment value executed shell syntax"
if grep -R -q 'eval' "$probe_bundle/Contents"; then
  fail "generated bundle contains eval"
fi
[[ -f "$probe_bundle/Contents/Resources/env" ]] || fail "generated bundle lacks env data"
[[ -x "$probe_bundle/Contents/Resources/launch.sh" ]] || fail "generated bundle launcher is not executable"
if grep -Fq 'TG_PROBE' "$probe_bundle/Contents/Resources/common.sh"; then
  fail "environment value leaked into common.sh"
fi
# shellcheck source=/dev/null
command_text="$(
  export USER="$test_user"
  . "$probe_bundle/Contents/Resources/common.sh"
  thegn_command /x/thegn /x/ghostty
)"
if [[ $command_text == *TG_PROBE* || $command_text == *pwned* ]]; then
  fail "terminal command contains an environment value"
fi

# Negative launcher tests must not open a GUI dialog on macOS. Replace the
# absolute osascript path only in these copied test bundles; generated app
# bundles and their normal user-facing alerts remain unchanged.
alert_stub="$tmp/osascript-alert-stub"
alert_log="$tmp/osascript-alerts.log"
cat >"$alert_stub" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "${2-}" >>"$THEGN_TEST_ALERT_LOG"
EOF
chmod 0755 "$alert_stub"
install_headless_alert_stub() {
  local common="$1" quoted
  printf -v quoted '%q' "$alert_stub"
  python3 - "$common" "$quoted" <<'PY'
import pathlib, sys

path = pathlib.Path(sys.argv[1])
contents = path.read_bytes()
needle = b"/usr/bin/osascript"
if contents.count(needle) != 1:
    raise SystemExit("expected exactly one GUI-alert command in common.sh")
path.write_bytes(contents.replace(needle, sys.argv[2].encode(), 1))
PY
}
assert_malformed_refusal() {
  local bundle="$1" stderr="$2" expected_message expected_alert
  expected_message="invalid launcher environment entry in $bundle/Contents/Resources/env"
  expected_alert="display alert \"thegn\" message \"$expected_message\" as critical"
  grep -Fxq "thegn: $expected_message" "$stderr" || fail "malformed environment refusal diagnostic changed"
  [[ "$(cat "$alert_log")" == "$expected_alert" ]] || fail "malformed environment refusal did not issue exactly the expected alert"
}

# A tampered key record refuses before the target process can run.
tampered_bundle="$tmp/tampered.app"
cp -R "$probe_bundle" "$tampered_bundle"
install_headless_alert_stub "$tampered_bundle/Contents/Resources/common.sh"
printf 'BAD;KEY=x\0' >>"$tampered_bundle/Contents/Resources/env"
if THEGN_TEST_ALERT_LOG="$alert_log" ENVDUMP_OUT="$tmp/tampered.out" USER="$test_user" bash "$tampered_bundle/Contents/Resources/thegn.command" >"$tmp/tampered.stdout" 2>"$tmp/tampered.stderr"; then
  fail "tampered environment key was accepted"
fi
[[ ! -e "$tmp/tampered.out" ]] || fail "tampered environment reached the target process"
assert_malformed_refusal "$tampered_bundle" "$tmp/tampered.stderr"

# A record without '=' is malformed even though its text resembles a valid key.
no_value_bundle="$tmp/no-value.app"
cp -R "$probe_bundle" "$no_value_bundle"
install_headless_alert_stub "$no_value_bundle/Contents/Resources/common.sh"
: >"$alert_log"
printf 'FOO\0' >>"$no_value_bundle/Contents/Resources/env"
if THEGN_TEST_ALERT_LOG="$alert_log" ENVDUMP_OUT="$tmp/no-value.out" USER="$test_user" bash "$no_value_bundle/Contents/Resources/thegn.command" >"$tmp/no-value.stdout" 2>"$tmp/no-value.stderr"; then
  fail "environment record without '=' was accepted"
fi
[[ ! -e "$tmp/no-value.out" ]] || fail "malformed environment record reached the target process"
assert_malformed_refusal "$no_value_bundle" "$tmp/no-value.stderr"

python3 -B "$repo/test/app_bundle_fs_test.py" || fail "bundle filesystem race tests failed"

echo "make-app tests passed"
