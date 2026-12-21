# macOS Finder batteries rehearsal

The clean-host rehearsal is **blocked**. S2 recorded that the authenticated
batteries inputs and their release contract are not available yet
(`7ad89b959116d7e57774a0146c23709698d164fd`). Do not record a passing result
until that dependency is resolved and the steps below have been run on a clean
supported Apple-silicon Mac. This record deliberately has no fabricated
artifact, terminal, font, or uninstall observations.

The passing rehearsal must use the integrated Finder bundle generated with
`--batteries`; the ordinary host-terminal launcher does not satisfy this
checklist. The generator copies Alacritty, Fira Code Nerd Font, and Thegn into
the app, then creates the writable user-local profile at
`~/Library/Application Support/Thegn/alacritty.toml` on first launch.

## Verified inputs and app generation

Use a fresh Apple-silicon macOS account with no prior Thegn app or profile.
Before publication, download each tag's assets from its authenticated GitHub
draft using the same `gh release download` path as the release workflow. The
separate staging directories prevent one tag's assets from being reused for
another. The subshell exits on any failed download, checksum, attestation, or
manifest check, before extraction, installation, or app generation.

Run this block once for the initial release tag and again for the upgrade tag,
setting distinct `TAG` and `STAGE` values. Do not proceed unless the release
workflow's authenticated batteries input contract is available and the
Alacritty and font files below are verified inputs from that contract.

```sh
(
  set -euo pipefail
  TAG=vREPLACE_WITH_INITIAL_RELEASE_TAG
  STAGE="$HOME/macos-finder-rehearsal/$TAG"
  TARGET=aarch64-apple-darwin
  ARCHIVE="thegn-${TAG}-${TARGET}.tar.gz"
  CHECKSUM="thegn-${TAG}-${TARGET}.sha256"
  mkdir -p "$HOME/macos-finder-rehearsal"
  test ! -e "$STAGE"
  mkdir -m 700 -p "$STAGE/assets"
  test "$(gh release view "$TAG" --json isDraft --jq .isDraft)" = true
  gh release download "$TAG" --dir "$STAGE/assets" \
    --pattern "$ARCHIVE" \
    --pattern "$CHECKSUM" \
    --pattern "thegn-$TAG-release.json"
  cd "$STAGE/assets"
  shasum -a 256 -c "$CHECKSUM"
  gh attestation verify "$ARCHIVE" --repo blakeashleyjr/thegn
  gh attestation verify "thegn-$TAG-release.json" --repo blakeashleyjr/thegn
  tar -xzf "$ARCHIVE" thegn thegn-musl
  mkdir -p "$HOME/.local/bin"
  install -m 755 thegn "$HOME/.local/bin/thegn"
  install -m 755 thegn-musl "$HOME/.local/bin/thegn-musl"
  git clone --branch "$TAG" --depth 1 \
    https://github.com/blakeashleyjr/thegn.git "$STAGE/source"
  mkdir -p "$HOME/Applications"
  ALACRITTY="$STAGE/verified-inputs/alacritty"
  FONT="$STAGE/verified-inputs/FiraCodeNerdFont-Regular.ttf"
  test -x "$ALACRITTY"
  test -f "$FONT"
  "$ALACRITTY" --version
  shasum -a 256 "$ALACRITTY" "$FONT"
  "$STAGE/source/packaging/macos/make-app.sh" \
    --bin "$HOME/.local/bin/thegn" \
    --dest "$HOME/Applications" \
    --batteries \
    --alacritty "$ALACRITTY" \
    --font "$FONT"
)
```

The release workflow checks the draft assets against its authenticated upload
digests and generation record. Record those references alongside the GitHub
attestation verification output. Record exact SHA-256 digests for the archive,
Alacritty executable, and font, plus the provenance reference for each input.
The currently blocked S2 dependency means the placeholder `verified-inputs`
directory above is not evidence and must not be populated with unverified or
host-installed files.

## Finder launch and diagnostics

Launch `$HOME/Applications/thegn.app` from Finder. The app opens its bundled
Alacritty and Thegn owns that window; it does not leave a shell prompt. From a
second terminal, collect the process and executable evidence for the live
Finder session, then run doctor and write probes in the bundled terminal with
the generated profile:

```sh
APP="$HOME/Applications/thegn.app"
PROFILE="$HOME/Library/Application Support/Thegn/alacritty.toml"
ps -axo pid,ppid,command | rg "$APP/Contents/(MacOS/(alacritty|thegn-bin)|Resources/launch.sh)"
ALACRITTY_PID="$(pgrep -f "$APP/Contents/MacOS/alacritty" | head -n 1)"
THEGN_PID="$(pgrep -f "$APP/Contents/MacOS/thegn-bin" | head -n 1)"
ps -p "$ALACRITTY_PID" -o command=
ps -p "$THEGN_PID" -o command=
lsof -a -p "$ALACRITTY_PID" -d txt
ps eww -p "$ALACRITTY_PID" -o command= | rg -F "$APP/Contents/Resources/fonts"
find "$APP/Contents/Resources/fonts" -maxdepth 1 -type f -name 'FiraCodeNerdFont*.ttf' -print
test -w "$PROFILE"
grep -n -A3 '^\[font\]' "$PROFILE"
"$APP/Contents/MacOS/alacritty" --config-file "$PROFILE" \
  -e "$HOME/.local/bin/thegn" doctor
```

Record the process commands and executable paths, Alacritty version from the
bundled executable, the font family rendered by the live Finder-launched
session, and the `doctor` output. Confirm the bundled font is loaded from
`$APP/Contents/Resources/fonts` and record the family visible in the Finder-launched
Alacritty window. Confirm `$PROFILE` is writable and under
`~/Library/Application Support/Thegn`.
If an unrelated Alacritty profile existed before the run, compare its digest
with the recorded pre-launch digest and confirm it is unchanged.

## Upgrade and uninstall

Stop the Finder-launched Thegn session with Ctrl-C, quit its Alacritty window,
and confirm the old app session is gone before replacing the binary. Repeat the
verified-input block with a new staging directory and the upgrade tag. Clone
that tag's source in its own checkout and invoke that checkout's
`packaging/macos/make-app.sh` with `--batteries`, the verified upgrade-tag
Alacritty and font inputs, and the upgraded binary. Save the current profile
digest before regeneration, then generate from the upgrade-tag checkout:

```sh
PROFILE="$HOME/Library/Application Support/Thegn/alacritty.toml"
PROFILE_SHA="$(shasum -a 256 "$PROFILE" | awk '{print $1}')"
UPGRADE_TAG=vREPLACE_WITH_UPGRADE_TAG
UPGRADE_STAGE="$HOME/macos-finder-rehearsal/$UPGRADE_TAG"
git clone --branch "$UPGRADE_TAG" --depth 1 \
  https://github.com/blakeashleyjr/thegn.git "$UPGRADE_STAGE/source"
"$UPGRADE_STAGE/source/packaging/macos/make-app.sh" \
  --bin "$HOME/.local/bin/thegn" \
  --dest "$HOME/Applications" \
  --batteries \
  --alacritty "$UPGRADE_STAGE/verified-inputs/alacritty" \
  --font "$UPGRADE_STAGE/verified-inputs/FiraCodeNerdFont-Regular.ttf"
```

Do not run the initial tag's generator for the upgrade.

Launch the regenerated app from Finder. Repeat the process, font, profile
write, and `doctor` probes. Record the new Thegn version and confirm the
existing user-local profile digest and contents are retained with
`test "$(shasum -a 256 "$PROFILE" | awk '{print $1}')" = "$PROFILE_SHA"`.
Then quit the session, remove the app and installed binaries, and verify that the generated
app and binaries are absent while the user-local profile and Thegn state are
still present:

```sh
rm -rf "$HOME/Applications/thegn.app"
rm -f "$HOME/.local/bin/thegn" "$HOME/.local/bin/thegn-musl"
test ! -e "$HOME/Applications/thegn.app"
test ! -e "$HOME/.local/bin/thegn"
test ! -e "$HOME/.local/bin/thegn-musl"
test -f "$HOME/Library/Application Support/Thegn/alacritty.toml"
test -d "$HOME/Library/Application Support/Thegn"
```

## Observation record

Status: blocked on S2's authenticated batteries-input contract and a clean
supported Mac run. Fill in every result below from the run before calling this
rehearsal passed.

- Date, macOS version, and non-personal machine identifier:
- Initial and upgrade release tags:
- Archive, Alacritty, and font SHA-256 digests:
- Draft generation references and THE-52 provenance/attestation references:
- Exact download, verification, install, and app-generation output:
- Both Finder launch results and observed Thegn versions:
- Bundled Alacritty executable path and version:
- Font family rendered and verified bundled font path:
- Generated writable profile path, write result, and preservation digest:
- `doctor` results for terminal, font, config, and launcher:
- Uninstall result and confirmation that config/state remain:
- Deviations, failures, and recovery:

The automated structural check is `test/macos/batteries-finder-smoke.sh`. It
generates through the batteries mode and checks the bundled terminal, Thegn,
`Resources/launch.sh`, generated user-local profile, and missing-component
failure. It does not replace the clean-host Finder observation.
